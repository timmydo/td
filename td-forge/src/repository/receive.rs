//! One trusted local sender creating a previously absent topic.
use super::*;
use crate::{packet, read_packet};
use td_alloc::{extend_from_slice_in, with_capacity_in};
use td_git::{pack, Tip, MAX_PAYLOAD};

fn advertise(format: Format, out: &mut impl Write) -> io::Result<()> {
    let zero = [b'0'; 64];
    let id = std::str::from_utf8(zero.get(..format.width() * 2).ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    packet(
        out,
        &[
            id,
            " capabilities^{}\0report-status ofs-delta object-format=",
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
    admission: &impl Reservations,
    path: &Path,
    name: &str,
    mut input: impl Read,
    mut out: impl Write,
) -> Result<(), Failure> {
    if !refs::valid_branch(name)
        || matches!(
            name.strip_prefix("refs/heads/")
                .and_then(|b| b.split('/').next()),
            Some("main" | "refs")
        )
    {
        return Err(Failure::BadBranch);
    }
    let (ready, objects, format) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let (format, _, refs) = state(db, admission)?;
        refs.preflight(&[Change {
            name,
            old: None,
            new: Some(()),
        }])?;
        Ok((db.ready, objects, format))
    })?;

    advertise(format, &mut out)?;
    let mut buf = [0; MAX_PAYLOAD];
    let command = read_packet(&mut input, &mut buf)?;
    if command.is_empty() {
        return Ok(());
    }
    let tip = Tip::from_create(format, command).ok_or_else(invalid)?;
    if tip.reference() != name {
        return Err(Failure::BadBranch);
    }
    let mut flush = [0; 4];
    input.read_exact(&mut flush)?;
    if &flush != b"0000" {
        return Err(invalid().into());
    }

    let installed = read_pack(admission, input, pack::MAX_PACK)
        .and_then(|bytes| objects.install_pack(admission, tip, &bytes));
    let new = match installed {
        Ok(pack) => pack,
        Err(e) => {
            let _ = report(&mut out, name, "pack rejected", Some("unpacker error"));
            return Err(e);
        }
    };
    let edit = Change {
        name,
        old: None,
        new: Some(new),
    };
    finish(&mut out, name, publish(admission, ready, format, &[edit]))
}

fn finish(out: &mut impl Write, name: &str, outcome: Result<(), Failure>) -> Result<(), Failure> {
    match outcome {
        Ok(()) => report(out, name, "ok", None).map_err(Failure::Committed),
        Err(e @ Failure::Uncertain(_)) => Err(e),
        Err(e) => {
            let _ = report(out, name, "ok", Some("branch creation failed"));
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
