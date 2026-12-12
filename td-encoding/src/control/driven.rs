//! Semantic inputs and outcomes of the driving protocol.

mod route;

pub use route::{request_into, Command, Target};

use crate::control;
use td_std::string::String;
use td_std::vec::Vec;

/// Request bytes checked for a valid envelope and bounded field count.
/// The consumer checks the verb and its arguments during dispatch.
pub struct Payload {
    bytes: Vec<u8>,
}

impl Payload {
    /// The validated request line.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn validate(payload: &[u8]) -> Result<u64, control::Refusal<control::Error>> {
        let line = control::envelope_as::<control::Error>(payload)?;
        let id = line.id;
        line.arguments_into(&mut [""; ARGUMENTS])
            .map_err(|error| control::Refusal { id, error })?;
        Ok(id)
    }
}

impl control::Parse for Payload {
    type Error = control::Error;

    fn parse(payload: &[u8]) -> Result<Self, control::Refusal<control::Error>> {
        let id = Self::validate(payload)?;
        let admission = td_alloc::Alloc::UNLIMITED;
        let bytes = td_alloc::copy_vec(&admission, payload).map_err(|_| control::Refusal {
            id,
            error: control::Error::Limit,
        })?;
        Ok(Self { bytes })
    }

    fn parse_owned(bytes: Vec<u8>) -> Result<Self, control::Refusal<control::Error>> {
        Self::validate(&bytes)?;
        Ok(Self { bytes })
    }
}

/// One state success in caller storage. The transport checks the final size.
pub struct StateReply<'a> {
    id: u64,
    out: &'a mut String,
    admission: &'a dyn td_alloc::Reservations,
}

impl<'a> StateReply<'a> {
    pub fn new(id: u64, out: &'a mut String, admission: &'a dyn td_alloc::Reservations) -> Self {
        Self { id, out, admission }
    }

    /// Append a repeatable body or leave prior text intact.
    /// Large replies may format twice.
    pub fn send(self, body: impl core::fmt::Display) -> control::Result<()> {
        control::append_display_ok(self.admission, self.out, self.id, body)
    }

    /// Format fallible fields once under a model's borrowed allowance.
    pub fn stream_in(
        self,
        admission: &dyn td_alloc::Reservations,
        body: impl FnOnce(&mut StateWriter<'_>) -> control::Result<()>,
    ) -> control::Result<()> {
        let start = self.out.len();
        let mut writer = StateWriter {
            out: self.out,
            admission,
        };
        write!(
            writer,
            "{}",
            control::Success {
                id: self.id,
                body: ""
            }
        )?;
        body(&mut writer).inspect_err(|_| self.out.truncate(start))
    }
}

/// Append-only state fields. Each write rolls back on refusal.
pub struct StateWriter<'a> {
    out: &'a mut String,
    admission: &'a dyn td_alloc::Reservations,
}

impl StateWriter<'_> {
    pub fn write_fmt(&mut self, args: core::fmt::Arguments<'_>) -> control::Result<()> {
        td_alloc::write_fmt_in(self.admission, self.out, args).map_err(|_| control::Error::Limit)
    }
}

/// The caller's output for one consumer-specific verb. A mutable
/// controller lends its allowance when sending the reply.
pub struct CustomReply<'a> {
    id: u64,
    out: &'a mut String,
}

impl<'a> CustomReply<'a> {
    pub fn new(id: u64, out: &'a mut String) -> Self {
        Self { id, out }
    }

    /// Reserve a complete line before encoding any of the fields.
    pub fn send_fields<const N: usize>(
        self,
        admission: &dyn td_alloc::Reservations,
        fields: control::Fields<'_, N>,
    ) -> control::Result<()> {
        let bytes = control::success_len(self.id, fields.body_bytes()?)?;
        control::reply::append_line(
            admission,
            self.out,
            control::Success {
                id: self.id,
                body: fields,
            },
            bytes,
        )
    }

    /// Send a repeatable result before committing any effects.
    pub fn send(
        self,
        admission: &dyn td_alloc::Reservations,
        body: impl core::fmt::Display,
    ) -> control::Result<()> {
        control::append_display_ok(admission, self.out, self.id, body)
    }
}

/// Incremental FNV-1a for comparing frame bytes, without any security claim.
pub struct Fnv1a64(u64);

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self(0xcbf29ce484222325)
    }
}

impl Fnv1a64 {
    #[inline]
    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }

    pub fn finish(self) -> u64 {
        self.0
    }
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut digest = Fnv1a64::default();
    digest.update(bytes);
    digest.finish()
}

/// The body of a frame reply. The UI supplies validated geometry and RGB bytes.
pub struct FrameDigest {
    pub width: usize,
    pub height: usize,
    pub scale: usize,
    pub digest: u64,
}

impl core::fmt::Display for FrameDigest {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{}\t{}\t{}\t{:016x}",
            self.width, self.height, self.scale, self.digest
        )
    }
}

/// The dimensions preceding a text or frame-page reply's hex field.
pub enum Readback {
    Text {
        rows: usize,
        columns: usize,
    },
    FramePage {
        width: usize,
        height: usize,
        offset: usize,
    },
}

impl Readback {
    /// Success header, dimensions and final tab, even at maximum widths.
    pub const MAX_PREFIX: usize = b"1\t\tok\t\t\t\t".len()
        + (u64::MAX.ilog10() as usize + 1)
        + 3 * (usize::MAX.ilog10() as usize + 1);
}

/// A text or frame-page success sized before reserving output storage.
pub struct ReadbackReply {
    header: [u8; Readback::MAX_PREFIX],
    header_len: usize,
    total: usize,
}

impl Readback {
    /// The byte count is the original RGB or UTF-8 length, before hex.
    /// Framing still checks the final transport ceiling.
    pub fn reply(&self, id: u64, bytes: usize) -> super::Result<ReadbackReply> {
        use super::{Error::Limit, HexField, Success};
        let mut header = [0; Self::MAX_PREFIX];
        let header_len = Success {
            id,
            body: format_args!("{self}\t"),
        }
        .measure(&mut header)?;
        if header_len > header.len() {
            return Err(Limit);
        }
        let total = header_len
            .checked_add(HexField::encoded_len(bytes)?)
            .ok_or(Limit)?;
        Ok(ReadbackReply {
            header,
            header_len,
            total,
        })
    }
}

impl ReadbackReply {
    pub fn line_bytes(&self) -> usize {
        self.total
    }

    /// Append a page, retaining the original text on refusal.
    pub fn append_bytes(
        &self,
        admission: &dyn td_alloc::Reservations,
        out: &mut String,
        bytes: &[u8],
    ) -> control::Result<()> {
        self.append_in(admission, out, |line| self.write_bytes(line, bytes))
    }

    /// Append visible text, retaining the original text on refusal.
    pub fn append_text(
        &self,
        admission: &dyn td_alloc::Reservations,
        out: &mut String,
        chars: impl Iterator<Item = char>,
    ) -> control::Result<()> {
        self.append_in(admission, out, |line| self.write_text(line, chars))
    }

    fn append_in(
        &self,
        admission: &dyn td_alloc::Reservations,
        out: &mut String,
        encode: impl FnOnce(&mut [u8]) -> control::Result<()>,
    ) -> control::Result<()> {
        // The iterator may unwind while the string is on loan as bytes.
        struct Loan<'a> {
            out: &'a mut String,
            bytes: Vec<u8>,
            start: usize,
        }
        impl Drop for Loan<'_> {
            fn drop(&mut self) {
                self.bytes.truncate(self.start);
                // Only the tail was writable. The prefix is still UTF-8.
                if let Ok(prefix) = String::from_utf8(core::mem::take(&mut self.bytes)) {
                    *self.out = prefix;
                }
            }
        }
        let mut loan = Loan {
            start: out.len(),
            bytes: core::mem::take(out).into_bytes(),
            out,
        };
        control::buffer::append_bytes(admission, &mut loan.bytes, self.total, encode)?;
        let text = String::from_utf8(core::mem::take(&mut loan.bytes)).map_err(|err| {
            loan.bytes = err.into_bytes();
            control::Error::Protocol
        })?;
        drop(loan);
        *out = text;
        Ok(())
    }

    /// Short storage stays intact. Discard the line if the input length
    /// differs from the one supplied for sizing.
    fn write_into(
        &self,
        out: &mut [u8],
        encode: impl FnOnce(&mut [u8]) -> Option<usize>,
    ) -> super::Result<()> {
        use super::Error::Limit;
        let line = out.get_mut(..self.total).ok_or(Limit)?;
        let (head, field) = line.split_at_mut_checked(self.header_len).ok_or(Limit)?;
        head.copy_from_slice(self.header.get(..self.header_len).ok_or(Limit)?);
        let written = encode(field).ok_or(Limit)?;
        if written == 0 && field.len() == 1 {
            field.fill(b'-');
        } else if written != field.len() {
            return Err(Limit);
        }
        Ok(())
    }

    pub fn write_bytes(&self, out: &mut [u8], bytes: &[u8]) -> super::Result<()> {
        self.write_into(out, |field| crate::hex_into(bytes, field))
    }

    pub fn write_text(
        &self,
        out: &mut [u8],
        mut chars: impl Iterator<Item = char>,
    ) -> super::Result<()> {
        self.write_into(out, |field| {
            chars.try_fold(0, |used, scalar| {
                let mut scratch = [0; 4];
                let bytes = scalar.encode_utf8(&mut scratch).as_bytes();
                let written = crate::hex_into(bytes, field.get_mut(used..)?)?;
                used.checked_add(written)
            })
        })
    }
}

impl core::fmt::Display for Readback {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Text { rows, columns } => write!(f, "{rows}\t{columns}"),
            Self::FramePage {
                width,
                height,
                offset,
            } => write!(f, "{width}\t{height}\t{offset}"),
        }
    }
}

/// The modifier roles a state holds, as a chord names them: `C-` control,
/// `M-` alt, `S-` shift, in that order, and `-` alone for none.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Held {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Held {
    /// The chord prefix: `C-M-S-` with the absent roles left out, `-`
    /// for none.
    pub const fn prefix(self) -> &'static str {
        match (self.control, self.alt, self.shift) {
            (false, false, false) => "-",
            (false, false, true) => "S-",
            (false, true, false) => "M-",
            (false, true, true) => "M-S-",
            (true, false, false) => "C-",
            (true, false, true) => "C-S-",
            (true, true, false) => "C-M-",
            (true, true, true) => "C-M-S-",
        }
    }

    /// A prefix as `prefix` writes it, and nothing else.
    pub fn parse(text: &str) -> Option<Self> {
        if text == "-" {
            return Some(Self::default());
        }
        let mut held = Self::default();
        let mut rest = text;
        for (mark, slot) in [
            ("C-", &mut held.control),
            ("M-", &mut held.alt),
            ("S-", &mut held.shift),
        ] {
            if let Some(after) = rest.strip_prefix(mark) {
                *slot = true;
                rest = after;
            }
        }
        (rest.is_empty() && held != Self::default()).then_some(held)
    }
}

use super::actions::KEY_BYTES;

/// Fields after the verb in one request.
pub const ARGUMENTS: usize = 8;
/// Frame bytes in one `frame-page` reply, hex-encoded to half a frame.
pub const PAGE_BYTES: usize = 256 * 1024;
/// Wheel deltas in whole rows or columns per request.
pub const WHEEL_LIMIT: i32 = 16_777_216;
/// The generic verbs. One of these with fields it does not take is
/// `protocol` at the router; only other names reach a consumer's
/// `request`.
pub const VERBS: &[&str] = &[
    "state",
    "actions",
    "action",
    "key",
    "held",
    "pointer",
    "wheel",
    "resize",
    "focus",
    "tick",
    "text",
    "frame",
    "frame-page",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerPhase {
    Press,
    Move,
    Release,
}

/// What a dispatch did, as the reply words it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Changed,
    Ignored,
    Quit,
}

impl Outcome {
    /// Bytes to reserve before dispatch, regardless of the result.
    pub fn reply_capacity(id: u64) -> super::Result<usize> {
        let longest = [Self::Changed, Self::Ignored, Self::Quit]
            .into_iter()
            .map(|outcome| outcome.word().len())
            .max()
            .unwrap_or(0);
        super::success_len(id, longest)
    }

    pub const fn word(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Ignored => "ignored",
            Self::Quit => "quit",
        }
    }
}

/// Space for any successful outcome, reserved before dispatch.
pub struct OutcomeReply<'a> {
    id: u64,
    out: &'a mut String,
}

impl<'a> OutcomeReply<'a> {
    /// Only the destination stays borrowed while the consumer acts.
    pub fn reserve(
        admission: &dyn td_alloc::Reservations,
        out: &'a mut String,
        id: u64,
    ) -> control::Result<Self> {
        td_alloc::reserve_string_in(admission, out, Outcome::reply_capacity(id)?)
            .map_err(|_| control::Error::Limit)?;
        Ok(Self { id, out })
    }

    pub fn send(self, outcome: Outcome) -> control::Result<()> {
        control::append_ok(&td_alloc::Alloc::new(0), self.out, self.id, outcome.word())
    }
}

/// One semantic input, as the keyboard, pointer, compositor or clock would
/// deliver it; the consumer's own key table turns a chord into an action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Input<'a> {
    Key {
        chord: &'a str,
    },
    /// The modifiers held changed, with no key under them; the keyboard
    /// reports it once per change, and on
    /// the wire `held` names them as a chord prefix (`C-M-S-`, `-` for
    /// none).
    Held(Held),
    Pointer {
        phase: PointerPhase,
        x: u32,
        y: u32,
    },
    Wheel {
        rows: i32,
        columns: i32,
    },
    Resize {
        width: usize,
        height: usize,
        scale: u8,
    },
    Focus(bool),
    Tick(u64),
}

/// A frame digest or a page with a validated limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameRequest {
    page: Option<(usize, usize)>,
}

/// A caller's tight RGB rows and the geometry used to paint them.
pub struct RgbFrame<'a> {
    pub width: usize,
    pub height: usize,
    pub scale: usize,
    pub rgb: &'a [u8],
}

impl FrameRequest {
    /// Append the requested digest or page. The renderer owns raster limits.
    pub fn append_in(
        self,
        admission: &dyn td_alloc::Reservations,
        out: &mut String,
        id: u64,
        frame: RgbFrame<'_>,
    ) -> control::Result<()> {
        use control::Error::{Limit, Protocol};
        let RgbFrame {
            width,
            height,
            scale,
            rgb,
        } = frame;
        let len = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(3))
            .ok_or(Limit)?;
        if width == 0 || height == 0 || scale == 0 || rgb.len() != len {
            return Err(Protocol);
        }
        if let Some((offset, limit)) = self.page {
            let rest = rgb.get(offset..).ok_or(Protocol)?;
            let page = rest.get(..limit).unwrap_or(rest);
            Readback::FramePage {
                width,
                height,
                offset,
            }
            .reply(id, page.len())?
            .append_bytes(admission, out, page)
        } else {
            control::append_display_ok(
                admission,
                out,
                id,
                FrameDigest {
                    width,
                    height,
                    scale,
                    digest: fnv1a64(rgb),
                },
            )
        }
    }
}

/// One read of the current scene. Rendering stays with the consumer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Capture {
    Text,
    Frame(FrameRequest),
}

/// A syntactically valid request. Dispatch still checks action names,
/// action arguments and the target's rendering limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Request<'a> {
    State,
    Actions,
    Action(&'a str, &'a [&'a str]),
    Input(Input<'a>),
    Capture(Capture),
    Custom(&'a str, &'a [&'a str]),
}

/// Parse fields after envelope validation. Borrow the fields and use the
/// caller's fixed storage for the decoded key chord.
pub fn parse<'a>(
    name: &'a str,
    arguments: &'a [&'a str],
    storage: &'a mut [u8; KEY_BYTES],
) -> super::Result<Request<'a>> {
    use super::{
        decimal, size,
        Error::{Limit, Protocol},
    };
    if arguments.len() > ARGUMENTS {
        return Err(Protocol);
    }
    Ok(match (name, arguments) {
        ("state", []) => Request::State,
        ("actions", []) => Request::Actions,
        ("action", [action, rest @ ..]) => Request::Action(action, rest),
        ("key", [chord]) => {
            let chord =
                core::str::from_utf8(super::unhex_into(chord, storage)?).map_err(|_| Protocol)?;
            if !super::actions::valid_chord(chord) {
                return Err(Protocol);
            }
            Request::Input(Input::Key { chord })
        }
        ("held", [held]) => Request::Input(Input::Held(Held::parse(held).ok_or(Protocol)?)),
        ("pointer", [phase, x, y]) => {
            let phase = match *phase {
                "press" => PointerPhase::Press,
                "move" => PointerPhase::Move,
                "release" => PointerPhase::Release,
                _ => return Err(Protocol),
            };
            let x = u32::try_from(decimal(x)?).map_err(|_| Protocol)?;
            let y = u32::try_from(decimal(y)?).map_err(|_| Protocol)?;
            Request::Input(Input::Pointer { phase, x, y })
        }
        ("wheel", [rows, columns]) => Request::Input(Input::Wheel {
            rows: super::signed(rows, WHEEL_LIMIT)?,
            columns: super::signed(columns, WHEEL_LIMIT)?,
        }),
        ("resize", [width, height, scale]) => {
            let width = size(width)?;
            let height = size(height)?;
            let scale = u8::try_from(decimal(scale)?).map_err(|_| Protocol)?;
            Request::Input(Input::Resize {
                width,
                height,
                scale,
            })
        }
        ("focus", [focused]) => Request::Input(Input::Focus(super::boolean(focused)?)),
        ("tick", [now]) => Request::Input(Input::Tick(decimal(now)?)),
        ("text", []) => Request::Capture(Capture::Text),
        ("frame", []) => Request::Capture(Capture::Frame(FrameRequest { page: None })),
        ("frame-page", [offset, limit]) => {
            let offset = size(offset)?;
            let limit = size(limit)?;
            if limit == 0 {
                return Err(Protocol);
            }
            if limit > PAGE_BYTES {
                return Err(Limit);
            }
            Request::Capture(Capture::Frame(FrameRequest {
                page: Some((offset, limit)),
            }))
        }
        (verb, _) if VERBS.contains(&verb) => return Err(Protocol),
        _ => Request::Custom(name, arguments),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_set_has_one_round_tripping_prefix() {
        for bits in 0..8 {
            let held = Held {
                control: bits & 4 != 0,
                alt: bits & 2 != 0,
                shift: bits & 1 != 0,
            };
            assert_eq!(Held::parse(held.prefix()), Some(held));
        }
    }

    #[test]
    fn syntax_precedes_consumer_dispatch() {
        use super::super::Error::{Limit, Protocol};
        let mut key = [0; KEY_BYTES];
        assert_eq!(
            parse("key", &["e78cab"], &mut key),
            Ok(Request::Input(Input::Key { chord: "猫" }))
        );
        for invalid in ["-", "FF", "ff", "00", "090a", &"61".repeat(KEY_BYTES + 1)] {
            assert_eq!(parse("key", &[invalid], &mut key), Err(Protocol));
        }
        assert_eq!(
            parse("pointer", &["press", "4294967296", "0"], &mut key),
            Err(Protocol)
        );
        assert_eq!(
            parse("wheel", &["-16777216", "+1"], &mut key),
            Err(Protocol)
        );
        assert_eq!(parse("frame-page", &["0", "0"], &mut key), Err(Protocol));
        assert_eq!(parse("frame-page", &["0", "262145"], &mut key), Err(Limit));
        assert_eq!(
            parse("frame-page", &["bad", "262145"], &mut key),
            Err(Protocol)
        );
        assert_eq!(
            parse("action", &["x", ""], &mut key),
            Ok(Request::Action("x", &[""]))
        );
        assert_eq!(
            parse("extension", &["x", ""], &mut key),
            Ok(Request::Custom("extension", &["x", ""]))
        );
        assert_eq!(
            parse("extension", &[""; ARGUMENTS + 1], &mut key),
            Err(Protocol)
        );
        for name in VERBS {
            assert_eq!(
                parse(name, &[], &mut key).is_ok(),
                matches!(*name, "state" | "actions" | "frame" | "text")
            );
            assert!(!matches!(
                parse(name, &[""], &mut key),
                Ok(Request::Custom(..))
            ));
        }
    }

    #[test]
    fn outcome_capacity_fits_the_longest_success_exactly() {
        for id in [0, 9, 10, u64::MAX] {
            let lengths = [
                (Outcome::Changed, "changed"),
                (Outcome::Ignored, "ignored"),
                (Outcome::Quit, "quit"),
            ]
            .map(|(outcome, expected)| {
                assert_eq!(outcome.word(), expected);
                super::super::Success {
                    id,
                    body: outcome.word(),
                }
                .to_string()
                .len()
            });
            assert_eq!(
                Outcome::reply_capacity(id),
                Ok(lengths.into_iter().max().unwrap_or(0))
            );
        }
    }

    #[test]
    fn frame_digest_is_stable_across_splits_and_padded_on_the_wire() {
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a64(b"foobar"), 0x85944171f73967e8);
        let mut digest = Fnv1a64::default();
        digest.update(b"foo");
        digest.update(b"");
        digest.update(b"bar");
        assert_eq!(digest.finish(), fnv1a64(b"foobar"));
        let frame = FrameDigest {
            width: 320,
            height: 200,
            scale: 2,
            digest: 0xabc,
        };
        assert_eq!(frame.to_string(), "320\t200\t2\t0000000000000abc");
    }

    #[test]
    fn readback_headers_fit_through_the_last_tab() {
        use super::super::Success;
        let text = Readback::Text {
            rows: 2,
            columns: 9,
        };
        assert_eq!(text.to_string(), "2\t9");
        let n = usize::MAX;
        let page = Readback::FramePage {
            width: n,
            height: n,
            offset: n,
        };
        let mut storage = [0; Readback::MAX_PREFIX];
        let id = u64::MAX;
        let line = Success {
            id,
            body: format_args!("{page}\t"),
        };
        assert_eq!(line.measure(&mut storage), Ok(storage.len()));
        assert_eq!(
            storage.as_slice(),
            format!("1\t{id}\tok\t{n}\t{n}\t{n}\t").as_bytes()
        );
    }

    #[test]
    fn readback_writes_exact_lines_and_rejects_size_mismatches() -> super::super::Result<()> {
        use super::super::{Error::Limit, MAX_FRAME};
        let text = Readback::Text {
            rows: 2,
            columns: 8,
        };
        let input = "é\n猫";
        let reply = text.reply(9, input.len())?;
        const EXPECTED: &[u8] = b"1\t9\tok\t2\t8\tc3a90ae78cab";
        assert_eq!(reply.line_bytes(), EXPECTED.len());
        let mut short = [42; EXPECTED.len() - 1];
        assert_eq!(reply.write_text(&mut short, input.chars()), Err(Limit));
        assert!(short.iter().all(|b| *b == 42));
        let mut out = [42; EXPECTED.len()];
        assert_eq!(reply.write_text(&mut out, "".chars()), Err(Limit));
        assert_eq!(reply.write_text(&mut out, "too long".chars()), Err(Limit));
        reply.write_text(&mut out, input.chars())?;
        assert_eq!(&out, EXPECTED);
        let page = Readback::FramePage {
            width: 3,
            height: 1,
            offset: 9,
        };
        let empty = page.reply(10, 0)?;
        assert_eq!(empty.write_bytes(&mut out, b"x"), Err(Limit));
        out.fill(42);
        empty.write_bytes(&mut out, b"")?;
        assert_eq!(
            out.get(..empty.line_bytes()),
            Some(b"1\t10\tok\t3\t1\t9\t-".as_slice())
        );
        assert_eq!(out.get(empty.line_bytes()), Some(&42));
        assert!(text.reply(1, MAX_FRAME)?.line_bytes() > MAX_FRAME);
        assert!(matches!(page.reply(u64::MAX, usize::MAX / 2), Err(Limit)));
        Ok(())
    }

    #[test]
    fn custom_fields_share_one_reservation_and_preserve_the_prefix() -> control::Result<()> {
        use control::{Field, Fields};
        let bytes = [0xba; 513];
        let fields = || Fields([Field::Text("猫"), Field::Hex(&bytes), Field::Hex(b"")]);
        let mut out = String::from("prefix");
        let none = td_alloc::Alloc::new(0);
        assert_eq!(
            CustomReply::new(7, &mut out).send_fields(&none, fields()),
            Err(control::Error::Limit)
        );
        assert_eq!(out, "prefix");
        let expected = format!("prefix1\t7\tok\t猫\t{}\t-", "ba".repeat(bytes.len()));
        for attempts in [1, 0] {
            out.truncate("prefix".len());
            CustomReply::new(7, &mut out).send_fields(&td_alloc::Alloc::new(attempts), fields())?;
            assert_eq!(out, expected);
        }
        Ok(())
    }

    #[test]
    fn outcome_storage_survives_the_allowance_and_appends_once() -> control::Result<()> {
        let mut out = String::from("猫");
        let none = td_alloc::Alloc::new(0);
        assert!(matches!(
            OutcomeReply::reserve(&none, &mut out, 7),
            Err(control::Error::Limit)
        ));
        assert_eq!(out, "猫");
        for outcome in [Outcome::Changed, Outcome::Ignored, Outcome::Quit] {
            out.truncate("猫".len());
            let reply = {
                let admission = td_alloc::Alloc::new(usize::from(outcome == Outcome::Changed));
                OutcomeReply::reserve(&admission, &mut out, u64::MAX)?
            };
            reply.send(outcome)?;
            assert_eq!(out, format!("猫1\t{}\tok\t{}", u64::MAX, outcome.word()));
        }
        Ok(())
    }

    #[test]
    fn payload_accepts_exactly_eight_empty_arguments_and_preserves_storage() {
        use control::Parse;
        let input = format!("1\t7\tcustom{}", "\t".repeat(ARGUMENTS));
        let bytes = input.clone().into_bytes();
        let ptr = bytes.as_ptr();
        let owned = Payload::parse_owned(bytes).ok();
        assert_eq!(owned.as_ref().map(|p| p.bytes().as_ptr()), Some(ptr));
        let excess = format!("{input}\t").into_bytes();
        let refusal = Payload::parse(&excess).err();
        assert_eq!(
            refusal,
            Some(control::Refusal {
                id: 7,
                error: control::Error::Protocol
            })
        );
        assert_eq!(Payload::parse_owned(excess).err(), refusal);
    }

    #[test]
    #[allow(clippy::panic)]
    fn readback_append_keeps_the_prefix_and_recovers_storage() -> control::Result<()> {
        let reply = Readback::Text {
            rows: 1,
            columns: 2,
        }
        .reply(77, 3)?;
        let none = td_alloc::Alloc::new(0);
        let mut out = String::from("é");
        assert_eq!(
            reply.append_text(&none, &mut out, "猫".chars()),
            Err(control::Error::Limit)
        );
        assert_eq!(out, "é");
        reply.append_text(&td_alloc::Alloc::new(1), &mut out, "猫".chars())?;
        assert_eq!(out, "é1\t77\tok\t1\t2\te78cab");
        out.truncate("é".len());
        let ptr = out.as_ptr();
        for bytes in [b"ab".as_slice(), b"abcd"] {
            assert_eq!(
                reply.append_bytes(&none, &mut out, bytes),
                Err(control::Error::Limit)
            );
            assert_eq!(out, "é");
        }
        #[cfg(panic = "unwind")]
        {
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let chars = "a"
                    .chars()
                    .chain(core::iter::once_with(|| panic!("iterator")));
                reply.append_text(&none, &mut out, chars)
            }));
            assert!(failed.is_err());
            assert_eq!(out, "é");
        }
        reply.append_bytes(&none, &mut out, b"abc")?;
        assert_eq!(out, "é1\t77\tok\t1\t2\t616263");
        assert_eq!(ptr, out.as_ptr());
        Ok(())
    }

    #[test]
    fn frame_requests_select_packed_bytes_and_validate_before_growth() -> control::Result<()> {
        use control::Error::{Limit, Protocol};
        let mut key = [0; KEY_BYTES];
        let frame = || RgbFrame {
            width: 2,
            height: 1,
            scale: 1,
            rgb: b"foobar",
        };
        let mut out = String::new();
        let once = td_alloc::Alloc::new(1);
        for (verb, fields, expected) in [
            ("frame-page", &["7", "1"][..], Err(Protocol)),
            ("frame", &[][..], Ok("1\t9\tok\t2\t1\t1\t85944171f73967e8")),
            ("frame-page", &["4", "3"][..], Ok("1\t9\tok\t2\t1\t4\t6172")),
            ("frame-page", &["6", "1"][..], Ok("1\t9\tok\t2\t1\t6\t-")),
        ] {
            let Request::Capture(Capture::Frame(request)) = parse(verb, fields, &mut key)? else {
                return Err(Protocol);
            };
            out.clear();
            let result = request.append_in(&once, &mut out, 9, frame());
            assert_eq!(result.map(|_| out.as_str()), expected);
        }
        let Request::Capture(Capture::Frame(request)) = parse("frame", &[], &mut key)? else {
            return Err(Protocol);
        };
        let mut prefix = String::from("keep");
        for (width, error) in [(1, Protocol), (usize::MAX, Limit)] {
            assert_eq!(
                request.append_in(
                    &td_alloc::Alloc::new(0),
                    &mut prefix,
                    9,
                    RgbFrame { width, ..frame() }
                ),
                Err(error)
            );
            assert_eq!(prefix, "keep");
        }
        Ok(())
    }
}
