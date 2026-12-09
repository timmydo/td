//! The bodies of the admin requests this server answers (DESIGN.md
//! §16, "Admin requests"), which the wire frames opaquely: shared by
//! the server, its command line and tests.
//!
//! ```text
//! Stats       empty                      Stream* (text), Status
//! Checkpoint  [stop:u8]                  Status ok commit_seq:u64
//! Prepare     last:u8 source-bytes       Status ok received:u32, or,
//!                                        the last: ok begun:u8
//!                                        version:u64 changes:u32*16
//! Activate    op:u8 op_id[16]            Status ok commit_seq:u64
//!             0 activate, 1 begin,       version:u64
//!             2 cancel
//! Verify      empty                      Stream* (text), Status ok
//!                                        findings:u64 commit_seq:u64
//!                                        state[32] receipts[32]
//! Backup      empty                      Stream* (the backup), Status
//!                                        ok commit_seq:u64 frames:u64
//!                                        blocks:u64
//! SetBarrier  set:u8, 0 or 1             Status ok commit_seq:u64
//! Grow        to:u64, bytes              Status ok size:u64 target:u64
//!                                        max:u64 ended:u8
//! ```
//!
//! A `Status` body is `code:u8`: 0 ok and its fields, 1 refused and a
//! message (`len:u8` and UTF-8). `Follow` is answered `Denied`: section
//! 17's later step builds it. `Grow`'s target is 0 when it ended a
//! growth rather than set one.

use std::io::{Read, Write};
use td_db_client::schema::migrate::Changes;
use td_db_client::wire::{Admin, Answer, Head, Kind, Writer, BODY_MAX, HEAD};

/// What an admin request was answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// `Status`: its body's length, at the front of the buffer.
    Status(usize),
    /// Another answer: its kind, and a message's length at the front.
    Other(Kind, usize),
}

/// Why an admin call failed.
#[derive(Debug)]
pub enum CallError {
    Io(std::io::Error),
    /// A frame that does not encode or decode.
    Wire,
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Io(e) => write!(f, "{e}"),
            CallError::Wire => f.write_str("a malformed frame"),
        }
    }
}

/// The most of a `Prepare` source one frame carries.
pub const PREPARE_CHUNK: usize = BODY_MAX - 1;

/// Send admin request `admin` with `body` over `s` and read its answer
/// into `buf`, a frame's size: each `Stream` frame's body to
/// `stream`, then the `Status` body or another answer's message moved
/// to the front of `buf`. A connection the server refused carries one
/// `Busy` and is closed, so that sending to it can fail: its answer is
/// then the `Busy`, not the write's error.
pub fn call<S: Read + Write>(
    s: &mut S,
    admin: Admin,
    body: &[u8],
    buf: &mut [u8],
    stream: &mut dyn FnMut(&[u8]),
) -> Result<Reply, CallError> {
    call_parts(s, admin, &[body], buf, stream)
}

/// Concatenate the borrowed body parts directly in the outgoing frame.
pub fn call_parts<S: Read + Write>(
    s: &mut S,
    admin: Admin,
    parts: &[&[u8]],
    buf: &mut [u8],
    stream: &mut dyn FnMut(&[u8]),
) -> Result<Reply, CallError> {
    let mut frame = Writer::frame(buf, admin.kind(), 0).map_err(|_| CallError::Wire)?;
    for part in parts {
        frame.bytes(part).map_err(|_| CallError::Wire)?;
    }
    let n = frame.finish().map_err(|_| CallError::Wire)?;
    if let Err(e) = s.write_all(buf.get(..n).ok_or(CallError::Wire)?) {
        return match answer(s, buf, stream) {
            Ok(r @ Reply::Other(Kind::Busy, _)) => Ok(r),
            _ => Err(CallError::Io(e)),
        };
    }
    answer(s, buf, stream)
}

/// Read an admin request's answer into `buf`, as `call` says.
fn answer<S: Read>(
    s: &mut S,
    buf: &mut [u8],
    stream: &mut dyn FnMut(&[u8]),
) -> Result<Reply, CallError> {
    loop {
        s.read_exact(buf.get_mut(..HEAD).ok_or(CallError::Wire)?)
            .map_err(CallError::Io)?;
        let head =
            Head::parse(buf.get(..HEAD).ok_or(CallError::Wire)?).map_err(|_| CallError::Wire)?;
        let end = HEAD + head.body;
        s.read_exact(buf.get_mut(HEAD..end).ok_or(CallError::Wire)?)
            .map_err(CallError::Io)?;
        let body = buf.get(HEAD..end).ok_or(CallError::Wire)?;
        let (keep, reply) = match Answer::decode(head, body).map_err(|_| CallError::Wire)? {
            Answer::Stream(b) => {
                stream(b);
                continue;
            }
            Answer::Status(b) => (b.len(), Reply::Status(b.len())),
            // A message is `len:u8` and its bytes.
            Answer::Busy(m) | Answer::Denied(m) | Answer::Fatal(m) => {
                (m.len(), Reply::Other(head.kind, m.len()))
            }
            _ => return Ok(Reply::Other(head.kind, 0)),
        };
        let from = match reply {
            Reply::Status(_) => HEAD,
            Reply::Other(..) => HEAD + 1,
        };
        if buf.get(from..from + keep).is_none() {
            return Err(CallError::Wire);
        }
        buf.copy_within(from..from + keep, 0);
        return Ok(reply);
    }
}

pub const OK: u8 = 0;
pub const REFUSED: u8 = 1;

/// `Activate`'s operations.
pub const ACTIVATE: u8 = 0;
pub const BEGIN: u8 = 1;
pub const CANCEL: u8 = 2;

/// `Checkpoint`'s body asking the server to stop once it is durable.
pub const STOP: u8 = 1;

/// What each of [`changes_words`] counts, in its order.
pub const CHANGE_NAMES: &[&str] = &[
    "tables added",
    "columns added",
    "indexes of new tables",
    "indexes built",
    "indexes removed",
    "checks validated",
    "checks removed",
    "foreign keys validated",
    "foreign keys removed",
    "statements added",
    "statements removed",
    "roles added",
    "roles removed",
    "channels added",
    "channels removed",
    "migration commands",
];

/// The changes a prepared migration makes, in their declared order.
pub fn changes_words(c: &Changes) -> [u32; 16] {
    [
        c.tables_added,
        c.columns_added,
        c.indexes_added,
        c.indexes_built,
        c.indexes_removed,
        c.checks_validated,
        c.checks_removed,
        c.foreign_keys_validated,
        c.foreign_keys_removed,
        c.statements_added,
        c.statements_removed,
        c.roles_added,
        c.roles_removed,
        c.channels_added,
        c.channels_removed,
        c.program,
    ]
}

/// Write a refusal's body into `out`; its length.
pub fn refused(out: &mut [u8], message: &str) -> usize {
    let m = message.as_bytes();
    let n = m.len().min(255).min(out.len().saturating_sub(2));
    if let Some(b) = out.get_mut(0) {
        *b = REFUSED;
    }
    if let Some(b) = out.get_mut(1) {
        *b = n as u8;
    }
    if let (Some(d), Some(s)) = (out.get_mut(2..2 + n), m.get(..n)) {
        d.copy_from_slice(s);
    }
    2 + n
}

/// `args` formatted into `buf` as a refusal's message: cut at a
/// character boundary to the 255 bytes a message holds, and nothing
/// after the cut.
pub fn message<'b>(buf: &'b mut [u8], args: std::fmt::Arguments<'_>) -> &'b str {
    struct Cut<'b>(&'b mut [u8], usize, bool);
    impl std::fmt::Write for Cut<'_> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            if self.2 {
                return Ok(());
            }
            let room = self.0.len().min(255).saturating_sub(self.1);
            let mut n = s.len().min(room);
            while !s.is_char_boundary(n) {
                n -= 1;
            }
            self.2 = n < s.len();
            let end = self.1 + n;
            if let (Some(d), Some(b)) = (self.0.get_mut(self.1..end), s.as_bytes().get(..n)) {
                d.copy_from_slice(b);
                self.1 = end;
            }
            Ok(())
        }
    }
    let mut w = Cut(buf, 0, false);
    let _ = std::fmt::Write::write_fmt(&mut w, args);
    let n = w.1;
    std::str::from_utf8(buf.get(..n).unwrap_or_default()).unwrap_or_default()
}

/// A writer of an ok `Status` body.
pub struct Body<'b> {
    out: &'b mut [u8],
    at: usize,
}

impl<'b> Body<'b> {
    pub fn ok(out: &'b mut [u8]) -> Self {
        if let Some(b) = out.get_mut(0) {
            *b = OK;
        }
        Self { out, at: 1 }
    }

    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        let end = self.at.saturating_add(b.len());
        if let Some(d) = self.out.get_mut(self.at..end) {
            d.copy_from_slice(b);
            self.at = end;
        }
        self
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.bytes(&[v])
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    pub fn len(&self) -> usize {
        self.at
    }

    pub fn is_empty(&self) -> bool {
        self.at <= 1
    }
}

/// A `Status` body read: ok and its fields, or the refusal's message.
pub fn status(body: &[u8]) -> Result<&[u8], &str> {
    match body.split_first() {
        Some((&OK, rest)) => Ok(rest),
        Some((&REFUSED, rest)) => {
            let n = rest.first().map_or(0, |n| usize::from(*n));
            Err(rest
                .get(1..1 + n)
                .and_then(|m| std::str::from_utf8(m).ok())
                .unwrap_or("refused"))
        }
        _ => Err("a status of another shape"),
    }
}

/// The `u64` at `at` of a status's fields.
pub fn u64_at(fields: &[u8], at: usize) -> Option<u64> {
    let b = fields.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(<[u8; 8]>::try_from(b).ok()?))
}

/// The `u32` at `at` of a status's fields.
pub fn u32_at(fields: &[u8], at: usize) -> Option<u32> {
    let b = fields.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(<[u8; 4]>::try_from(b).ok()?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A stream the server closed: sends fail, reads yield what it wrote.
    struct Closed<'a>(&'a [u8]);

    impl Read for Closed<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for Closed<'_> {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_refused_connection_answers_busy_though_the_send_fails() {
        let mut frame = [0u8; 64];
        let n = crate::server::encode(&mut frame, &Answer::Busy("connections"));
        let mut buf = vec![0u8; td_db_client::wire::BUF];
        let r = call(
            &mut Closed(frame.get(..n).unwrap()),
            Admin::Stats,
            &[],
            &mut buf,
            &mut |_| {},
        );
        assert!(matches!(r, Ok(Reply::Other(Kind::Busy, 11))), "{r:?}");
        assert_eq!(buf.get(..11).unwrap(), b"connections");
        // Nothing written back: the send's error.
        let r = call(&mut Closed(&[]), Admin::Stats, &[], &mut buf, &mut |_| {});
        assert!(matches!(r, Err(CallError::Io(_))), "{r:?}");
    }

    #[test]
    fn a_message_cut_mid_character_takes_nothing_after_it() {
        let mut buf = [0u8; 512];
        let (e, y) = (std::hint::black_box("é"), std::hint::black_box("y"));
        let pad = "x".repeat(254);
        // "é" is two bytes at 254 and 255: past the 255 a message holds.
        let m = message(&mut buf, format_args!("{pad}{e}{y}"));
        assert_eq!(m, pad);
        let fits = "x".repeat(253);
        let m = message(&mut buf, format_args!("{fits}{e}{y}"));
        assert_eq!(m.len(), 255);
        assert!(m.ends_with('é'));
    }
}
