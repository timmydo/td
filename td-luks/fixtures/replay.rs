//! Bounded, test-only container for the cryptsetup reencryption write trace.
use std::io::Read;

pub const DATA_OFFSET: usize = 16 << 20;
pub const DATA_LEN: usize = 2 << 20;
pub const DISK_LEN: usize = DATA_OFFSET + DATA_LEN;
pub const PREFIX_LEN: usize = 548864;
const MAGIC: &[u8] = b"TDLUKSR1";
const MAX_TRACE: usize = 8 << 20;
const MAX_RECORDS: usize = 4096;

pub struct Write {
    pub offset: usize,
    pub data: Vec<u8>,
}

fn integer(bytes: &[u8], offset: usize) -> Result<u64, String> {
    let end = offset.checked_add(8).ok_or("integer offset overflow")?;
    let field = bytes.get(offset..end).ok_or("truncated integer")?;
    Ok(u64::from_le_bytes(
        field.try_into().map_err(|_| "short integer")?,
    ))
}

pub fn initial(base: &[u8]) -> Result<Vec<u8>, String> {
    if base.len() != PREFIX_LEN + DATA_LEN {
        return Err("wrong initial fixture length".into());
    }
    let mut image = vec![0; DISK_LEN];
    image
        .get_mut(..PREFIX_LEN)
        .ok_or("prefix bounds")?
        .copy_from_slice(base.get(..PREFIX_LEN).ok_or("short prefix")?);
    image
        .get_mut(DATA_OFFSET..)
        .ok_or("data bounds")?
        .copy_from_slice(base.get(PREFIX_LEN..).ok_or("short data")?);
    Ok(image)
}

pub fn decode(trace: &[u8]) -> Result<Vec<Write>, String> {
    if trace.len() > MAX_TRACE || trace.get(..8) != Some(MAGIC) {
        return Err("invalid reencryption trace".into());
    }
    let mut at = 8usize;
    let mut writes = Vec::new();
    while at < trace.len() {
        if writes.len() == MAX_RECORDS {
            return Err("too many writes".into());
        }
        let offset = usize::try_from(integer(trace, at)?).map_err(|_| "offset overflow")?;
        let len = usize::try_from(integer(trace, at + 8)?).map_err(|_| "length overflow")?;
        at += 16;
        let end = offset.checked_add(len).ok_or("write overflow")?;
        if end > DISK_LEN
            || offset % 512 != 0
            || len % 512 != 0
            || (len != 0 && offset < PREFIX_LEN && end > 32768)
        {
            return Err("write outside captured metadata/resilience/data ranges".into());
        }
        let next = at.checked_add(len).ok_or("trace overflow")?;
        let data = trace.get(at..next).ok_or("truncated write")?.to_vec();
        writes.push(Write { offset, data });
        at = next;
    }
    if writes.is_empty() {
        return Err("empty trace".into());
    }
    Ok(writes)
}

pub fn apply(image: &mut [u8], write: &Write) -> Result<(), String> {
    let end = write
        .offset
        .checked_add(write.data.len())
        .ok_or("write overflow")?;
    image
        .get_mut(write.offset..end)
        .ok_or("write bounds")?
        .copy_from_slice(&write.data);
    Ok(())
}

/// Retain complete requests before the first old-slot erasure. The host
/// calls this only after the logged guest completed successfully.
pub fn capture<R: Read>(log: &mut R) -> Result<Vec<u8>, String> {
    let read_error = |e: std::io::Error| e.to_string();
    let mut header = [0; 16];
    log.read_exact(&mut header).map_err(read_error)?;
    if header.get(..8) != Some(b"TDVMLOG1") || integer(&header, 8)? != DISK_LEN as u64 {
        return Err("unsupported monitor log or wrong disk size".into());
    }
    let mut trace = MAGIC.to_vec();
    for _ in 0..=MAX_RECORDS {
        log.read_exact(&mut header).map_err(read_error)?;
        let offset = integer(&header, 0)?;
        let len = integer(&header, 8)?;
        let end = offset.checked_add(len).ok_or("write overflow")?;
        if end > DISK_LEN as u64 || offset % 512 != 0 || len % 512 != 0 || (len == 0 && offset != 0)
        {
            return Err("invalid disk request in monitor log".into());
        }
        if len != 0 && offset < PREFIX_LEN as u64 && end > 32768 {
            if offset < 32768 || end > PREFIX_LEN as u64 {
                return Err("write crosses keyslot boundary".into());
            }
            if std::io::copy(&mut log.take(len), &mut std::io::sink()).map_err(read_error)? != len {
                return Err("truncated keyslot write".into());
            }
            decode(&trace)?;
            return Ok(trace);
        }
        let len = usize::try_from(len).map_err(|_| "write too large")?;
        if trace.len() + 16 + len > MAX_TRACE {
            return Err("trace too large".into());
        }
        trace.extend_from_slice(&header);
        let at = trace.len();
        trace.resize(at + len, 0);
        log.read_exact(trace.get_mut(at..).ok_or("trace bounds")?)
            .map_err(read_error)?;
    }
    Err("log did not reach old-keyslot erasure".into())
}
