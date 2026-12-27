//! One pack to a client from the pinned files, read, hashed and written in
//! steps, so that neither main's size nor a slow client costs memory.
use super::*;
use td_primitives::sha::Sha1;

enum Trailer {
    Sha1(Sha1),
    Sha256(Sha256),
}

/// Hashes what it writes on, for the pack's Git trailer.
struct Hashed<W> {
    out: W,
    hash: Trailer,
}

impl<W: Write> Write for Hashed<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.out.write(buf)?;
        let sent = buf.get(..n).ok_or_else(invalid)?;
        match &mut self.hash {
            Trailer::Sha1(hash) => hash.update(sent),
            Trailer::Sha256(hash) => hash.update(sent),
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Send one pack: `count` stored entries, which `stored` writes, then
/// those of `rest`, a pack without its trailer. A failure ends it before
/// the trailer, and the client refuses what it has.
fn send(
    format: Format,
    (count, stored): (u32, impl FnOnce(&mut dyn Write) -> Result<(), Failure>),
    rest: &[u8],
    out: impl Write,
) -> Result<(), Failure> {
    let (header, entries) = rest.split_at_checked(12).ok_or_else(invalid)?;
    let count = count
        .checked_add(checkpoint::count(header)?)
        .ok_or_else(invalid)?;
    let hash = match format {
        Format::Sha1 => Trailer::Sha1(Sha1::new()),
        Format::Sha256 => Trailer::Sha256(Sha256::new()),
    };
    let mut out = Hashed { out, hash };
    out.write_all(b"PACK\0\0\0\x02")?;
    out.write_all(&count.to_be_bytes())?;
    stored(&mut out)?;
    out.write_all(entries)?;
    let Hashed { mut out, hash } = out;
    match hash {
        Trailer::Sha1(hash) => out.write_all(&hash.finalize())?,
        Trailer::Sha256(hash) => out.write_all(&hash.finalize())?,
    }
    Ok(out.flush()?)
}

/// A pack of no entries, without its trailer.
pub(super) const EMPTY: &[u8] = b"PACK\0\0\0\x02\0\0\0\0";

impl Snapshot {
    /// Send every entry. Each file is checked against its digest before
    /// anything is sent, as a client keeps remains of a pack that breaks
    /// off, and once more on the way.
    pub(super) fn send_whole(
        &mut self,
        format: Format,
        head: &Head,
        rest: &[u8],
        out: impl Write,
    ) -> Result<(), Failure> {
        timed("verify-files", || self.write_entries(head, io::sink()))?;
        let count = checkpoint::count(&self.prefix)?;
        let stored = |out: &mut dyn Write| self.write_entries(head, out);
        send(format, (count, stored), rest, out)
    }

    /// Send the files that are left, from `cut` on in the oldest of them.
    pub(super) fn send_entries(
        mut self,
        tip: td_git::Tip<'_>,
        cut: Option<checkpoint::Cut>,
        rest: &[u8],
        out: &mut impl Write,
    ) -> Result<(), Failure> {
        let (len, count) = self.tally(tip, cut)?;
        if let (None, [only], EMPTY) = (cut, self.bodies.0.as_mut_slice(), rest) {
            only.get_mut().rewind()?;
            let width = tip.format().width();
            return Ok(copy_exact(only.get_mut(), (len + width) as u64, out)?);
        }
        let stored = |out: &mut dyn Write| {
            if io::copy(&mut self.bodies, out)? != (len - 12) as u64 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            Ok(())
        };
        send(tip.format(), (count, stored), rest, out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_fs::TempDir;

    struct Steps<'a>(&'a mut Vec<u8>, usize);

    impl Write for Steps<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.1 = self.1.max(buf.len());
            // As a full pipe does.
            let n = buf.len().min(1000);
            self.0.write(buf.get(..n).unwrap())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_large_file_is_sent_in_small_steps_with_the_right_trailer() {
        let a = td_alloc::Alloc::UNLIMITED;
        let dir = TempDir::new("forge-sending").unwrap();
        for (format, id) in [
            (Format::Sha1, Id::Sha1([1; 20])),
            (Format::Sha256, Id::Sha256([1; 32])),
        ] {
            let width = format.width();
            let body = |byte| vec![byte; 300_000];
            let save = |byte| {
                let header = b"PACK\0\0\0\x02\0\0\0\x03".as_slice();
                let raw = [header, &body(byte), &vec![0; width]].concat();
                let digest = Sha256::digest(&raw);
                fs::write(dir.join(format!("{}", Hex(&digest))), raw).unwrap();
                digest
            };
            let head = Head {
                integrated: None,
                id,
                digest: save(1),
                series: 1,
                parts: vec![save(2)],
                bases: vec![id],
                unlanded: false,
            };
            let objects = Objects {
                packs: File::open(dir.path()).unwrap(),
                root: File::open(dir.path()).unwrap(),
            };
            let pin = || objects.pin(&a, &head, pack::MAX_SNAPSHOT).ok().unwrap().0;
            let mut expected = b"PACK\0\0\0\x02\0\0\0\x06".to_vec();
            expected.extend(body(1));
            expected.extend(body(2));
            expected.extend_from_slice(hash(format, &expected).as_bytes());
            let mut sent = Vec::new();
            let mut out = Steps(&mut sent, 0);
            pin()
                .send_whole(format, &head, EMPTY, &mut out)
                .ok()
                .unwrap();
            assert!(out.1 <= 65_536, "one step of {} bytes", out.1);
            assert!(sent == expected);
        }
    }

    #[test]
    fn counts_past_the_header_and_a_rest_without_one_are_refused() {
        let mut out = Vec::new();
        for (count, rest) in [
            (u32::MAX, b"PACK\0\0\0\x02\0\0\0\x01x".as_slice()),
            (1, b"PACK"),
        ] {
            assert!(send(Format::Sha1, (count, |_| Ok(())), rest, &mut out).is_err());
        }
        assert!(out.is_empty());
    }
}
