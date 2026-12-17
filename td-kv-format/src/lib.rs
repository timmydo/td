//! TDKVLOG1 commit records. See td-kv/src/lib.rs for the disk format.
//! The caller supplies storage and applies the recovery decision.
#![no_std]
#![forbid(unsafe_code)]

use core::fmt;

pub const RECORD_MAGIC: [u8; 8] = *b"TDKVLOG1";
pub const HEADER_LEN: usize = 16;
const ENTRY_OVERHEAD: usize = 13;
pub const MAX_RECORD_LEN: u32 = 1 << 30;
const OP_INSERT: u8 = 0;
const OP_REMOVE: u8 = 1;

// CRC-32/ISO-HDLC.
const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut tail = table.as_mut_slice();
    let mut i = 0u32;
    while let Some((slot, rest)) = tail.split_first_mut() {
        let mut crc = i;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        *slot = crc;
        tail = rest;
        i += 1;
    }
    table
}
static CRC_TABLE: [u32; 256] = crc_table();

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in data {
        let index = usize::from((crc as u8) ^ *byte);
        crc = (crc >> 8) ^ CRC_TABLE.get(index).copied().unwrap_or(0);
    }
    crc ^ u32::MAX
}

fn as_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

pub fn entry_size(table: &str, key: &[u8], value: &[u8]) -> u64 {
    as_u64(ENTRY_OVERHEAD)
        .saturating_add(as_u64(table.len()))
        .saturating_add(as_u64(key.len()))
        .saturating_add(as_u64(value.len()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    Framing,
    Oversize,
}

fn write_at(buf: &mut [u8], at: usize, src: &[u8]) -> Result<(), EncodeError> {
    let end = at.checked_add(src.len()).ok_or(EncodeError::Framing)?;
    let slot = buf.get_mut(at..end).ok_or(EncodeError::Framing)?;
    slot.copy_from_slice(src);
    Ok(())
}

fn read_u32(buf: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    let bytes: [u8; 4] = buf.get(at..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Read a length-prefixed byte string, returning it and the next offset.
fn read_field(buf: &[u8], at: usize) -> Option<(&[u8], usize)> {
    let len = usize::try_from(read_u32(buf, at)?).ok()?;
    let start = at.checked_add(4)?;
    let end = start.checked_add(len)?;
    Some((buf.get(start..end)?, end))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry<'a> {
    pub table: &'a str,
    pub key: &'a [u8],
    /// None removes the key. An empty insertion is distinct.
    pub value: Option<&'a [u8]>,
}

impl Entry<'_> {
    /// Count only the value visible after applying this change. An empty
    /// value has a record overhead of its own, unlike a deletion.
    pub fn live_after(self, live: u64, previous: Option<&[u8]>) -> u64 {
        let size = |v: &[u8]| entry_size(self.table, self.key, v);
        live.saturating_sub(previous.map_or(0, size))
            .saturating_add(self.value.map_or(0, size))
    }
    /// Check the cumulative payload size before the caller grows its buffer.
    pub fn append_len(&self, body_len: usize) -> Result<usize, EncodeError> {
        let size = entry_size(self.table, self.key, self.value.unwrap_or_default());
        if as_u64(body_len).saturating_add(size) > u64::from(MAX_RECORD_LEN) {
            return Err(EncodeError::Oversize);
        }
        usize::try_from(size).map_err(|_| EncodeError::Oversize)
    }

    pub fn encode(&self, out: &mut [u8]) -> Result<(), EncodeError> {
        if self.append_len(0)? != out.len() {
            return Err(EncodeError::Framing);
        }
        fn field(out: &mut [u8], at: usize, bytes: &[u8]) -> Result<usize, EncodeError> {
            let len = u32::try_from(bytes.len()).map_err(|_| EncodeError::Oversize)?;
            write_at(out, at, &len.to_le_bytes())?;
            write_at(out, at + 4, bytes)?;
            Ok(at + 4 + bytes.len())
        }
        let op = if self.value.is_some() {
            OP_INSERT
        } else {
            OP_REMOVE
        };
        let at = field(out, 0, self.table.as_bytes())?;
        write_at(out, at, &[op])?;
        let at = field(out, at + 1, self.key)?;
        field(out, at, self.value.unwrap_or_default())?;
        Ok(())
    }
}

pub const MIN_COMPACT_BYTES: u64 = 1 << 20;
const COMPACT_CHUNK: usize = 4 << 20;

pub fn should_compact(end: u64, live: u64) -> bool {
    end >= MIN_COMPACT_BYTES && end > live.saturating_mul(2)
}

/// A commit starts with space for its header and entry count. A refused
/// growth leaves this state and the previous entries usable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordPlan {
    count: u32,
    bytes: usize,
}

impl Default for RecordPlan {
    fn default() -> Self {
        Self {
            count: 0,
            bytes: HEADER_LEN + 4,
        }
    }
}
impl RecordPlan {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn chunk_full(&self) -> bool {
        self.bytes - HEADER_LEN >= COMPACT_CHUNK
    }
    pub fn next_len(&self, entry: Entry<'_>) -> Result<usize, EncodeError> {
        let size = entry.append_len(self.bytes - HEADER_LEN)?;
        self.bytes.checked_add(size).ok_or(EncodeError::Oversize)
    }
    pub fn encode_next(&mut self, entry: Entry<'_>, buf: &mut [u8]) -> Result<(), EncodeError> {
        let next = self.next_len(entry)?;
        if next != buf.len() {
            return Err(EncodeError::Framing);
        }
        let count = self.count.checked_add(1).ok_or(EncodeError::Oversize)?;
        entry.encode(buf.get_mut(self.bytes..).ok_or(EncodeError::Framing)?)?;
        self.bytes = next;
        self.count = count;
        Ok(())
    }
    pub fn finish(self, buf: &mut [u8]) -> Result<(), EncodeError> {
        if self.bytes != buf.len() {
            return Err(EncodeError::Framing);
        }
        finish(buf, self.count)
    }
}

/// Frame live entries in iteration order. Resize must preserve the prefix
/// when growing. Discard the staged output on any failure, including an
/// error after earlier chunks were emitted. Return file and live byte counts.
pub fn snapshot<'a, B: AsMut<[u8]>, E: From<EncodeError>>(
    entries: impl IntoIterator<Item = (&'a str, &'a [u8], &'a [u8])>,
    storage: &mut B,
    mut resize: impl FnMut(&mut B, usize) -> Result<(), E>,
    mut emit: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(u64, u64), E> {
    let mut end = 0u64;
    let mut live = 0u64;
    let mut plan = RecordPlan::default();
    let mut flush = |plan: RecordPlan, buf: &mut [u8]| -> Result<(), E> {
        plan.finish(buf)?;
        emit(buf)?;
        end = end.saturating_add(as_u64(buf.len()));
        Ok(())
    };
    for (table, key, value) in entries {
        let entry = Entry {
            table,
            key,
            value: Some(value),
        };
        let next = plan.next_len(entry)?;
        resize(storage, next)?;
        plan.encode_next(entry, storage.as_mut())?;
        live = live.saturating_add(entry_size(table, key, value));
        if plan.chunk_full() {
            flush(core::mem::take(&mut plan), storage.as_mut())?;
        }
    }
    if !plan.is_empty() {
        flush(plan, storage.as_mut())?;
    }
    Ok((end, live))
}

/// Patch the reserved count and header once all entries are encoded.
pub fn finish(buf: &mut [u8], count: u32) -> Result<(), EncodeError> {
    write_at(buf, HEADER_LEN, &count.to_le_bytes())?;
    let body = buf.get(HEADER_LEN..).ok_or(EncodeError::Framing)?;
    let len = u32::try_from(body.len()).map_err(|_| EncodeError::Oversize)?;
    if len > MAX_RECORD_LEN {
        return Err(EncodeError::Oversize);
    }
    let crc = crc32(body);
    write_at(buf, 0, &RECORD_MAGIC)?;
    write_at(buf, 8, &len.to_le_bytes())?;
    write_at(buf, 12, &crc.to_le_bytes())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderError {
    Magic,
    Oversize(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub body_len: u32,
    pub crc: u32,
}

impl Header {
    pub fn parse(header: &[u8; HEADER_LEN]) -> Result<Self, HeaderError> {
        if header.get(..8) != Some(RECORD_MAGIC.as_slice()) {
            return Err(HeaderError::Magic);
        }
        let body_len = read_u32(header, 8).ok_or(HeaderError::Magic)?;
        if body_len > MAX_RECORD_LEN {
            return Err(HeaderError::Oversize(body_len));
        }
        Ok(Self {
            body_len,
            crc: read_u32(header, 12).ok_or(HeaderError::Magic)?,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum PayloadError {
    Short,
    Entry {
        index: u32,
        count: u32,
        field: &'static str,
    },
    Unknown {
        index: u32,
        count: u32,
        op: u8,
    },
    Trailing(usize),
}

impl fmt::Display for PayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Short => f.write_str("short payload"),
            Self::Entry {
                index,
                count,
                field,
            } => write!(f, "entry {index} of {count}: {field}"),
            Self::Unknown { index, count, op } => {
                write!(f, "entry {index} of {count}: unknown op {op}")
            }
            Self::Trailing(n) => write!(f, "{n} trailing payload bytes"),
        }
    }
}

/// Visit borrowed entries in log order. A later error invalidates the
/// whole replay, so the caller must discard all partial state on error.
pub fn visit<'a>(payload: &'a [u8], mut apply: impl FnMut(Entry<'a>)) -> Result<(), PayloadError> {
    let count = read_u32(payload, 0).ok_or(PayloadError::Short)?;
    let mut at = 4usize;
    for index in 0..count {
        let bad = |field| PayloadError::Entry {
            index,
            count,
            field,
        };
        let (table, next) = read_field(payload, at).ok_or_else(|| bad("table name"))?;
        let table = core::str::from_utf8(table).map_err(|_| bad("table name is not utf-8"))?;
        let op = *payload.get(next).ok_or_else(|| bad("op"))?;
        let after_op = next.checked_add(1).ok_or_else(|| bad("op"))?;
        let (key, next) = read_field(payload, after_op).ok_or_else(|| bad("key"))?;
        let (value, next) = read_field(payload, next).ok_or_else(|| bad("value"))?;

        let value = match op {
            OP_INSERT => Some(value),
            OP_REMOVE => None,
            _ => return Err(PayloadError::Unknown { index, count, op }),
        };
        apply(Entry { table, key, value });
        at = next;
    }
    if at != payload.len() {
        return Err(PayloadError::Trailing(payload.len() - at));
    }
    Ok(())
}

/// A complete header whose payload fits inside the observed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    header: Header,
    end: u64,
    last: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Checksum {
    Valid,
    RepairTail,
    Corrupt,
}

impl Frame {
    /// A short header or payload can only be a tail. Reject bad magic and
    /// impossible lengths before requesting any payload storage.
    pub fn plan(bytes: &[u8], pos: u64, file_len: u64) -> Result<Option<Self>, HeaderError> {
        let Some(raw) = bytes.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        let header = Header::parse(raw)?;
        let Some(end) = pos
            .checked_add(as_u64(HEADER_LEN))
            .and_then(|start| start.checked_add(u64::from(header.body_len)))
            .filter(|&end| end <= file_len)
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            header,
            end,
            last: end == file_len,
        }))
    }
    pub fn body_len(&self) -> u32 {
        self.header.body_len
    }
    pub fn end(&self) -> u64 {
        self.end
    }
    pub fn verify(&self, payload: &[u8]) -> Checksum {
        match as_u64(payload.len()).cmp(&u64::from(self.header.body_len)) {
            core::cmp::Ordering::Less => Checksum::RepairTail,
            core::cmp::Ordering::Greater => Checksum::Corrupt,
            core::cmp::Ordering::Equal if crc32(payload) == self.header.crc => Checksum::Valid,
            core::cmp::Ordering::Equal if self.last => Checksum::RepairTail,
            _ => Checksum::Corrupt,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ReplayError<E> {
    Source(E),
    Buffer,
    Header(u64, HeaderError),
    Checksum(u64),
    Payload(u64, PayloadError),
}

#[derive(Debug, Eq, PartialEq)]
pub struct Replay {
    pub end: u64,
    pub repaired: bool,
}

/// Read to the last good record. The reader fills each slice up to EOF.
/// Storage is requested only after checking the declared length against
/// the file. On any error discard all visited entries and leave the log
/// untouched.
pub fn replay<B: AsMut<[u8]>, E>(
    file_len: u64,
    mut read: impl FnMut(&mut [u8]) -> Result<usize, E>,
    mut storage: impl FnMut(u32) -> Result<B, E>,
    mut apply: impl FnMut(Entry<'_>),
) -> Result<Replay, ReplayError<E>> {
    use ReplayError::{Buffer, Header, Payload, Source};
    let mut end = 0;
    let mut header = [0; HEADER_LEN];
    let repaired = loop {
        let count = read(&mut header).map_err(Source)?;
        if count == 0 {
            break end != file_len;
        }
        let Some(frame) = Frame::plan(header.get(..count).ok_or(Buffer)?, end, file_len)
            .map_err(|e| Header(end, e))?
        else {
            break true;
        };
        let mut scratch = storage(frame.body_len()).map_err(Source)?;
        let len = usize::try_from(frame.body_len()).map_err(|_| Buffer)?;
        let body = scratch.as_mut().get_mut(..len).ok_or(Buffer)?;
        let count = read(body).map_err(Source)?;
        match frame.verify(body.get(..count).ok_or(Buffer)?) {
            Checksum::Valid => {}
            Checksum::RepairTail => break true,
            Checksum::Corrupt => return Err(ReplayError::Checksum(end)),
        }
        visit(body, &mut apply).map_err(|e| Payload(end, e))?;
        end = frame.end();
    };
    Ok(Replay { end, repaired })
}

/// Greatest key after overlaying a transaction on a snapshot. Both inputs
/// must be strictly descending. A false pending value is a deletion.
pub fn last_key<'a>(
    mut base: impl Iterator<Item = &'a [u8]>,
    pending: impl Iterator<Item = (&'a [u8], bool)>,
) -> Option<&'a [u8]> {
    let mut current = base.next();
    for (key, present) in pending {
        if current.is_some_and(|b| b > key) {
            return current;
        }
        if present {
            return Some(key);
        }
        if current == Some(key) {
            current = base.next();
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn live_bytes_replace_remove_and_distinguish_empty_values() {
        let mut e = Entry {
            table: "t",
            key: b"k",
            value: Some(b""),
        };
        let size = entry_size("t", b"k", b"");
        assert_eq!(e.live_after(0, None), size);
        assert_eq!(e.live_after(size + 2, Some(b"xx")), size);
        e.value = None;
        assert_eq!(e.live_after(size, Some(b"")), 0);
        assert_eq!(e.live_after(3, None), 3);
    }
    #[test]
    fn overlay_skips_absent_tombstones_and_masks_equal_keys() {
        let base = [b"d".as_slice(), b"b", b"a"];
        let pending = [
            (b"z".as_slice(), false),
            (b"d".as_slice(), false),
            (b"c".as_slice(), true),
        ];
        assert_eq!(
            last_key(base.into_iter(), pending.into_iter()),
            Some(b"c".as_slice())
        );
        assert_eq!(
            last_key(base.into_iter(), [(b"c".as_slice(), true)].into_iter()),
            Some(b"d".as_slice())
        );
        assert_eq!(
            last_key(base.into_iter(), base.into_iter().map(|key| (key, false))),
            None
        );
    }

    #[test]
    fn snapshot_never_emits_an_empty_or_short_frame() {
        let mut bytes = [0; 64];
        let mut dest = bytes.as_mut_slice();
        let empty = snapshot(
            [],
            &mut dest,
            |_, _| Err(EncodeError::Oversize),
            |_| panic!("empty frame"),
        );
        assert_eq!(empty, Ok((0, 0)));
        let entries = [("t", &b"k"[..], &b"v"[..])];
        let short = snapshot(
            entries,
            &mut dest,
            |_, _| Ok::<_, EncodeError>(()),
            |_| panic!("size mismatch"),
        );
        assert_eq!(short, Err(EncodeError::Framing));
        let result = snapshot(
            entries,
            &mut dest,
            |buf, n| {
                *buf = core::mem::take(buf)
                    .get_mut(..n)
                    .ok_or(EncodeError::Oversize)?;
                Ok::<_, EncodeError>(())
            },
            |record| {
                let header = Header::parse(record[..HEADER_LEN].try_into().unwrap()).unwrap();
                assert_eq!(header.crc, crc32(&record[HEADER_LEN..]));
                Err(EncodeError::Oversize)
            },
        );
        assert_eq!(result, Err(EncodeError::Oversize));
    }

    #[test]
    fn replay_repairs_only_the_final_record() {
        let mut bytes = [0; 2 * (HEADER_LEN + 4)];
        let width = bytes.len() / 2;
        for record in bytes.chunks_mut(width) {
            finish(record, 0).unwrap();
        }
        fn run<const N: usize>(mut src: &[u8]) -> Result<Replay, ReplayError<()>> {
            replay(
                src.len() as u64,
                |out| {
                    let len = src.len().min(out.len());
                    out[..len].copy_from_slice(&src[..len]);
                    src = &src[len..];
                    Ok::<_, ()>(len)
                },
                |_| Ok([0u8; N]),
                |_| {},
            )
        }
        for cut in 0..=bytes.len() {
            assert_eq!(
                run::<8>(&bytes[..cut]),
                Ok(Replay {
                    end: (cut / width * width) as u64,
                    repaired: cut % width != 0
                })
            );
        }
        assert_eq!(run::<3>(&bytes), Err(ReplayError::Buffer));
        bytes[width + HEADER_LEN] ^= 1;
        assert_eq!(
            run::<4>(&bytes),
            Ok(Replay {
                end: width as u64,
                repaired: true
            })
        );
        bytes[HEADER_LEN] ^= 1;
        assert_eq!(run::<4>(&bytes), Err(ReplayError::Checksum(0)));
    }

    #[test]
    fn snapshot_chunk_threshold_counts_payload_only() {
        let mut plan = RecordPlan {
            bytes: HEADER_LEN + COMPACT_CHUNK - 1,
            count: 1,
        };
        assert!(!plan.chunk_full());
        plan.bytes += 1;
        assert!(plan.chunk_full());
    }
    #[test]
    fn append_is_atomic_on_a_short_buffer() {
        let entry = Entry {
            table: "t",
            key: b"k",
            value: None,
        };
        let mut plan = RecordPlan::default();
        let mut buf = [0; 64];
        let end = plan.next_len(entry).unwrap();
        assert_eq!(
            plan.encode_next(entry, &mut buf[..end - 1]),
            Err(EncodeError::Framing)
        );
        assert_eq!(plan, RecordPlan::default());
        assert_eq!(buf, [0; 64]);
        plan.encode_next(entry, &mut buf[..end]).unwrap();
        plan.finish(&mut buf[..end]).unwrap();
        let mut n = 0;
        visit(&buf[HEADER_LEN..end], |e| {
            assert_eq!(e, entry);
            n += 1;
        })
        .unwrap();
        assert_eq!(n, 1);
        assert!(!should_compact(MIN_COMPACT_BYTES, MIN_COMPACT_BYTES / 2));
        assert!(should_compact(MIN_COMPACT_BYTES, MIN_COMPACT_BYTES / 2 - 1));
        assert!(!should_compact(u64::MAX, u64::MAX));
    }
    #[test]
    fn repairs_only_a_torn_tail() {
        let mut record = [0; HEADER_LEN + 4];
        finish(&mut record, 0).unwrap();
        let end = record.len() as u64;
        for cut in 0..record.len() {
            assert_eq!(Frame::plan(&record[..cut], 0, cut as u64), Ok(None));
        }
        let tail = Frame::plan(&record, 0, end).unwrap().unwrap();
        assert_eq!(tail.verify(&[0; 4]), Checksum::Valid);
        assert_eq!(tail.verify(&[0; 3]), Checksum::RepairTail);
        assert_eq!(tail.verify(&[1; 4]), Checksum::RepairTail);
        let inner = Frame::plan(&record, 0, end * 2).unwrap().unwrap();
        assert_eq!(inner.verify(&[1; 4]), Checksum::Corrupt);
        assert_eq!(Frame::plan(&record, u64::MAX - 1, u64::MAX), Ok(None));
    }
    #[test]
    fn exact_record_and_every_payload_cut() {
        let mut bytes = [0; 36];
        let entry = Entry {
            table: "t",
            key: b"k",
            value: Some(b"v"),
        };
        entry.encode(&mut bytes[20..]).unwrap();
        finish(&mut bytes, 1).unwrap();
        let (head, body) = bytes.split_first_chunk::<HEADER_LEN>().unwrap();
        let header = Header::parse(head).unwrap();
        assert_eq!(header.body_len, 20);
        assert_eq!(body, b"\x01\0\0\0\x01\0\0\0t\0\x01\0\0\0k\x01\0\0\0v");
        assert_eq!(header.crc, crc32(body));
        for n in 0..body.len() {
            assert!(visit(&body[..n], |_| panic!("incomplete entry")).is_err());
        }
        let mut result = None;
        visit(body, |item| result = Some(item)).unwrap();
        assert_eq!(result, Some(entry));
        assert_eq!(entry.append_len(MAX_RECORD_LEN as usize - 16), Ok(16));
        assert_eq!(
            entry.append_len(MAX_RECORD_LEN as usize - 15),
            Err(EncodeError::Oversize)
        );
    }

    #[test]
    fn malformed_fields_are_distinct_from_empty_values_and_removals() {
        let mut body = [0; 17];
        body[0] = 1;
        for value in [None, Some(b"".as_slice())] {
            let entry = Entry {
                table: "",
                key: b"",
                value,
            };
            entry.encode(&mut body[4..]).unwrap();
            visit(&body, |got| assert_eq!(got, entry)).unwrap();
        }
        body[8] = 2;
        assert!(matches!(
            visit(&body, |_| {}),
            Err(PayloadError::Unknown { op: 2, .. })
        ));
        body[0] = 0;
        assert_eq!(visit(&body, |_| {}), Err(PayloadError::Trailing(13)));
        body[0] = 1;
        body[4] = 1;
        body[8] = 0xff;
        assert!(matches!(
            visit(&body, |_| {}),
            Err(PayloadError::Entry {
                field: "table name is not utf-8",
                ..
            })
        ));
    }
}
