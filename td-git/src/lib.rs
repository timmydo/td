//! Native Git interchange formats and stateful transfer. See td-forge/DESIGN.md.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use core::str;

#[path = "../../engine/src/crc32.rs"]
mod crc32;
pub mod lines;
pub mod meter;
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
    /// `ACK id`: the first common commit, without multi_ack_detailed.
    Ack(pack::Id),
    /// `ACK id common`.
    Common(pack::Id),
    /// `ACK id ready`, to a have the server lacks once it can send.
    Ready(pack::Id),
    /// Close a round: `ACK id ready` first when given, then `NAK`.
    Nak(Option<pack::Id>),
    /// `done`: write the final line, then the pack.
    Send(Final),
    Finish,
}

/// What precedes the pack after `done`.
#[derive(Debug, PartialEq, Eq)]
pub enum Final {
    /// `ACK id` naming the last common commit (multi_ack_detailed).
    Ack(pack::Id),
    /// `NAK`: no common commit.
    Nak,
    /// Nothing: the single ACK was already sent.
    Silent,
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

/// The most haves one round, between flushes, may carry. Stock Git's
/// stateful client sends rounds of at most 32; a client that fills a
/// round without reading its acknowledgements only stalls itself.
pub const MAX_ROUND: usize = 16384;

/// The most common commits a server need keep for one selection: Git
/// sends one for each line of history it holds, newest first.
pub const MAX_COMMON: usize = 256;

/// The capabilities a negotiating advertisement offers beyond
/// ofs-delta, which every fetch requires.
pub const NEGOTIATION: &str = "thin-pack multi_ack_detailed side-band-64k no-progress";

/// Upload-pack negotiation (gitprotocol-pack, gitprotocol-capabilities),
/// answering as `git upload-pack` does. The caller's `known` decides
/// each have and keeps the common ones; this state machine holds only
/// the last, so even a long history of haves costs constant space.
/// With multi_ack_detailed each common have is acknowledged, a round of
/// common haves and no unknown ones closes with `ready` before its NAK,
/// and an unknown have after a common one is answered `ready`: any
/// common commit lets the caller send less than everything. Without it
/// only the first common have is acknowledged, as Git's single-ACK mode
/// does. multi_ack and no-done are not offered.
pub struct Fetch<'a> {
    format: Format,
    tips: Tips<'a>,
    wanted: [u64; MAX_TIPS / 64],
    offered: bool,
    thin: bool,
    detailed: bool,
    sideband: bool,
    silent: bool,
    common: Option<pack::Id>,
    round: usize,
    round_common: bool,
    round_other: bool,
    phase: Phase,
    remaining: usize,
}

impl<'a> Fetch<'a> {
    /// Offer only the complete pack: no thin pack, no acknowledgement.
    pub fn new(tip: Tip<'a>) -> Self {
        Self::start(tip.format, Tips::One(tip.id), false)
    }

    /// Offer one tip with NEGOTIATION. The caller must be able to send
    /// what a client holding any common commit lacks.
    pub fn negotiating(tip: Tip<'a>) -> Self {
        Self::start(tip.format, Tips::One(tip.id), true)
    }

    /// Offer several tips with NEGOTIATION. A want must name one of
    /// them; `wanted` reports the first position holding each wanted ID.
    pub fn with_tips(format: Format, tips: &'a [pack::Id]) -> Option<Self> {
        (tips.len() <= MAX_TIPS).then(|| Self::start(format, Tips::Many(tips), true))
    }

    fn start(format: Format, tips: Tips<'a>, offered: bool) -> Self {
        Self {
            format,
            tips,
            wanted: [0; MAX_TIPS / 64],
            offered,
            thin: false,
            detailed: false,
            sideband: false,
            silent: false,
            common: None,
            round: 0,
            round_common: false,
            round_other: false,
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

    /// Whether the client accepts deltas against objects it holds.
    pub fn thin(&self) -> bool {
        self.thin
    }

    /// Whether the client asked for the pack in side-band-64k packets.
    pub fn sideband(&self) -> bool {
        self.sideband
    }

    /// Whether the client shows no progress text to anyone.
    pub fn silent(&self) -> bool {
        self.silent
    }

    /// Whether the wants are complete and haves are being read.
    pub fn negotiating_haves(&self) -> bool {
        matches!(self.phase, Phase::Haves)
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

    /// An empty slice denotes flush. `known` reports whether the server
    /// holds a have as a commit it may treat as common; it is called
    /// once for each have. Ok(None) refuses the request.
    pub fn receive<E>(
        &mut self,
        packet: &[u8],
        known: impl FnOnce(pack::Id) -> Result<bool, E>,
    ) -> Result<Option<Reply>, E> {
        let phase = core::mem::replace(&mut self.phase, Phase::Closed);
        let Some(left) = self.remaining.checked_sub(1) else {
            return Ok(None);
        };
        self.remaining = left;
        if packet.len() > MAX_PAYLOAD {
            return Ok(None);
        }
        let (next, reply) = if packet.is_empty() {
            match phase {
                Phase::First => (Phase::Closed, Reply::Finish),
                Phase::Wants => (Phase::Haves, Reply::ReadMore),
                Phase::Haves => (Phase::Haves, self.flush()),
                Phase::Closed => return Ok(None),
            }
        } else {
            let Some(line) = str::from_utf8(packet.strip_suffix(b"\n").unwrap_or(packet)).ok()
            else {
                return Ok(None);
            };
            match phase {
                Phase::First => {
                    let Some((id, caps)) =
                        line.strip_prefix("want ").and_then(|l| l.split_once(' '))
                    else {
                        return Ok(None);
                    };
                    if !self.accepts(caps) || !self.want(id) {
                        return Ok(None);
                    }
                    (Phase::Wants, Reply::ReadMore)
                }
                Phase::Wants if line.starts_with("want ") => {
                    if !line.strip_prefix("want ").is_some_and(|id| self.want(id)) {
                        return Ok(None);
                    }
                    (Phase::Wants, Reply::ReadMore)
                }
                Phase::Haves if line == "done" => (Phase::Closed, Reply::Send(self.done())),
                Phase::Haves => {
                    let Some(id) = line
                        .strip_prefix("have ")
                        .and_then(|id| pack::Id::from_hex(self.format, id))
                    else {
                        return Ok(None);
                    };
                    self.round += 1;
                    if self.round > MAX_ROUND {
                        return Ok(None);
                    }
                    (Phase::Haves, self.have(id, known(id)?))
                }
                _ => return Ok(None),
            }
        };
        self.phase = next;
        Ok(Some(reply))
    }

    fn have(&mut self, id: pack::Id, known: bool) -> Reply {
        // A complete-pack offer acknowledges nothing.
        if !known || !self.offered {
            self.round_other = true;
            // Git answers ready to a have it lacks once it can send.
            return match self.common {
                Some(_) if self.detailed => Reply::Ready(id),
                _ => Reply::ReadMore,
            };
        }
        self.round_common = true;
        let first = self.common.is_none();
        self.common = Some(id);
        if self.detailed {
            Reply::Common(id)
        } else if first {
            Reply::Ack(id)
        } else {
            Reply::ReadMore
        }
    }

    fn flush(&mut self) -> Reply {
        let ready = self
            .common
            .filter(|_| self.detailed && self.round_common && !self.round_other);
        self.round = 0;
        self.round_common = false;
        self.round_other = false;
        if self.detailed || self.common.is_none() {
            Reply::Nak(ready)
        } else {
            Reply::ReadMore
        }
    }

    fn done(&self) -> Final {
        match self.common {
            Some(id) if self.detailed => Final::Ack(id),
            Some(_) => Final::Silent,
            None => Final::Nak,
        }
    }

    fn accepts(&mut self, caps: &str) -> bool {
        let mut offset = false;
        let mut saw_format = false;
        for cap in caps.split(' ') {
            if cap == "ofs-delta" && !offset {
                offset = true;
            } else if cap == "thin-pack" && self.offered && !self.thin {
                self.thin = true;
            } else if cap == "multi_ack_detailed" && self.offered && !self.detailed {
                self.detailed = true;
            } else if cap == "side-band-64k" && self.offered && !self.sideband {
                self.sideband = true;
            } else if cap == "no-progress" && self.offered && !self.silent {
                self.silent = true;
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

    // Answer a packet as a server holding exactly `held`.
    fn say(fetch: &mut Fetch<'_>, held: &[pack::Id], line: &str) -> Option<Reply> {
        fetch
            .receive(line.as_bytes(), |id| Ok::<_, ()>(held.contains(&id)))
            .unwrap()
    }

    #[test]
    fn multi_ack_detailed_acknowledges_every_common_have_then_ready() {
        let tip = Tip::from_bundle(HEADER).unwrap();
        let [old, older, lost, other] = [1, 2, 3, 4].map(|n| pack::Id::Sha1([n; 20]));
        let held = [old, older];
        let want = format!("want {ID} ofs-delta thin-pack multi_ack_detailed");
        let mut fetch = Fetch::negotiating(tip);
        assert_eq!(say(&mut fetch, &held, &want), Some(Reply::ReadMore));
        assert!(!fetch.negotiating_haves());
        assert_eq!(say(&mut fetch, &held, ""), Some(Reply::ReadMore));
        assert!(fetch.negotiating_haves() && fetch.thin());
        // Unknown haves alone close the round with a bare NAK.
        assert_eq!(
            say(&mut fetch, &held, &format!("have {lost}")),
            Some(Reply::ReadMore)
        );
        assert_eq!(say(&mut fetch, &held, ""), Some(Reply::Nak(None)));
        // A round mixing a common have with one the server lacks: Git
        // answers that later have ready, and the NAK alone.
        assert_eq!(
            say(&mut fetch, &held, &format!("have {old}")),
            Some(Reply::Common(old))
        );
        assert_eq!(
            say(&mut fetch, &held, &format!("have {other}")),
            Some(Reply::Ready(other))
        );
        assert_eq!(say(&mut fetch, &held, ""), Some(Reply::Nak(None)));
        // A round of only common haves ends ready, naming the last.
        assert_eq!(
            say(&mut fetch, &held, &format!("have {older}")),
            Some(Reply::Common(older))
        );
        assert_eq!(say(&mut fetch, &held, ""), Some(Reply::Nak(Some(older))));
        assert_eq!(
            say(&mut fetch, &held, "done"),
            Some(Reply::Send(Final::Ack(older)))
        );
        assert_eq!(say(&mut fetch, &held, "done"), None);
        // Without a common have, done answers NAK.
        let mut fetch = Fetch::negotiating(tip);
        say(&mut fetch, &held, &want).unwrap();
        say(&mut fetch, &held, "").unwrap();
        say(&mut fetch, &held, &format!("have {lost}")).unwrap();
        assert_eq!(
            say(&mut fetch, &held, "done"),
            Some(Reply::Send(Final::Nak))
        );
    }

    #[test]
    fn single_ack_acknowledges_only_the_first_common_have() {
        let tip = Tip::from_bundle(HEADER).unwrap();
        let [old, older, lost] = [1, 2, 3].map(|n| pack::Id::Sha1([n; 20]));
        let held = [old, older];
        let mut seen = Vec::new();
        let mut fetch = Fetch::negotiating(tip);
        for line in [format!("want {ID} ofs-delta"), String::new()] {
            assert_eq!(say(&mut fetch, &held, &line), Some(Reply::ReadMore));
        }
        assert!(!fetch.thin());
        let mut ask = |fetch: &mut Fetch<'_>, line: &str| {
            fetch
                .receive(line.as_bytes(), |id| {
                    seen.push(id);
                    Ok::<_, ()>(held.contains(&id))
                })
                .unwrap()
        };
        assert_eq!(
            ask(&mut fetch, &format!("have {lost}")),
            Some(Reply::ReadMore)
        );
        assert_eq!(ask(&mut fetch, ""), Some(Reply::Nak(None)));
        assert_eq!(
            ask(&mut fetch, &format!("have {old}")),
            Some(Reply::Ack(old))
        );
        // Later haves are still offered to the caller, silently.
        assert_eq!(
            ask(&mut fetch, &format!("have {older}")),
            Some(Reply::ReadMore)
        );
        assert_eq!(
            ask(&mut fetch, &format!("have {lost}")),
            Some(Reply::ReadMore)
        );
        assert_eq!(ask(&mut fetch, ""), Some(Reply::ReadMore));
        assert_eq!(ask(&mut fetch, "done"), Some(Reply::Send(Final::Silent)));
        assert_eq!(seen, [lost, old, older, lost]);
        // A complete-pack offer refuses the negotiating capabilities.
        for caps in NEGOTIATION.split(' ').chain(["multi_ack", "side-band"]) {
            let line = format!("want {ID} ofs-delta {caps}");
            assert_eq!(say(&mut Fetch::new(tip), &held, &line), None, "{caps}");
            let mut fetch = Fetch::negotiating(tip);
            let taken = say(&mut fetch, &held, &line).is_some();
            assert_eq!(taken, NEGOTIATION.split(' ').any(|c| c == caps), "{caps}");
            assert_eq!(fetch.sideband(), caps == "side-band-64k");
            assert_eq!(fetch.silent(), caps == "no-progress");
        }
        for repeated in [
            "thin-pack thin-pack",
            "multi_ack_detailed multi_ack_detailed",
            "side-band-64k side-band-64k",
            "no-progress no-progress",
        ] {
            let line = format!("want {ID} ofs-delta {repeated}");
            assert_eq!(say(&mut Fetch::negotiating(tip), &held, &line), None);
        }
    }

    #[test]
    fn a_failing_lookup_propagates_and_rounds_are_bounded() {
        let tip = Tip::from_bundle(HEADER).unwrap();
        let mut fetch = Fetch::negotiating(tip);
        say(
            &mut fetch,
            &[],
            &format!("want {ID} ofs-delta multi_ack_detailed"),
        )
        .unwrap();
        say(&mut fetch, &[], "").unwrap();
        let have = format!("have {}", pack::Id::Sha1([1; 20]));
        assert_eq!(fetch.receive(have.as_bytes(), |_| Err("io")), Err("io"));
        let mut fetch = Fetch::negotiating(tip);
        say(
            &mut fetch,
            &[],
            &format!("want {ID} ofs-delta multi_ack_detailed"),
        )
        .unwrap();
        say(&mut fetch, &[], "").unwrap();
        for _ in 0..2 {
            for _ in 0..MAX_ROUND {
                assert_eq!(say(&mut fetch, &[], &have), Some(Reply::ReadMore));
            }
            assert_eq!(say(&mut fetch, &[], ""), Some(Reply::Nak(None)));
        }
        for _ in 0..MAX_ROUND {
            say(&mut fetch, &[], &have).unwrap();
        }
        assert_eq!(say(&mut fetch, &[], &have), None);
    }

    #[test]
    fn several_tips_record_each_want_and_refuse_others() {
        let [a, b, c, base] = [1, 2, 3, 4].map(|n| pack::Id::Sha1([n; 20]));
        let tips = [a, b, c];
        let mut fetch = Fetch::with_tips(Format::Sha1, &tips).unwrap();
        let first = format!("want {a} ofs-delta thin-pack multi_ack_detailed");
        assert_eq!(say(&mut fetch, &[base], &first), Some(Reply::ReadMore));
        assert_eq!(
            say(&mut fetch, &[base], &format!("want {c}\n")),
            Some(Reply::ReadMore)
        );
        assert_eq!(say(&mut fetch, &[base], ""), Some(Reply::ReadMore));
        assert_eq!(
            say(&mut fetch, &[base], &format!("have {base}")),
            Some(Reply::Common(base))
        );
        assert_eq!(
            say(&mut fetch, &[base], "done"),
            Some(Reply::Send(Final::Ack(base)))
        );
        assert!(fetch.wanted(0) && !fetch.wanted(1) && fetch.wanted(2));
        assert!(!fetch.wanted(MAX_TIPS));
        for unknown in [
            format!("want {base} ofs-delta"),
            format!("want {} ofs-delta", "A".repeat(40)),
        ] {
            let mut fetch = Fetch::with_tips(Format::Sha1, &tips).unwrap();
            assert_eq!(say(&mut fetch, &[], &unknown), None);
        }
        let mut fetch = Fetch::with_tips(Format::Sha1, &tips).unwrap();
        assert_eq!(say(&mut fetch, &[], &first), Some(Reply::ReadMore));
        assert_eq!(say(&mut fetch, &[], &format!("want {base}")), None);
        let many = [a; MAX_TIPS + 1];
        assert!(Fetch::with_tips(Format::Sha1, &many).is_none());
        assert!(Fetch::with_tips(Format::Sha1, many.get(..MAX_TIPS).unwrap()).is_some());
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
        let held = pack::Id::Sha256([7; 32]);
        for caps in ["ofs-delta", "ofs-delta object-format=sha256"] {
            let mut fetch = Fetch::negotiating(tip);
            let want = format!("want {id} {caps} multi_ack_detailed");
            assert_eq!(say(&mut fetch, &[held], &want), Some(Reply::ReadMore));
            assert_eq!(say(&mut fetch, &[held], ""), Some(Reply::ReadMore));
            // A SHA-1 spelling is refused; a SHA-256 have is weighed.
            let mut short = Fetch::negotiating(tip);
            say(&mut short, &[], &want).unwrap();
            say(&mut short, &[], "").unwrap();
            assert_eq!(say(&mut short, &[], &format!("have {ID}")), None);
            assert_eq!(
                say(&mut fetch, &[held], &format!("have {held}")),
                Some(Reply::Common(held))
            );
            assert_eq!(
                say(&mut fetch, &[held], "done"),
                Some(Reply::Send(Final::Ack(held)))
            );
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
        say(&mut fetch, &[], &format!("{want} ofs-delta")).unwrap();
        fetch.remaining = 1;
        assert_eq!(say(&mut fetch, &[], &want), Some(Reply::ReadMore));
        assert_eq!(say(&mut fetch, &[], ""), None);
    }

    #[test]
    fn client_can_walk_a_long_history_without_a_common_base() {
        let mut fetch = Fetch::new(Tip::from_bundle(HEADER).unwrap());
        say(&mut fetch, &[], &format!("want {ID} ofs-delta")).unwrap();
        assert_eq!(say(&mut fetch, &[], ""), Some(Reply::ReadMore));
        for i in 1..=5000 {
            let have = format!("have {i:040x}\n");
            assert_eq!(say(&mut fetch, &[], &have), Some(Reply::ReadMore));
            if i % 32 == 0 {
                assert_eq!(say(&mut fetch, &[], ""), Some(Reply::Nak(None)));
            }
        }
        assert_eq!(say(&mut fetch, &[], "done"), Some(Reply::Send(Final::Nak)));
        assert_eq!(say(&mut fetch, &[], "done"), None);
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
            &format!("want {ID} ofs-delta multi_ack"),
            &format!("want {ID} ofs-delta no-done"),
        ] {
            let mut fetch = Fetch::negotiating(Tip::from_bundle(HEADER).unwrap());
            assert_eq!(say(&mut fetch, &[], first), None);
            assert_eq!(say(&mut fetch, &[], ""), None);
        }
        let mut fetch = Fetch::new(Tip::from_bundle(HEADER).unwrap());
        let want = format!("want {ID} ofs-delta\n");
        assert_eq!(say(&mut fetch, &[], &want), Some(Reply::ReadMore));
        assert_eq!(say(&mut fetch, &[], "done"), None);
        assert_eq!(say(&mut fetch, &[], &want), None);
        // A have before the wants' flush, and a shallow request, end it.
        for line in [
            format!("have {}", pack::Id::Sha1([1; 20])),
            format!("shallow {ID}"),
        ] {
            let mut fetch = Fetch::negotiating(Tip::from_bundle(HEADER).unwrap());
            say(&mut fetch, &[], &want).unwrap();
            assert_eq!(say(&mut fetch, &[], &line), None);
        }
    }
}
