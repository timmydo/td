//! One pack to a client from the pinned files, read, hashed and written in
//! steps, so that neither main's size nor a slow client costs memory.
use super::*;
use std::time::{Duration, Instant};
use td_primitives::sha::Sha1;

pub(super) enum Trailer {
    Sha1(Sha1),
    Sha256(Sha256),
}

impl Trailer {
    pub(super) fn new(format: Format) -> Self {
        match format {
            Format::Sha1 => Self::Sha1(Sha1::new()),
            Format::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    pub(super) fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(hash) => hash.update(bytes),
            Self::Sha256(hash) => hash.update(bytes),
        }
    }

    pub(super) fn finish(self) -> Id {
        match self {
            Self::Sha1(hash) => Id::Sha1(hash.finalize()),
            Self::Sha256(hash) => Id::Sha256(hash.finalize()),
        }
    }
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
        self.hash.update(sent);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// The longest a client in side-band-64k hears nothing while files are
/// checked, where a clone would look frozen. Git's own server lets five
/// seconds pass.
const QUIET: Duration = Duration::from_secs(2);

/// The most a side-band-64k packet carries after its length and band.
const BAND: usize = 65_515;

/// A client after the negotiation. It gets the pack as it is, or in
/// side-band-64k packets if it asked for them, and then also a sign of
/// life while files are checked: text, or an empty packet if it shows none.
pub(super) struct Channel<W> {
    out: W,
    band: Option<Band>,
}

struct Band {
    silent: bool,
    /// Whether the client shows a line that is still to be closed.
    open: bool,
    last: Instant,
    quiet: Duration,
}

impl<W: Write> Channel<W> {
    /// The pack alone, for what is no Git client.
    pub(super) fn plain(out: W) -> Self {
        Self { out, band: None }
    }

    pub(super) fn new(out: W, fetch: &td_git::Fetch<'_>) -> Self {
        if fetch.sideband() {
            Self::banded(out, fetch.silent(), QUIET)
        } else {
            Self::plain(out)
        }
    }

    pub(super) fn banded(out: W, silent: bool, quiet: Duration) -> Self {
        let band = Band {
            silent,
            open: false,
            last: Instant::now(),
            quiet,
        };
        Self {
            out,
            band: Some(band),
        }
    }

    /// Run a check that writes the `total` bytes it reads to what it is
    /// given. Only once it has succeeded is the client told that it is done.
    pub(super) fn check(
        &mut self,
        total: u64,
        check: impl FnOnce(&mut Checking<'_, W>) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        check(&mut Checking {
            channel: self,
            done: 0,
            total,
        })?;
        match &mut self.band {
            Some(band) if band.open => {
                band.open = false;
                Ok(self.tell(100, ", done.\n")?)
            }
            _ => Ok(()),
        }
    }

    fn checked(&mut self, now: Instant, done: u64, total: u64) -> io::Result<()> {
        let Some(band) = &mut self.band else {
            return Ok(());
        };
        if now.saturating_duration_since(band.last) < band.quiet {
            return Ok(());
        }
        band.last = now;
        if band.silent {
            self.out.write_all(b"0005\x01")?;
            return self.out.flush();
        }
        band.open = true;
        self.tell(done.saturating_mul(100) / total.max(1), "\r")
    }

    fn tell(&mut self, percent: u64, tail: &str) -> io::Result<()> {
        let mut buf = [0; 64];
        let text = format_into(&mut buf, format_args!("Checking files: {percent}%{tail}"))
            .map_err(|_| invalid())?;
        write!(self.out, "{:04x}\x02{text}", text.len() + 5)?;
        self.out.flush()
    }

    /// Close the transfer after the whole pack.
    pub(super) fn finish(mut self) -> io::Result<()> {
        if self.band.is_some() {
            self.out.write_all(b"0000")?;
        }
        self.out.flush()
    }
}

impl<W: Write> Write for Channel<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.band.is_none() {
            return self.out.write(buf);
        }
        let part = buf.get(..buf.len().min(BAND)).ok_or_else(invalid)?;
        // An empty packet is a sign of life, not data.
        if !part.is_empty() {
            write!(self.out, "{:04x}\x01", part.len() + 5)?;
            self.out.write_all(part)?;
        }
        Ok(part.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub(super) struct Checking<'a, W> {
    channel: &'a mut Channel<W>,
    done: u64,
    total: u64,
}

impl<W: Write> Write for Checking<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.done = self.done.saturating_add(buf.len() as u64);
        self.channel
            .checked(Instant::now(), self.done, self.total)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Send `header`, then one pack: `count` stored entries, which `stored`
/// writes, then those of `rest`, a pack without its trailer. A failure ends
/// it before the trailer, and the client refuses what it has.
fn send(
    format: Format,
    header: &[u8],
    (count, stored): (u32, impl FnOnce(&mut dyn Write) -> Result<(), Failure>),
    rest: &[u8],
    mut out: impl Write,
) -> Result<(), Failure> {
    let (more, entries) = rest.split_at_checked(12).ok_or_else(invalid)?;
    let count = count
        .checked_add(checkpoint::count(more)?)
        .ok_or_else(invalid)?;
    out.write_all(header)?;
    let hash = Trailer::new(format);
    let mut out = Hashed { out, hash };
    out.write_all(b"PACK\0\0\0\x02")?;
    out.write_all(&count.to_be_bytes())?;
    stored(&mut out)?;
    out.write_all(entries)?;
    let Hashed { mut out, hash } = out;
    out.write_all(hash.finish().as_bytes())?;
    Ok(out.flush()?)
}

/// A pack of no entries, without its trailer.
pub(super) const EMPTY: &[u8] = b"PACK\0\0\0\x02\0\0\0\0";

impl Snapshot {
    pub(super) fn authenticate(&mut self, head: &Head, format: Format) -> Result<(), Failure> {
        // A standalone pack also carries the trailer of the whole snapshot.
        if self.bodies.0.len() != 1 {
            return self.write_entries(head, io::sink());
        }
        let hash = Trailer::new(format);
        let mut out = Hashed {
            out: io::sink(),
            hash,
        };
        out.write_all(&self.prefix)?;
        self.write_entries(head, &mut out)?;
        let id = out.hash.finish();
        let file = self.bodies.0.first().ok_or_else(invalid)?;
        let mut buf = [0; 32];
        let trailer = buf.get_mut(..self.width).ok_or_else(invalid)?;
        file.get_ref().read_exact_at(trailer, 12 + file.limit())?;
        if trailer != id.as_bytes() {
            return Err(pack::Error::Checksum.into());
        }
        Ok(())
    }

    pub(in crate::repository) fn export(
        mut self,
        format: Format,
        head: &Head,
        header: &[u8],
        out: impl Write,
    ) -> Result<(), Failure> {
        let count = checkpoint::count(&self.prefix)?;
        let stored = |out: &mut dyn Write| self.write_entries(head, out);
        send(format, header, (count, stored), EMPTY, out)
    }

    /// Send every entry. Each file is checked against its digest before
    /// anything is sent, as a client keeps remains of a pack that breaks
    /// off, and once more on the way.
    pub(super) fn send_whole(
        &mut self,
        format: Format,
        head: &Head,
        rest: &[u8],
        out: &mut Channel<impl Write>,
    ) -> Result<(), Failure> {
        // The entries alone, as this check passes no framing on.
        let total = self.stored(usize::MAX, 0);
        timed("verify-files", || {
            out.check(total, |out| self.write_entries(head, out))
        })?;
        let count = checkpoint::count(&self.prefix)?;
        let stored = |out: &mut dyn Write| self.write_entries(head, out);
        send(format, &[], (count, stored), rest, out)
    }

    /// Send `header`, then the files that are left, from `cut` on in the
    /// oldest of them. Nothing is sent of files that do not add up.
    pub(super) fn send_entries(
        mut self,
        tip: td_git::Tip<'_>,
        cut: Option<checkpoint::Cut>,
        header: &[u8],
        rest: &[u8],
        out: &mut impl Write,
    ) -> Result<(), Failure> {
        let (len, count) = self.tally(tip, cut)?;
        if let (None, [only], EMPTY) = (cut, self.bodies.0.as_mut_slice(), rest) {
            only.get_mut().rewind()?;
            out.write_all(header)?;
            let width = tip.format().width();
            return Ok(copy_exact(only.get_mut(), (len + width) as u64, out)?);
        }
        let stored = |out: &mut dyn Write| {
            if io::copy(&mut self.bodies, out)? != (len - 12) as u64 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            Ok(())
        };
        send(tip.format(), header, (count, stored), rest, out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use super::*;
    use crate::repository::ssh::pace::SlowDisk;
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

    /// The band and bytes of each packet, up to the flush at the end.
    pub(in super::super) fn packets(mut raw: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        loop {
            // A transfer that failed has no flush packet.
            if raw.is_empty() {
                return out;
            }
            let (len, rest) = raw.split_at(4);
            let len = usize::from_str_radix(std::str::from_utf8(len).unwrap(), 16).unwrap();
            if len == 0 {
                assert!(rest.is_empty());
                return out;
            }
            assert!((5..=65_520).contains(&len));
            let (packet, rest) = rest.split_at(len - 4);
            let (band, data) = packet.split_first().unwrap();
            out.push((*band, data.to_vec()));
            raw = rest;
        }
    }

    #[test]
    fn a_client_hears_something_every_few_seconds_while_files_are_checked() {
        let step = Duration::from_millis(300);
        for silent in [false, true] {
            let mut raw = Vec::new();
            let mut channel = Channel::banded(&mut raw, silent, QUIET);
            let mut now = channel.band.as_ref().unwrap().last;
            let mut heard = vec![now];
            let check = |out: &mut Checking<'_, &mut Vec<u8>>| {
                for done in 1..=100 {
                    now += step;
                    let before = out.channel.out.len();
                    out.channel.checked(now, done, 100)?;
                    if out.channel.out.len() > before {
                        heard.push(now);
                    }
                }
                Ok(())
            };
            channel.check(100, check).ok().unwrap();
            heard.push(now);
            let later = heard.iter().skip(1);
            let gap = later.zip(&heard).map(|(b, a)| *b - *a).max().unwrap();
            assert!(gap <= Duration::from_secs(3), "{gap:?} of silence");
            channel.write_all(&[7; BAND + 1]).unwrap();
            channel.finish().unwrap();

            let all = packets(&raw);
            let (signs, pack) = all.split_at(all.len() - 2);
            assert_eq!(pack, [(1, vec![7; BAND]), (1, vec![7])]);
            assert!(signs.len() >= 14, "{}", signs.len());
            if silent {
                assert!(signs.iter().all(|sign| *sign == (1, Vec::new())));
            } else {
                assert!(signs.iter().all(|(band, _)| *band == 2));
                let text = |i: usize| String::from_utf8(signs.get(i).unwrap().1.clone()).unwrap();
                assert_eq!(text(0), "Checking files: 7%\r");
                assert_eq!(text(signs.len() - 1), "Checking files: 100%, done.\n");
            }
        }
    }

    #[test]
    fn a_short_check_and_a_client_without_side_band_get_the_pack_alone() {
        let start = Instant::now();
        let mut raw = Vec::new();
        let mut plain = Channel::plain(&mut raw);
        plain.checked(start + QUIET * 9, 1, 2).unwrap();
        plain.write_all(b"pack").unwrap();
        plain.finish().unwrap();
        assert_eq!(raw, b"pack");
        raw.clear();
        let mut short = Channel::banded(&mut raw, false, QUIET);
        let read = |out: &mut Checking<'_, _>| Ok(out.channel.checked(start, 2, 2)?);
        short.check(2, read).ok().unwrap();
        short.write_all(b"pack").unwrap();
        short.finish().unwrap();
        assert_eq!(packets(&raw), [(1, b"pack".to_vec())]);
    }

    /// The text of band 2, joined.
    pub(in super::super) fn text(raw: &[u8]) -> String {
        let text = packets(raw).into_iter().filter(|(band, _)| *band == 2);
        String::from_utf8(text.flat_map(|(_, text)| text).collect()).unwrap()
    }

    #[test]
    fn only_a_check_that_succeeds_is_called_done_and_only_once() {
        // The time runs out as the last bytes are read.
        let late = |ok: bool| {
            let mut raw = Vec::new();
            let mut channel = Channel::banded(&mut raw, false, QUIET);
            let now = channel.band.as_ref().unwrap().last + QUIET;
            let checked = channel.check(9, |out| {
                out.channel.checked(now, 9, 9)?;
                if ok {
                    Ok(())
                } else {
                    Err(invalid().into())
                }
            });
            assert_eq!(checked.is_ok(), ok);
            text(&raw)
        };
        assert_eq!(
            late(true),
            "Checking files: 100%\rChecking files: 100%, done.\n"
        );
        assert_eq!(late(false), "Checking files: 100%\r");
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
                .send_whole(format, &head, EMPTY, &mut Channel::plain(&mut out))
                .ok()
                .unwrap();
            assert!(out.1 <= 65_536, "one step of {} bytes", out.1);
            assert!(sent == expected);
            // A disk that takes ten minutes for each chunk ends neither the
            // check of all, nor of a suffix.
            let mut slow = SlowDisk::new();
            pin().write_entries(&head, &mut slow).ok().unwrap();
            pin().verify_since(&head, 0, &mut slow).ok().unwrap();
            pin().verify_checkpoint(&head, &mut slow).ok().unwrap();
            assert!(slow.1 >= 20, "{} chunks", slow.1);
        }
    }

    #[test]
    fn counts_past_the_header_and_a_rest_without_one_are_refused() {
        let mut out = Vec::new();
        for (count, rest) in [
            (u32::MAX, b"PACK\0\0\0\x02\0\0\0\x01x".as_slice()),
            (1, b"PACK"),
        ] {
            assert!(send(Format::Sha1, b"header", (count, |_| Ok(())), rest, &mut out).is_err());
        }
        assert!(out.is_empty());
    }
}
