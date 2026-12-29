//! Bind the database acknowledgement to a fresh observation of main.
use super::*;
use crate::{read_packet, repository::ssh::pace};
use std::fs::File;
use std::process::{Command, Stdio};
use td_git::{
    push::{accepted, Action, Discovery},
    Tip, MAX_PAYLOAD,
};

struct Source {
    objects: Objects,
    head: Head,
}

fn thin_base(old: Option<Id>, thin: bool) -> Option<Id> {
    old.filter(|_| thin)
}

impl Source {
    fn write(
        &self,
        admission: &(impl Reservations + Sync),
        tip: Tip<'_>,
        header: &[u8],
        base: Option<Id>,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        let suffix = match base {
            Some(id) => self.objects.suffix(admission, &self.head, tip, id)?,
            None => None,
        };
        if let Some(suffix) = suffix {
            return suffix.send(header, &mut out).map_err(|e| match e {
                Failure::Io(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                    Failure::MirrorTransport
                }
                other => other,
            });
        }
        self.objects
            .checked_snapshot(admission, &self.head, tip)?
            .export(tip.format(), &self.head, header, out)
            .map_err(|e| match e {
                Failure::Io(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                    Failure::MirrorTransport
                }
                other => other,
            })
    }
}

fn transport_error(_: io::Error) -> Failure {
    Failure::MirrorTransport
}

/// Whether a report unpacked the pack and then declined this exact ref:
/// a policy refusal. Unpack errors and malformed reports are transient.
fn rejected(target: Tip<'_>, unpack: &[u8], status: &[u8]) -> bool {
    let unpack = unpack.strip_suffix(b"\n").unwrap_or(unpack);
    let status = status.strip_suffix(b"\n").unwrap_or(status);
    unpack == b"unpack ok"
        && status
            .strip_prefix(b"ng ")
            .and_then(|rest| rest.strip_prefix(target.reference().as_bytes()))
            .is_some_and(|rest| rest.first() == Some(&b' '))
}

fn exchange(
    admission: &(impl Reservations + Sync),
    argv: &[OsString],
    tip: Tip<'_>,
    old: Option<Id>,
    send: Option<&Source>,
) -> Result<Action, Failure> {
    let (program, args) = argv.split_first().ok_or(Failure::Usage)?;
    let mut child = Command::new(program)
        .args(args)
        .env_remove("TD_FORGE_RUN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let (piped, taken) = (child.stdout.take(), child.stdin.take());
    let transfer = |peer: &pace::Peer| -> Result<Result<Action, Failure>, Failure> {
        let mut input = peer.paced(piped.ok_or_else(invalid)?);
        let mut output = peer.paced(taken.ok_or_else(invalid)?);
        let mut buf = [0; MAX_PAYLOAD];
        let mut d = Discovery::new(tip);
        loop {
            let packet = read_packet(&mut input, &mut buf).map_err(transport_error)?;
            if packet.is_empty() {
                break;
            }
            d.advertise(packet).ok_or(Failure::MirrorTransport)?;
        }
        let (action, command) = d.finish(old, &mut buf).ok_or(Failure::MirrorTransport)?;
        if let (Action::Send { thin }, Some(source)) = (action, send) {
            let mut header = [0; MAX_PAYLOAD + 8];
            let header = format_into(
                &mut header,
                format_args!("{:04x}{command}0000", command.len() + 4),
            )
            .map_err(|_| invalid())?;
            source.write(
                admission,
                tip,
                header.as_bytes(),
                thin_base(old, thin),
                &mut output,
            )?;
            drop(output);
            let mut unpack = [0; MAX_PAYLOAD];
            let mut status = [0; MAX_PAYLOAD];
            let unpack = read_packet(&mut input, &mut unpack).map_err(transport_error)?;
            let status = read_packet(&mut input, &mut status).map_err(transport_error)?;
            let verdict = accepted(tip, unpack, status);
            let refused = rejected(tip, unpack, status);
            if !read_packet(&mut input, &mut buf)
                .map_err(transport_error)?
                .is_empty()
            {
                return Err(Failure::MirrorTransport);
            }
            if refused {
                return Ok(Err(Failure::MirrorRefused));
            }
            if !verdict {
                return Err(Failure::MirrorTransport);
            }
        } else {
            output.write_all(b"0000").map_err(transport_error)?;
            drop(output);
        }
        crate::require_eof(input).map_err(transport_error)?;
        Ok(Ok(action))
    };
    let peer = pace::Peer::new();
    let result = std::thread::scope(|scope| {
        let (_running, over) = std::sync::mpsc::channel();
        let (watched, child) = (&peer, &mut child);
        std::thread::Builder::new().spawn_scoped(scope, move || {
            // Its own work that hangs cannot be ended from here.
            if let Some(stop) = pace::stopped(watched, &over, false) {
                // What reads from it and writes to it then fails.
                let _ = child.kill();
                let _ = writeln!(
                    io::stderr().lock(),
                    "td-forge: this exchange with a mirror is ended: {stop}"
                );
            }
        })?;
        transfer(&peer)
    });
    if !matches!(result, Ok(Ok(_))) {
        let _ = child.kill();
    }
    let status = child.wait().map_err(transport_error)?;
    let action = result??;
    if !status.success() {
        return Err(Failure::MirrorTransport);
    }
    Ok(action)
}

pub(super) fn resume(
    admission: &(impl Reservations + Sync),
    path: &Path,
    name: &str,
    token: &[u8; 32],
    argv: &[OsString],
    binding: &[u8; 32],
) -> Result<(), Failure> {
    let (ready, format, mirror) = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let mirror = Mirror::read(admission, db, format, name)?;
            if mirror.binding != *binding {
                return Err(Failure::MirrorBinding);
            }
            if mirror.restore.as_ref() != Some(token) {
                return Err(refs::Error::Stale.into());
            }
            Ok((db.ready, format, mirror))
        })
    })?;
    let target = mirror
        .next
        .map(|landing| landing.result)
        .or(mirror.expected)
        .ok_or_else(invalid)?;
    let mut buf = [0; 64];
    let spelling = format_into(&mut buf, format_args!("{target}")).map_err(|_| invalid())?;
    let tip = Tip::from_ref(format, spelling, MAIN).ok_or_else(invalid)?;
    // No source means discovery only, even when the old ID matches.
    if let Action::Diverged(id) =
        exchange(admission, argv, tip, mirror.expected, None).map_err(|error| match error {
            Failure::MirrorTransport => Failure::MirrorProbe,
            other => other,
        })?
    {
        return Err(Failure::MirrorDiverged(id));
    }
    connect(|db| {
        if db.ready.store_id != ready.store_id || db.ready.store_epoch != ready.store_epoch {
            return Err(refs::Error::Stale.into());
        }
        apply(
            db,
            "resume_mirror",
            &[
                Arg::Value(Text(name)),
                Arg::Value(Bytes(binding)),
                Arg::Value(Bytes(&ready.store_epoch)),
                Arg::Value(Uint(mirror.confirmed)),
                Arg::Value(Uint(mirror.attempt)),
            ],
        )
    })
}

/// The lock that each process holds, shared, from before its attempt is in
/// the store until its outcome is. It ends with the process, however that
/// ends, and is not inherited by the transport.
fn hold(root: &File, name: &str) -> Result<File, Failure> {
    let file = pool::mark(root, format_args!("mirror-{name}"), true)?.ok_or_else(invalid)?;
    file.lock_shared()?;
    Ok(file)
}

/// Whether a process that sends to mirror `name` still lives.
pub(super) fn held(root: &File, name: &str) -> io::Result<bool> {
    match pool::mark(root, format_args!("mirror-{name}"), false)? {
        Some(file) => Ok(!pool::acquired(file.try_lock())?),
        None => Ok(false),
    }
}

pub(super) struct Peer<'a> {
    pub path: &'a Path,
    pub name: &'a str,
    pub argv: &'a [OsString],
    pub binding: &'a [u8; 32],
}

impl Peer<'_> {
    /// Send the landings up to `selected`, or those that wait. `live` begins
    /// none that the restart of this machine would cut off.
    pub(super) fn batch(
        &self,
        admission: &(impl Reservations + Sync),
        selected: Option<(&[u8; 32], &str, u64)>,
        live: bool,
    ) -> Result<(), Failure> {
        if live && restart::cuts_off() {
            return Ok(());
        }
        let (ready, items, mut prior) = connect(|db| {
            Objects::open(self.path, &db.ready.store_id, false)?;
            let root = directory(self.path)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                let target = match selected {
                    Some((ticket, result, _)) => {
                        Some((*ticket, Id::from_hex(format, result).ok_or(Failure::Usage)?))
                    }
                    None => None,
                };
                let mirror = Mirror::read(admission, db, format, self.name)?;
                if mirror.binding != *self.binding {
                    return Err(Failure::MirrorBinding);
                }
                if selected.is_some_and(|(_, _, prior)| mirror.attempt != prior)
                    || mirror.restore.is_some()
                    || !matches!(mirror.pending, "pending" | "retry" | "sending")
                    || (selected.is_some() && mirror.pending == "sending")
                {
                    return Err(refs::Error::Stale.into());
                }
                // The attempt was read first, so its process had the lock. If
                // that is free now, `publish` sees the outcome it stored.
                if mirror.pending == "sending" && held(&root, self.name)? {
                    return Err(Failure::MirrorSending);
                }
                let Some(first) = mirror.next else {
                    if selected.is_some() {
                        return Err(refs::Error::Stale.into());
                    }
                    return Ok((db.ready, Vec::new(), mirror.attempt));
                };
                let after = first.generation.checked_sub(1).ok_or_else(invalid)?;
                let mut items = queued(admission, db, format, after, false)?;
                if let Some((ticket, result)) = target {
                    let end = items
                        .iter()
                        .position(|item| item.ticket == ticket && item.result == result)
                        .ok_or(refs::Error::Stale)?;
                    items.truncate(end.checked_add(1).ok_or_else(invalid)?);
                }
                if items.is_empty() {
                    return Err(invalid().into());
                }
                Ok((db.ready, items, mirror.attempt))
            })
        })?;
        for item in items {
            if live && restart::cuts_off() {
                break;
            }
            let (key, id) = (item.ticket, item.result);
            let mut buf = [0; 64];
            let tip = format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?;
            self.publish(admission, &key, tip, prior, Some(&ready))?;
            prior = prior.checked_add(1).ok_or_else(invalid)?;
        }
        Ok(())
    }

    pub(super) fn publish(
        &self,
        admission: &(impl Reservations + Sync),
        ticket: &[u8; 32],
        result: &str,
        prior: u64,
        batch: Option<&td_db_client::wire::Ready>,
    ) -> Result<(), Failure> {
        let Self {
            path,
            name,
            argv,
            binding,
        } = *self;
        let mut cut_off = false;
        // The lock is held until the outcome is stored.
        let (_sending, ready, source, tip, old, attempt, entry) = connect(|db| {
            if batch.is_some_and(|pin| {
                pin.store_id != db.ready.store_id || pin.store_epoch != db.ready.store_epoch
            }) {
                return Err(refs::Error::Stale.into());
            }
            let objects = Objects::open(path, &db.ready.store_id, false)?;
            let (source, tip, previous, old, generation, last, entry) = db.snapshot(|db| {
                let (format, _) = current(db)?;
                let mirror = Mirror::read(admission, db, format, name)?;
                if mirror.binding != *binding {
                    return Err(Failure::MirrorBinding);
                }
                let next = mirror.next.ok_or(refs::Error::Stale)?;
                // Only the operator's own `publish` goes on from the others.
                let goes_on = matches!(mirror.pending, "pending" | "retry" | "sending");
                cut_off = batch.is_some() && mirror.pending == "sending";
                if mirror.attempt != prior
                    || mirror.restore.is_some()
                    || (batch.is_some() && !goes_on)
                    || &next.ticket != ticket
                    || next.result != Id::from_hex(format, result).ok_or(Failure::Usage)?
                {
                    return Err(refs::Error::Stale.into());
                }
                let head = read_head(
                    admission,
                    db,
                    format,
                    MAIN,
                    Some(Historical::Landing(next.generation)),
                )?
                .ok_or_else(invalid)?;
                let tip = checked_tip(format, MAIN, result, &head)?;
                Ok((
                    Source { objects, head },
                    tip,
                    mirror.confirmed,
                    mirror.expected,
                    next.generation,
                    mirror.attempt,
                    next.entry,
                ))
            })?;
            let attempt = last.checked_add(1).ok_or_else(invalid)?;
            let epoch = db.ready.store_epoch;
            let sending = hold(&directory(path)?, name)?;
            apply(
                db,
                "start_delivery",
                &[
                    Arg::Value(Text(name)),
                    Arg::Value(Bytes(binding)),
                    Arg::Value(Bytes(&epoch)),
                    Arg::Value(Uint(previous)),
                    Arg::Value(Uint(generation)),
                    Arg::Value(Bytes(ticket)),
                    Arg::Value(Uint(last)),
                    Arg::Value(Uint(checks::timestamp_ms())),
                ],
            )?;
            Ok((sending, db.ready, source, tip, old, attempt, entry))
        })?;
        if cut_off {
            let _ = writeln!(
                io::stderr().lock(),
                "td-forge: attempt {prior} to mirror {name} ended without an outcome, trying again"
            );
        }
        let reply = deliver(admission, argv, tip, old, &source);
        let mut buf = [0; 64];
        let (outcome, observed, cause) = match &reply {
            Ok(sent) => (if *sent { "sent" } else { "observed" }, result, ""),
            Err(Failure::MirrorDiverged(Some(id))) => (
                "diverged",
                format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?,
                "",
            ),
            Err(Failure::MirrorDiverged(None)) => ("diverged", "-", ""),
            // A refused rewrite needs the owner, so no batch retries it.
            Err(Failure::MirrorRefused) if entry == Entry::Rewrite => ("refused", "-", ""),
            Err(Failure::MirrorRefused) => ("retry", "-", "declined"),
            Err(Failure::MirrorTransport) => ("retry", "-", "transport"),
            Err(_) => ("retry", "-", "local"),
        };
        connect(|db| {
            if db.ready.store_id != ready.store_id || db.ready.store_epoch != ready.store_epoch {
                return Err(refs::Error::Stale.into());
            }
            apply(
                db,
                "finish_delivery",
                &[
                    Arg::Value(Text(name)),
                    Arg::Value(Bytes(&ready.store_epoch)),
                    Arg::Value(Uint(attempt)),
                    Arg::Value(Bytes(ticket)),
                    Arg::Value(Text(outcome)),
                    Arg::Value(Text(observed)),
                    Arg::Value(Uint(checks::timestamp_ms())),
                    Arg::Value(Text(cause)),
                ],
            )
        })?;
        match reply {
            // A refused landing stays a retry, as it always was.
            Err(Failure::MirrorRefused) if entry != Entry::Rewrite => Err(Failure::MirrorTransport),
            reply => reply.map(|_| ()),
        }
    }
}

fn deliver(
    admission: &(impl Reservations + Sync),
    argv: &[OsString],
    tip: Tip<'_>,
    old: Option<Id>,
    source: &Source,
) -> Result<bool, Failure> {
    let action = exchange(admission, argv, tip, old, Some(source))?;
    confirm(action, || exchange(admission, argv, tip, old, None))
}

fn confirm(
    action: Action,
    probe: impl FnOnce() -> Result<Action, Failure>,
) -> Result<bool, Failure> {
    let sent = matches!(action, Action::Send { .. });
    match if sent { probe()? } else { action } {
        Action::Diverged(seen) => Err(Failure::MirrorDiverged(seen)),
        Action::Send { .. } => Err(Failure::MirrorTransport),
        Action::Current => Ok(sent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_pack_for_creation_or_no_thin() {
        let old = Id::Sha1([1; 20]);
        assert_eq!(thin_base(Some(old), false), None);
        assert_eq!(thin_base(Some(old), true), Some(old));
        assert_eq!(thin_base(None, true), None);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn only_a_declined_ref_after_a_clean_unpack_is_refused() {
        let tip = "b".repeat(40);
        let main = Tip::from_ref(Format::Sha1, &tip, "refs/heads/main").unwrap();
        let ok = b"unpack ok\n".as_slice();
        assert!(rejected(main, ok, b"ng refs/heads/main non-fast-forward\n"));
        assert!(rejected(main, ok, b"ng refs/heads/main denied"));
        for (unpack, status) in [
            // A receiver that could not store the pack, as on a full disk.
            (
                b"unpack index-pack abnormal exit\n".as_slice(),
                b"ng refs/heads/main unpacker error\n".as_slice(),
            ),
            (ok, b"ok refs/heads/main\n"),
            (ok, b"ng refs/heads/mainline non-fast-forward\n"),
            (ok, b"ng refs/heads/main"),
            (ok, b"garbage"),
            (ok, b""),
        ] {
            assert!(!rejected(main, unpack, status), "{status:?}");
        }
    }

    #[test]
    fn a_successful_report_requires_fresh_discovery() {
        let sent = Action::Send { thin: true };
        assert!(matches!(confirm(sent, || Ok(Action::Current)), Ok(true)));
        assert!(matches!(
            confirm(sent, || Ok(sent)),
            Err(Failure::MirrorTransport)
        ));
        assert!(matches!(
            confirm(sent, || Ok(Action::Diverged(None))),
            Err(Failure::MirrorDiverged(None))
        ));
        assert!(matches!(
            confirm(sent, || Err(Failure::MirrorTransport)),
            Err(Failure::MirrorTransport)
        ));
        assert!(matches!(
            confirm(Action::Current, || Err(Failure::MirrorTransport)),
            Ok(false)
        ));
    }
}
