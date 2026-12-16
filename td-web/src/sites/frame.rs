//! A complete message has exactly one writer. No control frame may
//! interrupt a body, even when either direction spans several polls.
use super::{BudgetVec, Instant, MAX_BODY};
use std::io::{ErrorKind, Read, Write};
use std::time::Duration;

const HEADER: usize = 32;
const SMALL: usize = 1024;
pub(super) const FRAME_TIME: Duration = Duration::from_secs(10);
pub(super) const POLL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub doc: u64,
    pub serial: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Call,
    Stop,
    Release,
    Answer(u32),
    Callback(u32),
    Done,
    Failed,
    Pulse,
    Released,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Header {
    pub key: Key,
    pub kind: Kind,
    pub len: usize,
}

impl Kind {
    fn words(self) -> (u32, u32) {
        match self {
            Self::Call => (1, 0),
            Self::Stop => (2, 0),
            Self::Release => (3, 0),
            Self::Answer(n) => (4, n),
            Self::Callback(n) => (5, n),
            Self::Done => (6, 0),
            Self::Failed => (7, 0),
            Self::Pulse => (8, 0),
            Self::Released => (9, 0),
        }
    }
}

impl Header {
    fn parse(bytes: &[u8; HEADER]) -> Option<Self> {
        let [magic, tag, a, b, c, d, callback, len] = bytes.as_chunks::<4>().0 else {
            return None;
        };
        let number = |lo: &[u8; 4], hi: &[u8; 4]| {
            u64::from(u32::from_le_bytes(*lo)) | (u64::from(u32::from_le_bytes(*hi)) << 32)
        };
        let doc = number(a, b);
        let serial = number(c, d);
        let len = u32::from_le_bytes(*len) as usize;
        if magic != b"TDS1" || doc == 0 || serial == 0 || len > MAX_BODY {
            return None;
        }
        let kind = match (u32::from_le_bytes(*tag), u32::from_le_bytes(*callback), len) {
            (1, 0, _) => Kind::Call,
            (2, 0, 0) => Kind::Stop,
            (3, 0, 0) => Kind::Release,
            (4, n, _) if n != 0 => Kind::Answer(n),
            (5, n, _) if n != 0 => Kind::Callback(n),
            (6, 0, _) => Kind::Done,
            (7, 0, 0) => Kind::Failed,
            (8, 0, 0) => Kind::Pulse,
            (9, 0, 0) => Kind::Released,
            _ => return None,
        };
        Some(Self {
            key: Key { doc, serial },
            kind,
            len,
        })
    }
}

pub(super) fn header<R: Read + ?Sized>(
    input: &mut R,
    poll: impl FnMut(&mut R) -> Option<()>,
) -> Option<Header> {
    let mut bytes = [0; HEADER];
    read(input, &mut bytes, poll)?;
    Header::parse(&bytes)
}

fn retry(e: ErrorKind) -> bool {
    matches!(
        e,
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

fn read<R: Read + ?Sized>(
    input: &mut R,
    mut out: &mut [u8],
    mut poll: impl FnMut(&mut R) -> Option<()>,
) -> Option<()> {
    while !out.is_empty() {
        poll(input)?;
        match input.read(out) {
            Ok(0) => return None,
            Ok(n) => out = out.get_mut(n..)?,
            Err(e) if retry(e.kind()) => {}
            Err(_) => return None,
        }
    }
    Some(())
}

pub(super) fn discard<R: Read + ?Sized>(
    input: &mut R,
    mut remaining: usize,
    mut poll: impl FnMut(&mut R) -> Option<()>,
) -> Option<()> {
    let mut scratch = [0; 8192];
    while remaining != 0 {
        let n = remaining.min(scratch.len());
        read(input, scratch.get_mut(..n)?, &mut poll)?;
        remaining -= n;
    }
    Some(())
}

pub(super) fn body<R: Read + ?Sized>(
    input: &mut R,
    len: usize,
    storage: &mut BudgetVec<u8>,
    poll: impl FnMut(&mut R) -> Option<()>,
) -> Option<()> {
    if len > MAX_BODY {
        return None;
    }
    if storage.capacity() < len {
        *storage = BudgetVec::new(storage.budget()).ok()?;
        *storage = BudgetVec::filled(storage.budget(), len, 0).ok()?;
    } else {
        storage.truncate(len);
        while storage.len() < len {
            let fill = (len - storage.len()).min(SMALL);
            storage
                .try_extend_from_slice([0; SMALL].get(..fill)?)
                .ok()?;
        }
    }
    read(input, storage, poll)
}

pub(super) fn send<W: Write + ?Sized>(
    writer: &mut W,
    key: Key,
    kind: Kind,
    body: &[u8],
    mut allowed: impl FnMut() -> bool,
) -> Option<()> {
    if body.len() > MAX_BODY {
        return None;
    }
    let (tag, callback) = kind.words();
    let mut first = [0u8; HEADER + SMALL];
    let mut cursor = first.as_mut_slice();
    for part in [
        b"TDS1".as_slice(),
        &tag.to_le_bytes(),
        &key.doc.to_le_bytes(),
        &key.serial.to_le_bytes(),
        &callback.to_le_bytes(),
        &(body.len() as u32).to_le_bytes(),
    ] {
        cursor.write_all(part).ok()?;
    }
    let n = if body.len() <= SMALL { body.len() } else { 0 };
    cursor.write_all(body.get(..n)?).ok()?;
    let until = Instant::now() + FRAME_TIME;
    for mut bytes in [first.get(..HEADER + n)?, body.get(n..)?] {
        while !bytes.is_empty() {
            if !allowed() || Instant::now() >= until {
                return None;
            }
            match writer.write(bytes) {
                Ok(0) => return None,
                Ok(n) => bytes = bytes.get(n..)?,
                Err(e) if retry(e.kind()) => {}
                Err(_) => return None,
            }
        }
    }
    Some(())
}
