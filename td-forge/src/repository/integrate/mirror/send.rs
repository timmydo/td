//! Bind the database acknowledgement to a fresh observation of main.
use super::*;
use crate::read_packet;
use std::process::{Command, Stdio};
use td_git::{
    pack,
    push::{accepted, Action, Discovery},
    Tip, MAX_PAYLOAD,
};

struct Source {
    objects: Objects,
    head: Head,
}

fn suffix(bases: &[Id], old: Option<Id>, thin: bool) -> Option<usize> {
    let old = old.filter(|_| thin)?;
    bases.iter().position(|b| *b == old)
}

impl Source {
    fn write(
        &self,
        admission: &(impl Reservations + Sync),
        tip: Tip<'_>,
        header: &[u8],
        suffix_start: Option<usize>,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        if let Some(i) = suffix_start {
            return self
                .objects
                .send_suffix(admission, &self.head, tip, i, header, &mut out)
                .map_err(|e| match e {
                    Failure::Io(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                        Failure::MirrorTransport
                    }
                    other => other,
                });
        }
        let pack = self
            .objects
            .load_snapshot(admission, &self.head, pack::MAX_PACK)?;
        tip.verify_with(admission, &pack, crate::hash, &crate::workers::Threads)?;
        out.write_all(header).map_err(transport_error)?;
        out.write_all(&pack).map_err(transport_error)?;
        out.flush().map_err(transport_error)
    }
}

fn transport_error(_: io::Error) -> Failure {
    Failure::MirrorTransport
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
    let result = (|| {
        let mut input = child.stdout.take().ok_or_else(invalid)?;
        let mut output = child.stdin.take().ok_or_else(invalid)?;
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
                suffix(&source.head.bases, old, thin),
                &mut output,
            )?;
            drop(output);
            let mut status = [0; MAX_PAYLOAD];
            if !accepted(
                tip,
                read_packet(&mut input, &mut buf).map_err(transport_error)?,
                read_packet(&mut input, &mut status).map_err(transport_error)?,
            ) || !read_packet(&mut input, &mut buf)
                .map_err(transport_error)?
                .is_empty()
            {
                return Err(Failure::MirrorTransport);
            }
        } else {
            output.write_all(b"0000").map_err(transport_error)?;
            drop(output);
        }
        crate::require_eof(input).map_err(transport_error)?;
        Ok(action)
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(transport_error)?;
    let action = result?;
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
            let mirror = Mirror::read(db, format, name)?;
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

pub(super) struct Peer<'a> {
    pub path: &'a Path,
    pub name: &'a str,
    pub argv: &'a [OsString],
    pub binding: &'a [u8; 32],
}

impl Peer<'_> {
    pub(super) fn batch(
        &self,
        admission: &(impl Reservations + Sync),
        selected: Option<(&[u8; 32], &str, u64)>,
    ) -> Result<(), Failure> {
        let (ready, items, mut prior) = connect(|db| {
            Objects::open(self.path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                let target = match selected {
                    Some((ticket, result, _)) => {
                        Some((*ticket, Id::from_hex(format, result).ok_or(Failure::Usage)?))
                    }
                    None => None,
                };
                let mirror = Mirror::read(db, format, self.name)?;
                if mirror.binding != *self.binding {
                    return Err(Failure::MirrorBinding);
                }
                if selected.is_some_and(|(_, _, prior)| mirror.attempt != prior)
                    || mirror.restore.is_some()
                    || !matches!(mirror.pending, "pending" | "retry")
                {
                    return Err(refs::Error::Stale.into());
                }
                let Some(first) = mirror.next else {
                    if selected.is_some() {
                        return Err(refs::Error::Stale.into());
                    }
                    return Ok((db.ready, Vec::new(), mirror.attempt));
                };
                let after = first.generation.checked_sub(1).ok_or_else(invalid)?;
                let mut items = Vec::new();
                let mut found = false;
                db.query("landed_after", &[Arg::Value(Uint(after))], |r| {
                    if found {
                        return Ok(());
                    }
                    let key = bytes::<32>(&r, 1)?;
                    let tip = text(&r, 8)?;
                    let id = Id::from_hex(format, tip).ok_or_else(invalid)?;
                    td_alloc::push_in(admission, &mut items, (key, id))
                        .map_err(|_| refs::Error::Allocation)?;
                    found = target == Some((key, id));
                    Ok(())
                })?;
                if items.is_empty() {
                    return Err(invalid().into());
                }
                if target.is_some() && !found {
                    return Err(refs::Error::Stale.into());
                }
                Ok((db.ready, items, mirror.attempt))
            })
        })?;
        for (key, id) in items {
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
        let (ready, source, tip, old, attempt) = connect(|db| {
            if batch.is_some_and(|pin| {
                pin.store_id != db.ready.store_id || pin.store_epoch != db.ready.store_epoch
            }) {
                return Err(refs::Error::Stale.into());
            }
            let objects = Objects::open(path, &db.ready.store_id, false)?;
            let (source, tip, previous, old, generation, last) = db.snapshot(|db| {
                let (format, _) = current(db)?;
                let mirror = Mirror::read(db, format, name)?;
                if mirror.binding != *binding {
                    return Err(Failure::MirrorBinding);
                }
                let next = mirror.next.ok_or(refs::Error::Stale)?;
                if mirror.attempt != prior
                    || mirror.restore.is_some()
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
                ))
            })?;
            let attempt = last.checked_add(1).ok_or_else(invalid)?;
            let epoch = db.ready.store_epoch;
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
                ],
            )?;
            Ok((db.ready, source, tip, old, attempt))
        })?;
        let reply = deliver(admission, argv, tip, old, &source);
        let mut buf = [0; 64];
        let (outcome, observed) = match &reply {
            Ok(sent) => (if *sent { "sent" } else { "observed" }, result),
            Err(Failure::MirrorDiverged(Some(id))) => (
                "diverged",
                format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?,
            ),
            Err(Failure::MirrorDiverged(None)) => ("diverged", "-"),
            Err(_) => ("retry", "-"),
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
                ],
            )
        })?;
        reply.map(|_| ())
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
    fn full_pack_unless_thin_and_at_an_exact_boundary() {
        let old = Id::Sha1([1; 20]);
        let other = Id::Sha1([2; 20]);
        assert_eq!(suffix(&[old], Some(old), false), None);
        assert_eq!(suffix(&[other], Some(old), true), None);
        assert_eq!(suffix(&[other, old], Some(old), true), Some(1));
        assert_eq!(suffix(&[old], None, true), None);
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
