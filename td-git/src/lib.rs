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
    allowance: pack::Allowance,
}

impl<'a> Tip<'a> {
    /// Verify this tip's complete closure without a total of inflated or
    /// reconstructed bytes, for a snapshot this repository stored, each
    /// part of which passed its own bounded admission, or a bundle the
    /// operator chose. The caller bounds the time instead. The per-entry,
    /// per-object and per-chain caps still apply, and advances and reads
    /// keep their own bounded budgets. See td-forge/DESIGN.md.
    pub fn time_bounded(self) -> Self {
        Self {
            allowance: pack::Allowance::Timed,
            ..self
        }
    }

    pub fn from_ref(format: Format, id: &'a str, reference: &'a str) -> Option<Self> {
        (format.valid_id(id) && refs::valid_branch(reference)).then_some(Self {
            format,
            id,
            reference,
            allowance: pack::Allowance::Bounded,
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
            allowance: pack::Allowance::Bounded,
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

/// One receive-pack command among several: a creation (no old ID), an
/// update or a deletion (no new ID), each against its advertised tip.
/// The reference is any well-formed name under refs/, so the receiver
/// can refuse one it does not serve, such as a tag, by name; check
/// `refs::valid_branch` before treating it as a branch.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Command<'a> {
    pub old: Option<pack::Id>,
    pub new: Option<pack::Id>,
    pub reference: &'a str,
}

impl<'a> Command<'a> {
    /// Parse one command packet. Only the first carries capabilities,
    /// which must request report-status and name any object format.
    pub fn parse(format: Format, packet: &'a [u8], first: bool) -> Option<Self> {
        if packet.len() > MAX_PAYLOAD {
            return None;
        }
        let line = str::from_utf8(packet.strip_suffix(b"\n").unwrap_or(packet)).ok()?;
        let (command, caps) = match line.split_once('\0') {
            Some((command, caps)) if first => (command, Some(caps)),
            None if !first => (line, None),
            _ => return None,
        };
        let (old, rest) = command.split_once(' ')?;
        let (new, reference) = rest.split_once(' ')?;
        let id = |text: &'a str| {
            if text.len() == format.width() * 2 && text.bytes().all(|b| b == b'0') {
                Some(None)
            } else {
                format.valid_id(text).then_some(Some(text))
            }
        };
        let (old, new) = (id(old)?, id(new)?);
        let named = reference.len() <= 255
            && reference.starts_with("refs/")
            && reference.bytes().all(|b| b.is_ascii_graphic());
        if old.is_none() && new.is_none() || old == new || !named {
            return None;
        }
        if let Some(caps) = caps {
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
            if !status || !(algorithm || format == Format::Sha1) {
                return None;
            }
        }
        let parsed = |text: Option<&str>| match text {
            Some(text) => pack::Id::from_hex(format, text).map(Some),
            None => Some(None),
        };
        Some(Self {
            old: parsed(old)?,
            new: parsed(new)?,
            reference,
        })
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

/// The tips one advertisement offers: a single branch, or several.
#[derive(Clone, Copy)]
enum Tips<'a> {
    One(&'a str),
    Many(&'a [pack::Id]),
}

/// The most tips one negotiation records wants for.
pub const MAX_TIPS: usize = 1088;

/// Single-ACK negotiation over a bounded list of verified pack boundaries.
/// Even a long history of haves costs constant space.
pub struct Fetch<'a> {
    format: Format,
    tips: Tips<'a>,
    wanted: [u64; MAX_TIPS / 64],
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
        Self::start(tip.format, Tips::One(tip.id), bases)
    }

    /// Offer several tips. A want must name one of them; `wanted`
    /// reports the first position holding each wanted ID. Bases follow
    /// the rule of `with_bases`.
    pub fn with_tips(format: Format, tips: &'a [pack::Id], bases: &'a [pack::Id]) -> Option<Self> {
        (tips.len() <= MAX_TIPS).then(|| Self::start(format, Tips::Many(tips), bases))
    }

    fn start(format: Format, tips: Tips<'a>, bases: &'a [pack::Id]) -> Self {
        Self {
            format,
            tips,
            wanted: [0; MAX_TIPS / 64],
            bases,
            thin: false,
            common: None,
            phase: Phase::First,
            // Without a common base Git can send its entire local history.
            remaining: 1 << 20,
        }
    }

    /// Whether the client asked for the tip at this position.
    pub fn wanted(&self, i: usize) -> bool {
        self.wanted
            .get(i / 64)
            .is_some_and(|word| word & (1 << (i % 64)) != 0)
    }

    fn want(&mut self, id: &str) -> bool {
        match self.tips {
            Tips::One(tip) => id == tip,
            Tips::Many(tips) => {
                let Some(i) = pack::Id::from_hex(self.format, id)
                    .and_then(|id| tips.iter().position(|&tip| tip == id))
                else {
                    return false;
                };
                match self.wanted.get_mut(i / 64) {
                    Some(word) => {
                        *word |= 1 << (i % 64);
                        true
                    }
                    None => false,
                }
            }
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
                    if !self.accepts(caps) || !self.want(id) {
                        return None;
                    }
                    (Phase::Wants, Reply::ReadMore)
                }
                Phase::Wants if line.starts_with("want ") => {
                    if !self.want(line.strip_prefix("want ")?) {
                        return None;
                    }
                    (Phase::Wants, Reply::ReadMore)
                }
                Phase::Haves if line == "done" => (
                    Phase::Closed,
                    self.common.map_or(Reply::SendPack, Reply::SendSince),
                ),
                Phase::Haves => {
                    let id = pack::Id::from_hex(self.format, line.strip_prefix("have ")?)?;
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
            } else if cap.strip_prefix("object-format=") == Some(self.format.name()) && !saw_format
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
    fn several_tips_record_each_want_and_refuse_others() {
        let [a, b, c, base] = [1, 2, 3, 4].map(|n| pack::Id::Sha1([n; 20]));
        let tips = [a, b, c];
        let bases = [base];
        let mut fetch = Fetch::with_tips(Format::Sha1, &tips, &bases).unwrap();
        let first = format!("want {a} ofs-delta thin-pack");
        assert_eq!(fetch.receive(first.as_bytes()), Some(Reply::ReadMore));
        assert_eq!(
            fetch.receive(format!("want {c}\n").as_bytes()),
            Some(Reply::ReadMore)
        );
        assert_eq!(fetch.receive(b""), Some(Reply::ReadMore));
        assert_eq!(
            fetch.receive(format!("have {base}").as_bytes()),
            Some(Reply::Ack(base))
        );
        assert_eq!(fetch.receive(b"done"), Some(Reply::SendSince(0)));
        assert!(fetch.wanted(0) && !fetch.wanted(1) && fetch.wanted(2));
        assert!(!fetch.wanted(MAX_TIPS));
        for unknown in [
            format!("want {base} ofs-delta"),
            format!("want {} ofs-delta", "A".repeat(40)),
        ] {
            let mut fetch = Fetch::with_tips(Format::Sha1, &tips, &bases).unwrap();
            assert_eq!(fetch.receive(unknown.as_bytes()), None);
        }
        let mut fetch = Fetch::with_tips(Format::Sha1, &tips, &bases).unwrap();
        assert_eq!(fetch.receive(first.as_bytes()), Some(Reply::ReadMore));
        assert_eq!(fetch.receive(format!("want {base}").as_bytes()), None);
        let many = [a; MAX_TIPS + 1];
        assert!(Fetch::with_tips(Format::Sha1, &many, &bases).is_none());
        assert!(Fetch::with_tips(Format::Sha1, many.get(..MAX_TIPS).unwrap(), &bases).is_some());
    }

    #[test]
    fn several_commands_create_update_or_delete_one_branch_each() {
        for format in [Format::Sha1, Format::Sha256] {
            let zero = "0".repeat(format.width() * 2);
            let (a, b) = ("a".repeat(zero.len()), "b".repeat(zero.len()));
            let caps = format!("\0report-status object-format={}", format.name());
            let old = pack::Id::from_hex(format, &a);
            fn parse(format: Format, line: &str, first: bool) -> Option<Command<'_>> {
                Command::parse(format, line.as_bytes(), first)
            }
            let [first, second, third] = [
                format!("{a} {b} refs/heads/x{caps}\n"),
                format!("{zero} {b} refs/heads/x"),
                format!("{a} {zero} refs/heads/x"),
            ];
            let update = parse(format, &first, true).unwrap();
            assert_eq!(update.old, old);
            assert_eq!(update.new, pack::Id::from_hex(format, &b));
            assert_eq!(update.reference, "refs/heads/x");
            let create = parse(format, &second, false).unwrap();
            assert_eq!((create.old, create.reference), (None, "refs/heads/x"));
            let delete = parse(format, &third, false).unwrap();
            assert_eq!((delete.old, delete.new), (old, None));
            // The receiver refuses a tag by name rather than hanging up.
            let line = format!("{zero} {b} refs/tags/x");
            let tag = parse(format, &line, false).unwrap();
            assert_eq!(tag.reference, "refs/tags/x");
            for bad in [
                (format!("{a} {b} refs/heads/x"), true),
                (format!("{a} {b} refs/heads/x{caps}"), false),
                (format!("{zero} {zero} refs/heads/x"), false),
                (format!("{a} {a} refs/heads/x"), false),
                (format!("{a} {b} HEAD"), false),
                (format!("{a} {b} refs/heads/a\tb"), false),
                (
                    format!("{a} {b} refs/heads/x\0report-status side-band-64k"),
                    true,
                ),
                (format!("{a} {} refs/heads/x", b.to_uppercase()), false),
            ] {
                assert!(parse(format, &bad.0, bad.1).is_none(), "{bad:?}");
            }
            assert_eq!(
                parse(
                    format,
                    &format!("{a} {b} refs/heads/x\0report-status"),
                    true
                )
                .is_some(),
                format == Format::Sha1
            );
        }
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
