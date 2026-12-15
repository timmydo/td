//! Native Git interchange formats and stateful transfer. See td-forge/DESIGN.md.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use core::str;

#[path = "../../engine/src/crc32.rs"]
mod crc32;
pub mod object;
pub mod pack;
pub mod push;
pub mod refs;
pub mod v2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Sha1,
    Sha256,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    pub fn width(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    fn valid_id(self, id: &str) -> bool {
        id.len() == self.width() * 2
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && id.bytes().any(|b| b != b'0')
    }
}

/// Borrow the canonical wire spelling, including leading zeroes.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Tip<'a> {
    format: Format,
    id: &'a str,
    reference: &'a str,
}

impl<'a> Tip<'a> {
    pub fn from_ref(format: Format, id: &'a str, reference: &'a str) -> Option<Self> {
        (format.valid_id(id) && refs::valid_branch(reference)).then_some(Self {
            format,
            id,
            reference,
        })
    }

    pub fn format(self) -> Format {
        self.format
    }

    pub fn id(self) -> &'a str {
        self.id
    }

    pub fn reference(self) -> &'a str {
        self.reference
    }

    /// One receive-pack command against the advertised tip (None for
    /// creation). The caller checks the destination and following flush.
    pub fn from_push(format: Format, expected: Option<pack::Id>, packet: &'a [u8]) -> Option<Self> {
        if packet.len() > MAX_PAYLOAD {
            return None;
        }
        let line = str::from_utf8(packet.strip_suffix(b"\n").unwrap_or(packet)).ok()?;
        let (command, caps) = line.split_once('\0')?;
        let (old, rest) = command.split_once(' ')?;
        let (id, reference) = rest.split_once(' ')?;
        let matches = match expected {
            None => old.len() == format.width() * 2 && old.bytes().all(|b| b == b'0'),
            Some(tip) => pack::Id::from_hex(format, old) == Some(tip),
        };
        if !matches || id == old || !format.valid_id(id) || !refs::valid_branch(reference) {
            return None;
        }
        let mut status = false;
        let mut algorithm = false;
        for cap in caps.strip_prefix(' ').unwrap_or(caps).split(' ') {
            if cap == "report-status" && !status {
                status = true;
            } else if cap.strip_prefix("object-format=") == Some(format.name()) && !algorithm {
                algorithm = true;
            } else {
                return None;
            }
        }
        (status && (algorithm || format == Format::Sha1)).then_some(Self {
            format,
            id,
            reference,
        })
    }

    /// Parse exactly the textual prefix through the empty line. A single
    /// branch without a prerequisite or filter describes a full snapshot.
    pub fn from_bundle(header: &'a [u8]) -> Option<Self> {
        let text = str::from_utf8(header).ok()?.strip_suffix("\n\n")?;
        let (format, line) = if let Some(line) = text.strip_prefix("# v2 git bundle\n") {
            (Format::Sha1, line)
        } else {
            let (algo, line) = text
                .strip_prefix("# v3 git bundle\n@object-format=")?
                .split_once('\n')?;
            let format = match algo {
                "sha1" => Format::Sha1,
                "sha256" => Format::Sha256,
                _ => return None,
            };
            (format, line)
        };
        let (id, reference) = line.split_once(' ')?;
        Self::from_ref(format, id, reference)
    }

    /// Framing check only. The publisher vouches for the entire pack.
    pub fn accepts_pack(self, prefix: &[u8; 12], size: u64) -> bool {
        matches!(prefix, [b'P', b'A', b'C', b'K', 0, 0, 0, 2 | 3, ..])
            && prefix.get(8..) != Some(&[0; 4])
            && size > (prefix.len() + self.format.width()) as u64
    }
}

/// Both protocols use small client control packets. Packs travel unframed.
pub const MAX_PAYLOAD: usize = 1024;

/// Parse the length of an incoming pkt-line. Zero is flush. Reject
/// reserved lengths, empty data and controls from other protocol versions.
pub fn request_length(prefix: &[u8; 4]) -> Option<usize> {
    if !prefix.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let n = usize::from_str_radix(str::from_utf8(prefix).ok()?, 16).ok()?;
    match n {
        0 => Some(0),
        5.. if n <= MAX_PAYLOAD + 4 => Some(n - 4),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    ReadMore,
    Ack(pack::Id),
    Nak,
    SendPack,
    SendSince(usize),
    Finish,
}

#[derive(Clone, Copy)]
enum Phase {
    First,
    Wants,
    Haves,
    Closed,
}

/// Single-ACK negotiation over a bounded list of verified pack boundaries.
/// Even a long history of haves costs constant space.
pub struct Fetch<'a> {
    tip: Tip<'a>,
    bases: &'a [pack::Id],
    thin: bool,
    common: Option<usize>,
    phase: Phase,
    remaining: usize,
}

impl<'a> Fetch<'a> {
    pub fn new(tip: Tip<'a>) -> Self {
        Self::with_bases(tip, &[])
    }

    /// Each base must cover all objects omitted by sending the suffix
    /// at that position. Only advertise thin-pack with nonempty bases.
    pub fn with_bases(tip: Tip<'a>, bases: &'a [pack::Id]) -> Self {
        Self {
            tip,
            bases,
            thin: false,
            common: None,
            phase: Phase::First,
            // Without a common base Git can send its entire local history.
            remaining: 1 << 20,
        }
    }

    /// An empty slice denotes flush. None refuses the request.
    pub fn receive(&mut self, packet: &[u8]) -> Option<Reply> {
        let phase = core::mem::replace(&mut self.phase, Phase::Closed);
        self.remaining = self.remaining.checked_sub(1)?;
        if packet.len() > MAX_PAYLOAD {
            return None;
        }
        let (next, reply) = if packet.is_empty() {
            match phase {
                Phase::First => (Phase::Closed, Reply::Finish),
                Phase::Wants => (Phase::Haves, Reply::ReadMore),
                Phase::Haves if self.common.is_some() => (Phase::Haves, Reply::ReadMore),
                Phase::Haves => (Phase::Haves, Reply::Nak),
                Phase::Closed => return None,
            }
        } else {
            let line = str::from_utf8(packet.strip_suffix(b"\n").unwrap_or(packet)).ok()?;
            match phase {
                Phase::First => {
                    let (id, caps) = line.strip_prefix("want ")?.split_once(' ')?;
                    if id != self.tip.id || !self.accepts(caps) {
                        return None;
                    }
                    (Phase::Wants, Reply::ReadMore)
                }
                Phase::Wants if line.strip_prefix("want ") == Some(self.tip.id) => {
                    (Phase::Wants, Reply::ReadMore)
                }
                Phase::Haves if line == "done" => (
                    Phase::Closed,
                    self.common.map_or(Reply::SendPack, Reply::SendSince),
                ),
                Phase::Haves => {
                    let id = pack::Id::from_hex(self.tip.format, line.strip_prefix("have ")?)?;
                    let mut reply = Reply::ReadMore;
                    if self.thin && self.common.is_none() {
                        self.common = self.bases.iter().position(|&base| base == id);
                        if self.common.is_some() {
                            reply = Reply::Ack(id);
                        }
                    }
                    (Phase::Haves, reply)
                }
                _ => return None,
            }
        };
        self.phase = next;
        Some(reply)
    }

    fn accepts(&mut self, caps: &str) -> bool {
        let mut offset = false;
        let mut saw_format = false;
        for cap in caps.split(' ') {
            if cap == "ofs-delta" && !offset {
                offset = true;
            } else if cap == "thin-pack" && !self.bases.is_empty() && !self.thin {
                self.thin = true;
            } else if cap.strip_prefix("object-format=") == Some(self.tip.format.name())
                && !saw_format
            {
                saw_format = true;
            } else {
                return false;
            }
        }
        // Stock Git can omit object-format even on a SHA-256 fetch.
        offset
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ID: &str = "0123456789012345678901234567890123456789";
    const HEADER: &[u8] =
        b"# v2 git bundle\n0123456789012345678901234567890123456789 refs/heads/main\n\n";

    #[test]
    fn single_ack_selects_only_the_first_negotiated_boundary() {
        let tip = Tip::from_bundle(HEADER).unwrap();
        let first = pack::Id::Sha1([1; 20]);
        let last = pack::Id::Sha1([2; 20]);
        let bases = [first, last];
        let thin = format!("want {ID} ofs-delta thin-pack");
        let full = format!("want {ID} ofs-delta");
        let have = format!("have {last}");
        let mut fetch = Fetch::with_bases(tip, &bases);
        assert_eq!(fetch.receive(thin.as_bytes()), Some(Reply::ReadMore));
        assert_eq!(fetch.receive(b""), Some(Reply::ReadMore));
        assert_eq!(
            fetch.receive(format!("have {ID}").as_bytes()),
            Some(Reply::ReadMore)
        );
        assert_eq!(fetch.receive(b""), Some(Reply::Nak));
        assert_eq!(fetch.receive(have.as_bytes()), Some(Reply::Ack(last)));
        assert_eq!(
            fetch.receive(format!("have {first}").as_bytes()),
            Some(Reply::ReadMore)
        );
        assert_eq!(fetch.receive(b""), Some(Reply::ReadMore));
        assert_eq!(fetch.receive(b"done"), Some(Reply::SendSince(1)));
        assert_eq!(fetch.receive(b"done"), None);
        for (request, claim) in [(&full, &have), (&thin, &format!("have {ID}"))] {
            let mut fetch = Fetch::with_bases(tip, &bases);
            assert_eq!(fetch.receive(request.as_bytes()), Some(Reply::ReadMore));
            assert_eq!(fetch.receive(b""), Some(Reply::ReadMore));
            assert_eq!(fetch.receive(claim.as_bytes()), Some(Reply::ReadMore));
            assert_eq!(fetch.receive(b"done"), Some(Reply::SendPack));
        }
        assert_eq!(Fetch::new(tip).receive(thin.as_bytes()), None);
        assert_eq!(
            Fetch::with_bases(tip, &bases).receive(format!("{thin} thin-pack").as_bytes()),
            None
        );
    }

    #[test]
    fn only_an_unambiguous_push_with_report_status() {
        for format in [Format::Sha1, Format::Sha256] {
            let zero = "0".repeat(format.width() * 2);
            let id = "a".repeat(zero.len());
            let caps = format!("report-status object-format={}", format.name());
            let command = format!("{zero} {id} refs/heads/task");
            let line = format!("{command}\0 {caps}");
            let tip = Tip::from_push(format, None, line.as_bytes()).unwrap();
            let old = "b".repeat(zero.len());
            let expected = Some(pack::Id::from_hex(format, &old).unwrap());
            let update = line.replace(&zero, &old);
            assert_eq!(
                Tip::from_push(format, expected, update.as_bytes()),
                Some(tip)
            );
            assert!(Tip::from_push(format, None, update.as_bytes()).is_none());
            for wrong in [
                line.clone(),
                update.replace(&id, &zero),
                update.replace(&id, &old),
                update.replace(&old, &"c".repeat(old.len())),
            ] {
                assert!(Tip::from_push(format, expected, wrong.as_bytes()).is_none());
            }
            assert_eq!(tip.id(), id);
            assert_eq!(tip.reference(), "refs/heads/task");
            assert_eq!(tip.format(), format);
            let reversed = format!("{command}\0object-format={} report-status", format.name());
            assert_eq!(Tip::from_push(format, None, reversed.as_bytes()), Some(tip));
            let other = if format == Format::Sha1 {
                "sha256"
            } else {
                "sha1"
            };
            assert_eq!(
                Tip::from_push(format, None, format!("{command}\0{caps}\n").as_bytes()),
                Some(tip)
            );
            assert_eq!(
                Tip::from_push(format, None, format!("{command}\0report-status").as_bytes())
                    .is_some(),
                format == Format::Sha1
            );
            for bad in [
                format!("{command}\0report-status object-format={other}"),
                format!("{line}{}", "x".repeat(MAX_PAYLOAD)),
                line.replace(&zero, &id),
                line.replace(&id, &zero),
                line.replace(&id, &id.to_uppercase()),
                line.replace(&zero, "0"),
                line.replace("heads", "tags"),
                line.replace("task", "bad..name"),
                command.clone(),
                format!("{command}\0"),
                format!("{command}\0 object-format=sha1"),
                format!("{command}\0 {caps} report-status"),
                format!("{command}\0 {caps} object-format=sha1"),
                format!("{line}\0"),
                format!("{line} side-band-64k"),
                format!("{line}\n\n"),
                format!("{command}\0 report-status object-format=other"),
            ] {
                assert!(
                    Tip::from_push(format, None, bad.as_bytes()).is_none(),
                    "{bad:?}"
                );
            }
        }
    }

    #[test]
    fn accepts_only_a_single_public_branch() {
        let tip = Tip::from_bundle(HEADER).unwrap();
        assert_eq!(tip.id(), ID);
        assert_eq!(tip.reference(), "refs/heads/main");
        assert_eq!(tip.format(), Format::Sha1);
        for n in 0..HEADER.len() {
            assert!(Tip::from_bundle(HEADER.get(..n).unwrap()).is_none());
        }
        for name in [
            "",
            "HEAD",
            "HEAD/one",
            "a..b",
            "a/b.lock",
            "a\0b",
            "a/-b",
            ".a",
            "/b",
            "a/",
            "a//b",
            "a b",
            "a\nb",
            "a:b",
            "a.",
            &"a".repeat(201),
        ] {
            let header = format!("# v2 git bundle\n{ID} refs/heads/{name}\n\n");
            assert!(Tip::from_bundle(header.as_bytes()).is_none(), "{name:?}");
        }
        for header in [
            format!("# v2 git bundle\n{ID} refs/tags/v1\n\n"),
            format!("# v2 git bundle\n{ID} refs/heads/a\n{ID} refs/heads/b\n\n"),
            format!("# v2 git bundle\n-{ID} base\n{ID} refs/heads/a\n\n"),
            format!("# v2 git bundle\n{} refs/heads/a\n\n", "0".repeat(40)),
            format!("# v2 git bundle\n{} refs/heads/a\n\n", "A".repeat(40)),
            format!("# v3 git bundle\n@object-format=sha256\n{ID} refs/heads/a\n\n"),
            format!("# v3 git bundle\n@filter=blob:none\n{ID} refs/heads/a\n\n"),
        ] {
            assert!(Tip::from_bundle(header.as_bytes()).is_none(), "{header:?}");
        }
    }

    #[test]
    fn sha256_can_negotiate_with_or_without_explicit_format() {
        let id = "f".repeat(64);
        let header = format!("# v3 git bundle\n@object-format=sha256\n{id} refs/heads/work/a\n\n");
        let tip = Tip::from_bundle(header.as_bytes()).unwrap();
        assert_eq!(tip.format(), Format::Sha256);
        let prefix = b"PACK\0\0\0\x03\0\0\0\x01";
        assert!(!tip.accepts_pack(prefix, 44));
        assert!(tip.accepts_pack(prefix, 45));
        for caps in ["ofs-delta", "ofs-delta object-format=sha256"] {
            let mut fetch = Fetch::new(tip);
            assert_eq!(
                fetch.receive(format!("want {id} {caps}").as_bytes()),
                Some(Reply::ReadMore)
            );
            assert_eq!(fetch.receive(b""), Some(Reply::ReadMore));
            assert_eq!(fetch.receive(format!("have {ID}").as_bytes()), None);
        }
    }

    #[test]
    fn bounds_packet_lengths_and_session_work() {
        assert_eq!(request_length(b"0000"), Some(0));
        assert_eq!(request_length(b"000a"), Some(6));
        assert_eq!(request_length(b"0404"), Some(MAX_PAYLOAD));
        for packet in [
            b"0001", b"0002", b"0003", b"0004", b"+005", b"0405", b"ffff", b"00zz",
        ] {
            assert_eq!(request_length(packet), None);
        }
        let mut fetch = Fetch::new(Tip::from_bundle(HEADER).unwrap());
        let want = format!("want {ID}");
        fetch
            .receive(format!("{want} ofs-delta").as_bytes())
            .unwrap();
        fetch.remaining = 1;
        assert_eq!(fetch.receive(want.as_bytes()), Some(Reply::ReadMore));
        assert_eq!(fetch.receive(b""), None);
    }

    #[test]
    fn client_can_walk_a_long_history_without_a_common_base() {
        let mut fetch = Fetch::new(Tip::from_bundle(HEADER).unwrap());
        fetch
            .receive(format!("want {ID} ofs-delta").as_bytes())
            .unwrap();
        assert_eq!(fetch.receive(b""), Some(Reply::ReadMore));
        for i in 1..=5000 {
            let have = format!("have {i:040x}\n");
            assert_eq!(fetch.receive(have.as_bytes()), Some(Reply::ReadMore));
            if i % 32 == 0 {
                assert_eq!(fetch.receive(b""), Some(Reply::Nak));
            }
        }
        assert_eq!(fetch.receive(b"done"), Some(Reply::SendPack));
        assert_eq!(fetch.receive(b"done"), None);
    }

    #[test]
    fn rejects_unadvertised_requests_and_closes_after_failure() {
        for first in [
            "done",
            "have x",
            &format!("want {ID}"),
            &format!("want {} ofs-delta", "d".repeat(40)),
            &format!("want {ID} ofs-delta side-band"),
            &format!("want {ID} ofs-delta object-format=sha256"),
        ] {
            let mut fetch = Fetch::new(Tip::from_bundle(HEADER).unwrap());
            assert_eq!(fetch.receive(first.as_bytes()), None);
            assert_eq!(fetch.receive(b""), None);
        }
        let mut fetch = Fetch::new(Tip::from_bundle(HEADER).unwrap());
        let want = format!("want {ID} ofs-delta\n");
        assert_eq!(fetch.receive(want.as_bytes()), Some(Reply::ReadMore));
        assert_eq!(fetch.receive(b"done"), None);
        assert_eq!(fetch.receive(want.as_bytes()), None);
    }
}
