//! One trusted local sender creating or advancing a topic.
use super::*;
use crate::{packet, read_packet};
use td_alloc::{extend_from_slice_in, with_capacity_in};
use td_git::{pack, Tip, MAX_PAYLOAD};

fn advertise(format: Format, name: &str, old: Option<Id>, out: &mut impl Write) -> io::Result<()> {
    let mut buf = [b'0'; 64];
    let (id, reference) = match old {
        Some(id) => (
            format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?,
            name,
        ),
        None => (
            std::str::from_utf8(buf.get(..format.width() * 2).ok_or_else(invalid)?)
                .map_err(|_| invalid())?,
            "capabilities^{}",
        ),
    };
    packet(
        out,
        &[
            id,
            " ",
            reference,
            "\0report-status ofs-delta object-format=",
            format.name(),
        ],
    )?;
    out.write_all(b"0000")?;
    out.flush()
}

fn report(out: &mut impl Write, name: &str, unpack: &str, error: Option<&str>) -> io::Result<()> {
    packet(out, &["unpack ", unpack])?;
    match error {
        Some(reason) => packet(out, &["ng ", name, " ", reason])?,
        None => packet(out, &["ok ", name])?,
    }
    out.write_all(b"0000")?;
    out.flush()
}

// Stateful send-pack closes its write end before reading report-status.
fn read_pack(
    admission: &impl Reservations,
    mut input: impl Read,
    limit: usize,
) -> Result<Vec<u8>, Failure> {
    let mut buf = [0; 65536];
    let mut bytes = with_capacity_in(admission, limit.min(buf.len())).map_err(pack::Error::from)?;
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        if n > limit - bytes.len() {
            return Err(pack::Error::Limit.into());
        }
        extend_from_slice_in(admission, &mut bytes, buf.get(..n).ok_or_else(invalid)?)
            .map_err(pack::Error::from)?;
    }
}

pub(crate) fn receive(
    admission: &(impl Reservations + Sync),
    path: &Path,
    name: &str,
    input: impl Read,
    out: impl Write,
) -> Result<(), Failure> {
    if !valid_topic(name) {
        return Err(Failure::BadBranch);
    }
    let (ready, objects, format, base) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _, refs) = state(db, admission)?;
            let base = branch(admission, db, format, name)?;
            refs.preflight(&[Change {
                name,
                old: base.as_ref().map(|b| b.id),
                new: Some(()),
            }])?;
            Ok((db.ready, objects, format, base))
        })
    })?;

    let old = base.as_ref().map(|b| b.id);
    Offer {
        ready,
        objects,
        format,
        base,
        name,
        old,
        origin: Origin::Receive,
    }
    .serve(admission, input, out)
}

pub(super) struct Offer<'a> {
    pub ready: td_db_client::wire::Ready,
    pub objects: Objects,
    pub format: Format,
    pub base: Option<Head>,
    pub name: &'a str,
    pub old: Option<Id>,
    pub origin: Origin<'a>,
}

impl Offer<'_> {
    pub fn serve(
        self,
        admission: &(impl Reservations + Sync),
        mut input: impl Read,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        let Self {
            ready,
            objects,
            format,
            base,
            name,
            old,
            origin,
        } = self;
        let seed = matches!(origin, Origin::Agent(a) if a.seed.is_some());
        let expected = if seed { None } else { old };
        let advertised = if seed { integrate::MAIN } else { name };
        advertise(format, advertised, base.as_ref().map(|b| b.id), &mut out)?;
        let mut buf = [0; MAX_PAYLOAD];
        let command = read_packet(&mut input, &mut buf)?;
        if command.is_empty() {
            return Ok(());
        }
        let tip = Tip::from_push(format, expected, command).ok_or_else(invalid)?;
        if tip.reference() != name {
            return Err(Failure::BadBranch);
        }
        let mut flush = [0; 4];
        input.read_exact(&mut flush)?;
        if &flush != b"0000" {
            return Err(invalid().into());
        }

        let previous = base.as_ref().map(|h| objects::Extension {
            root: h.digest,
            series: h.series,
        });
        let installed = timed("receive-bytes", || {
            read_pack(admission, input, pack::MAX_PACK)
        })
        .and_then(|bytes| objects.receive_pack(admission, base, advertised, tip, &bytes));
        let new = match installed {
            Ok(pack) => pack,
            Err(e) => {
                let _ = report(&mut out, name, "pack rejected", Some("unpacker error"));
                return Err(e);
            }
        };
        // A checkpoint starts a new series but retains files from the old one.
        let lease = if new.branch.1.segment.is_some() {
            Some((advertised, previous.ok_or_else(invalid)?))
        } else {
            None
        };
        let edit = Change {
            name,
            old,
            new: Some(new.branch),
        };
        let outcome = timed("publish", || {
            publish(admission, ready, format, origin, &[edit], lease)
        });
        if outcome.is_ok() {
            if let Some(bytes) = new.index {
                timed("cache-branch", || objects.cache_branch(name, &bytes));
            }
        }
        finish(&mut out, name, outcome)
    }
}

fn finish(out: &mut impl Write, name: &str, outcome: Result<(), Failure>) -> Result<(), Failure> {
    match outcome {
        Ok(()) => report(out, name, "ok", None).map_err(Failure::Committed),
        Err(e @ Failure::Uncertain(_)) => Err(e),
        Err(e) => {
            let _ = report(out, name, "ok", Some("branch update failed"));
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn lost_database_reply_has_no_wire_verdict() {
        use td_db_client::client::{Error, TransportError};
        let mut out = Vec::new();
        let lost = Failure::Uncertain(Error::Receive(TransportError::Closed));
        assert!(matches!(
            finish(&mut out, "refs/heads/task", Err(lost)),
            Err(Failure::Uncertain(_))
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn pack_size_and_allocation_are_bounded() {
        let input = vec![17; 65537];
        let limit = input.len();
        let admission = Alloc::UNLIMITED;
        assert!(read_pack(&admission, input.as_slice(), limit).is_ok_and(|b| b == input));
        assert!(matches!(
            read_pack(&admission, input.as_slice(), limit - 1),
            Err(Failure::Pack(pack::Error::Limit))
        ));
        for attempts in [0, 1] {
            assert!(matches!(
                read_pack(&Alloc::new(attempts), input.as_slice(), limit),
                Err(Failure::Pack(pack::Error::Allocation))
            ));
        }
    }
}
