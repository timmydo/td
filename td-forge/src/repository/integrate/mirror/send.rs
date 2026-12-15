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

pub(super) fn publish(
    admission: &(impl Reservations + Sync),
    path: &Path,
    name: &str,
    ticket: &[u8; 32],
    result: &str,
    argv: &[OsString],
    binding: &[u8; 32],
) -> Result<(), Failure> {
    let (ready, source, tip, previous, old, generation) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let mirror = Mirror::read(db, format, name)?;
            if mirror.binding != *binding {
                return Err(Failure::MirrorBinding);
            }
            let next = mirror.next.ok_or(refs::Error::Stale)?;
            if mirror.restored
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
                db.ready,
                Source { objects, head },
                tip,
                mirror.confirmed,
                mirror.expected,
                next.generation,
            ))
        })
    })?;
    let action = exchange(admission, argv, tip, old, Some(&source))?;
    confirm(action, || exchange(admission, argv, tip, old, None))?;
    connect(|db| {
        if db.ready.store_id != ready.store_id || db.ready.store_epoch != ready.store_epoch {
            return Err(refs::Error::Stale.into());
        }
        apply(
            db,
            "acknowledge",
            &[
                Arg::Value(Text(name)),
                Arg::Value(Bytes(binding)),
                Arg::Value(Bytes(&ready.store_epoch)),
                Arg::Value(Uint(previous)),
                Arg::Value(Uint(generation)),
                Arg::Value(Bytes(ticket)),
                Arg::Value(Text(result)),
            ],
        )
    })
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
