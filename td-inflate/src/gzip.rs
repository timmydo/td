//! Bounded gzip, zlib and raw-DEFLATE reader shared by td's programs.
//!
//! Kept in-tree and dependency-free for the same reason as `tar.rs`: source
//! seed preparation should not require host unpackers or an external
//! dependency. It decodes bytes and opens no file. Its heap types come from
//! `td_std`, its reservations from `crate::allocation` (td-alloc) and its
//! checksums from `crate::crc32`, all of which a mounting crate supplies
//! (td-std/DESIGN.md).

use crate::allocation;
use crate::crc32::{crc32, Crc32};
use td_std::string::{String, ToString};
use td_std::vec::Vec;

/// Allocation-free errors from the hostile-input raw decoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RawError {
    Message(&'static str),
    Value(&'static str, usize),
    OutputLimit(usize),
    BlockLimit(usize),
    Allocation,
}
impl core::fmt::Display for RawError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::Value(message, value) => write!(f, "{message} {value}"),
            Self::OutputLimit(limit) => write!(f, "DEFLATE output exceeds {limit} byte limit"),
            Self::BlockLimit(limit) => write!(f, "DEFLATE block count exceeds {limit} block limit"),
            Self::Allocation => f.write_str("DEFLATE buffer allocation failed"),
        }
    }
}
impl core::error::Error for RawError {}
impl From<&'static str> for RawError {
    fn from(value: &'static str) -> Self {
        Self::Message(value)
    }
}
impl From<RawError> for String {
    fn from(value: RawError) -> Self {
        value.to_string()
    }
}

const MAX_BITS: usize = 15;
pub const MAX_GZIP_INPUT_BYTES: u64 = 257 * 1024 * 1024;
pub(crate) const MAX_GZIP_OUTPUT_BYTES: usize = 256 * 1024 * 1024;
// Normal source archives are one member; concatenation stays finite too.
const MAX_GZIP_MEMBERS: usize = 4_096;
// Leaves more than 9x headroom over 256 MiB of gzip --rsyncable output.
const MAX_DEFLATE_BLOCKS: usize = 1 << 20;

const LENGTH_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

pub fn decompress_bytes(
    admission: &impl allocation::Reservations,
    input: &[u8],
) -> Result<Vec<u8>, String> {
    decompress_bytes_with_limit(admission, input, MAX_GZIP_OUTPUT_BYTES)
}

pub fn decompress_bytes_with_limit(
    admission: &impl allocation::Reservations,
    input: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    decompress_gzip_checked(admission, input, max_output_bytes, &mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Bounded gzip decoding with allocation-free failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GzipError {
    Deflate(RawError),
    Message(&'static str),
    InputLimit(usize),
    MemberLimit,
    Flags(u8),
    HeaderCrc(u16, u16),
    Crc(u32, u32),
    Size(u32, u32),
    Unterminated(&'static str),
}

impl core::fmt::Display for GzipError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Deflate(error) => error.fmt(f),
            Self::Message(message) => f.write_str(message),
            Self::InputLimit(len) => InputLimit("gzip", *len).fmt(f),
            Self::MemberLimit => write!(
                f,
                "gzip member count exceeds {MAX_GZIP_MEMBERS} member limit"
            ),
            Self::Flags(flags) => write!(f, "gzip reserved flag bits set: 0x{flags:02x}"),
            Self::HeaderCrc(got, want) => write!(
                f,
                "gzip header CRC mismatch: got {got:04x}, want {want:04x}"
            ),
            Self::Crc(got, want) => write!(f, "gzip CRC mismatch: got {got:08x}, want {want:08x}"),
            Self::Size(got, want) => write!(f, "gzip size mismatch: got {got}, want {want}"),
            Self::Unterminated(what) => write!(f, "{what} is not nul-terminated"),
        }
    }
}

impl core::error::Error for GzipError {}

impl From<RawError> for GzipError {
    fn from(error: RawError) -> Self {
        Self::Deflate(error)
    }
}

impl From<&'static str> for GzipError {
    fn from(message: &'static str) -> Self {
        Self::Message(message)
    }
}

/// Append at most `max_output_bytes` and restore the original length on error.
/// Return allocation refusal as `GzipError::Deflate(RawError::Allocation)`.
pub fn decompress_gzip_checked(
    admission: &impl allocation::Reservations,
    input: &[u8],
    max_output_bytes: usize,
    out: &mut Vec<u8>,
) -> Result<(), GzipError> {
    let start = out.len();
    let result = append_gzip(admission, input, max_output_bytes, out);
    if result.is_err() {
        out.truncate(start);
    }
    result
}

fn append_gzip(
    admission: &impl allocation::Reservations,
    input: &[u8],
    mut remaining: usize,
    out: &mut Vec<u8>,
) -> Result<(), GzipError> {
    require_input_size(input.len()).map_err(GzipError::InputLimit)?;
    if input.is_empty() {
        return Err("empty gzip stream".into());
    }
    let mut pos = 0usize;
    let mut members = 0usize;
    let mut blocks = 0usize;
    while pos < input.len() {
        members = members.checked_add(1).ok_or("gzip member count overflow")?;
        if members > MAX_GZIP_MEMBERS {
            return Err(GzipError::MemberLimit);
        }
        let payload_start = parse_gzip_header(input, pos)?;
        let payload = range_from(input, payload_start)?;
        let remaining_blocks = MAX_DEFLATE_BLOCKS
            .checked_sub(blocks)
            .ok_or("DEFLATE block budget underflow")?;
        let (member, consumed, member_blocks) =
            decompress_raw_prefix_bounded(admission, payload, remaining, remaining_blocks)?;
        blocks = blocks
            .checked_add(member_blocks)
            .ok_or("DEFLATE block count overflow")?;
        let trailer_pos = payload_start
            .checked_add(consumed)
            .ok_or("gzip member offset overflow")?;
        let trailer = range(input, trailer_pos, 8)?;
        let want_crc = u32_le(trailer, 0)?;
        let want_size = u32_le(trailer, 4)?;
        let got_crc = crc32(&member);
        if got_crc != want_crc {
            return Err(GzipError::Crc(got_crc, want_crc));
        }
        let got_size =
            u32::try_from(member.len()).map_err(|_| "gzip member size did not fit u32")?;
        if got_size != want_size {
            return Err(GzipError::Size(got_size, want_size));
        }
        remaining = remaining
            .checked_sub(member.len())
            .ok_or("gzip output exceeded configured limit")?;
        allocation::extend_from_slice_in(admission, out, &member)
            .map_err(|_| RawError::Allocation)?;
        pos = trailer_pos
            .checked_add(8)
            .ok_or("gzip trailer offset overflow")?;
    }
    Ok(())
}

/// Decode the zlib framing used by HTTP's `deflate` content coding.
/// Preset dictionaries, corrupt checksums and trailing bytes are refused.
pub fn decompress_zlib_with_limit(
    admission: &impl allocation::Reservations,
    input: &[u8],
    limit: usize,
) -> Result<Vec<u8>, String> {
    require_input_size(input.len()).map_err(|n| InputLimit("zlib", n).to_string())?;
    zlib_header(byte(input, 0)?, byte(input, 1)?)?;
    let body = range_from(input, 2)?;
    let (out, consumed) = decompress_raw_prefix(admission, body, limit)?;
    let trailer = range_from(body, consumed)?;
    let bytes: [u8; 4] = trailer
        .try_into()
        .map_err(|_| "zlib requires exactly four trailer bytes".to_string())?;
    if u32::from_be_bytes(bytes) != crate::crc32::adler32(&out) {
        return Err("zlib Adler-32 mismatch".into());
    }
    Ok(out)
}

fn zlib_header(cmf: u8, flg: u8) -> Result<(), &'static str> {
    if cmf & 15 != 8 || cmf >> 4 > 7 || (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0 {
        return Err("invalid zlib header");
    }
    if flg & 32 != 0 {
        return Err("zlib preset dictionary is unsupported");
    }
    Ok(())
}

/// Inflate one raw DEFLATE stream at the beginning of `input`.
///
/// The returned byte count stops after the byte containing the final block,
/// allowing a framing format such as gzip to consume its own trailer.
pub fn decompress_raw_prefix(
    admission: &impl allocation::Reservations,
    input: &[u8],
    max_output_bytes: usize,
) -> Result<(Vec<u8>, usize), String> {
    decompress_raw_prefix_checked(admission, input, max_output_bytes).map_err(String::from)
}

/// Raw prefix decoding with allocation-free failures.
pub fn decompress_raw_prefix_checked(
    admission: &impl allocation::Reservations,
    input: &[u8],
    max_output_bytes: usize,
) -> Result<(Vec<u8>, usize), RawError> {
    let (output, consumed, _) =
        decompress_raw_prefix_bounded(admission, input, max_output_bytes, MAX_DEFLATE_BLOCKS)?;
    Ok((output, consumed))
}

/// Reserve once before inflation for a caller with a validated output bound.
/// Nonzero bounds up to 16 MiB round up to a power of two for buffer reuse;
/// larger bounds reserve exactly. Output still cannot exceed the given bound,
/// and inflation never needs an overlapping replacement output buffer.
pub fn decompress_raw_prefix_preallocated_checked(
    admission: &impl allocation::Reservations,
    input: &[u8],
    max_output_bytes: usize,
) -> Result<(Vec<u8>, usize), RawError> {
    let (output, consumed, _) = decompress_raw_prefix_storage(
        admission,
        input,
        max_output_bytes,
        MAX_DEFLATE_BLOCKS,
        true,
    )?;
    Ok((output, consumed))
}

/// Decode one raw prefix with a caller's remaining block allowance.
/// Return the bytes, input consumed and blocks used on success.
pub fn decompress_raw_prefix_bounded(
    admission: &impl allocation::Reservations,
    input: &[u8],
    max_output_bytes: usize,
    max_blocks: usize,
) -> Result<(Vec<u8>, usize, usize), RawError> {
    if max_blocks == 0 {
        return Err(RawError::BlockLimit(0));
    }
    decompress_raw_prefix_storage(
        admission,
        input,
        max_output_bytes,
        max_blocks.min(MAX_DEFLATE_BLOCKS),
        false,
    )
}

/// Decode a raw prefix from a positional reader. The reader can be asked
/// for bytes after the prefix. Resume at the returned consumed length,
/// which excludes both buffered bytes and whole bytes of bit lookahead.
pub fn decompress_raw_prefix_from(
    admission: &impl allocation::Reservations,
    mut read: impl FnMut(&mut [u8]) -> Result<usize, RawError>,
    buffer: &mut [u8],
    max_output_bytes: usize,
    max_blocks: usize,
) -> Result<(Vec<u8>, usize, usize), RawError> {
    if buffer.is_empty() {
        return Err(RawError::Message("DEFLATE input buffer is empty"));
    }
    let mut total = 0usize;
    let mut bits = BitReader::over(Fed {
        read: |buf: &mut [u8]| {
            let n = read(buf)?;
            total = total
                .checked_add(n)
                .ok_or(RawError::Message("DEFLATE input position overflow"))?;
            Ok(n)
        },
        buffer,
        pos: 0,
        end: 0,
    });
    let mut output = Vec::new();
    let blocks = inflate(
        admission,
        &mut bits,
        &mut output,
        max_output_bytes,
        max_blocks.min(MAX_DEFLATE_BLOCKS),
    )?;
    let ahead = bits.source.rest().len() + usize::from(bits.bit_count / 8);
    Ok((output, total - ahead, blocks))
}

fn decompress_raw_prefix_storage(
    admission: &impl allocation::Reservations,
    input: &[u8],
    max_output_bytes: usize,
    max_blocks: usize,
    preallocate: bool,
) -> Result<(Vec<u8>, usize, usize), RawError> {
    if input.len() as u128 > u128::from(MAX_GZIP_INPUT_BYTES) {
        return Err(RawError::Message("raw DEFLATE input exceeds its limit"));
    }
    if input.is_empty() {
        return Err(RawError::Message("empty raw DEFLATE stream"));
    }
    let mut bits = BitReader::new(input);
    let mut output = Vec::new();
    if preallocate {
        let capacity = max_output_bytes
            .checked_next_power_of_two()
            .filter(|&bytes| max_output_bytes != 0 && bytes <= 16 << 20)
            .unwrap_or(max_output_bytes);
        allocation::reserve_vec_exact(admission, &mut output, capacity)
            .map_err(|_| RawError::Allocation)?;
    }
    let blocks = inflate(
        admission,
        &mut bits,
        &mut output,
        max_output_bytes,
        max_blocks,
    )?;
    Ok((output, bits.byte_position(), blocks))
}

/// Inflate one raw DEFLATE stream of exactly `expected` bytes, which ends
/// where its input does. The input comes from `read` through `buffer` and
/// the output goes to `sink` in runs, as `decompress_gzip_streaming` has
/// them, so nothing of either is held: what the caller makes of the runs
/// counts only once this returns without an error.
pub fn decompress_raw_exact(
    admission: &impl allocation::Reservations,
    read: impl FnMut(&mut [u8]) -> Result<usize, RawError>,
    buffer: &mut [u8],
    window: &mut [u8],
    expected: usize,
    mut sink: impl FnMut(&[u8]) -> Result<(), RawError>,
) -> Result<(), RawError> {
    if buffer.is_empty() {
        return Err(RawError::Message("DEFLATE input buffer is empty"));
    }
    let ring = window
        .get_mut(..WINDOW_BYTES)
        .ok_or(RawError::Message("DEFLATE window too short"))?;
    let mut bits = BitReader::over(Fed {
        read,
        buffer,
        pos: 0,
        end: 0,
    });
    let mut out = Window {
        ring: &mut *ring,
        produced: 0,
        sink: |_, produced: usize, ring: &[u8]| {
            if !produced.is_multiple_of(WINDOW_BYTES) {
                return Ok(());
            }
            sink(ring)
        },
    };
    inflate(admission, &mut bits, &mut out, expected, usize::MAX)?;
    let made = out.produced;
    if made != expected {
        return Err(RawError::Value("raw DEFLATE output ends early, at", made));
    }
    let rest = ring.get(..made % WINDOW_BYTES).unwrap_or_default();
    if !rest.is_empty() {
        sink(rest)?;
    }
    bits.align_to_byte();
    if bits.next_aligned()?.is_some() {
        return Err(RawError::Message(
            "raw DEFLATE stream ends before its input",
        ));
    }
    Ok(())
}

struct InputLimit(&'static str, usize);
impl core::fmt::Display for InputLimit {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{} input is too large: {} bytes exceeds {MAX_GZIP_INPUT_BYTES} byte limit",
            self.0, self.1
        )
    }
}

fn require_input_size(len: usize) -> Result<(), usize> {
    if u64::try_from(len).map_or(true, |n| n > MAX_GZIP_INPUT_BYTES) {
        return Err(len);
    }
    Ok(())
}

fn parse_gzip_header(input: &[u8], start: usize) -> Result<usize, GzipError> {
    let mut pos = start;
    gzip_header(|| {
        let byte = input.get(pos).copied();
        pos += usize::from(byte.is_some());
        Ok(byte)
    })?;
    Ok(pos)
}

/// Read one member's header, byte by byte from `next`, none at the end.
fn gzip_header(mut next: impl FnMut() -> Result<Option<u8>, RawError>) -> Result<(), GzipError> {
    const EOF: GzipError = GzipError::Message("unexpected EOF");
    let mut crc = Crc32::new();
    let mut byte = || -> Result<Option<u8>, GzipError> {
        let byte = next()?;
        if let Some(byte) = byte {
            crc.update(&[byte]);
        }
        Ok(byte)
    };
    let mut fixed = [0u8; 10];
    for slot in &mut fixed {
        *slot = byte()?.ok_or(EOF)?;
    }
    let [magic, second, method, flags, ..] = fixed;
    if magic != 0x1f || second != 0x8b {
        return Err("bad gzip magic".into());
    }
    if method != 8 {
        return Err("gzip member is not DEFLATE-compressed".into());
    }
    if flags & 0xe0 != 0 {
        return Err(GzipError::Flags(flags));
    }
    if flags & 0x04 != 0 {
        let len = u16::from_le_bytes([byte()?.ok_or(EOF)?, byte()?.ok_or(EOF)?]);
        for _ in 0..len {
            byte()?.ok_or(EOF)?;
        }
    }
    for (flag, what) in [(0x08, "gzip original filename"), (0x10, "gzip comment")] {
        if flags & flag != 0 {
            while byte()?.ok_or(GzipError::Unterminated(what))? != 0 {}
        }
    }
    if flags & 0x02 != 0 {
        let want = crc.finalize() as u16;
        let mut byte = || next()?.ok_or(EOF);
        let got = u16::from_le_bytes([byte()?, byte()?]);
        if got != want {
            return Err(GzipError::HeaderCrc(got, want));
        }
    }
    Ok(())
}

/// Decode one HTTP deflate body, as `decompress_gzip_streaming` does
/// for gzip. Validate the zlib header, Adler-32 trailer and exact end.
/// Output is provisional until this succeeds.
pub fn decompress_zlib_streaming(
    admission: &impl allocation::Reservations,
    read: impl FnMut(&mut [u8]) -> Result<usize, RawError>,
    buffer: &mut [u8],
    window: &mut [u8],
    mut sink: impl FnMut(&[u8]) -> Result<(), RawError>,
) -> Result<(), RawError> {
    if buffer.is_empty() {
        return Err("zlib input buffer is empty".into());
    }
    let ring = window
        .get_mut(..WINDOW_BYTES)
        .ok_or("DEFLATE window too short")?;
    let mut bits = BitReader::over(Fed {
        read,
        buffer,
        pos: 0,
        end: 0,
    });
    let cmf = bits.next_aligned()?.ok_or("unexpected EOF")?;
    let flg = bits.next_aligned()?.ok_or("unexpected EOF")?;
    zlib_header(cmf, flg)?;
    let mut adler = 1;
    stream_blocks(admission, &mut bits, ring, |bytes| {
        adler = crate::crc32::adler32_update(adler, bytes);
        sink(bytes)
    })?;
    let mut trailer = [0; 4];
    for slot in &mut trailer {
        *slot = bits.next_aligned()?.ok_or("unexpected EOF")?;
    }
    if u32::from_be_bytes(trailer) != adler {
        return Err("zlib Adler-32 mismatch".into());
    }
    if bits.next_aligned()?.is_some() {
        return Err("trailing data after zlib stream".into());
    }
    Ok(())
}

fn stream_blocks(
    admission: &impl allocation::Reservations,
    bits: &mut BitReader<impl Source>,
    ring: &mut [u8],
    mut sink: impl FnMut(&[u8]) -> Result<(), RawError>,
) -> Result<usize, RawError> {
    let mut out = Window {
        ring: &mut *ring,
        produced: 0,
        sink: |_, produced: usize, ring: &[u8]| {
            if produced.is_multiple_of(WINDOW_BYTES) {
                sink(ring)?;
            }
            Ok(())
        },
    };
    inflate(admission, bits, &mut out, usize::MAX, usize::MAX)?;
    let made = out.produced;
    let rest = ring.get(..made % WINDOW_BYTES).unwrap_or_default();
    if !rest.is_empty() {
        sink(rest)?;
    }
    bits.align_to_byte();
    Ok(made)
}

/// Decode a gzip stream of any length, its members one after another. The
/// compressed bytes come from `read`, which fills the start of the buffer
/// it is given and answers how many, 0 at the end; `buffer` holds them.
/// The decoded bytes go to `sink` in runs of at most `WINDOW_BYTES`, which
/// `window` holds. Nothing here bounds the whole: the memory is the two
/// buffers, and the work follows the bytes read and made. A run reaches
/// `sink` before its member's checksum is known, so what the caller makes
/// of them counts only once this returns without an error. An empty `buffer`
/// is refused: it could not be told from the end of the stream.
pub fn decompress_gzip_streaming(
    admission: &impl allocation::Reservations,
    read: impl FnMut(&mut [u8]) -> Result<usize, RawError>,
    buffer: &mut [u8],
    window: &mut [u8],
    mut sink: impl FnMut(&[u8]) -> Result<(), RawError>,
) -> Result<(), GzipError> {
    if buffer.is_empty() {
        return Err("gzip input buffer is empty".into());
    }
    let ring = window
        .get_mut(..WINDOW_BYTES)
        .ok_or("DEFLATE window too short")?;
    let mut bits = BitReader::over(Fed {
        read,
        buffer,
        pos: 0,
        end: 0,
    });
    let mut first = bits.next_aligned()?;
    if first.is_none() {
        return Err("empty gzip stream".into());
    }
    while first.is_some() {
        gzip_header(|| match first.take() {
            None => bits.next_aligned(),
            byte => Ok(byte),
        })?;
        let mut crc = Crc32::new();
        let made = stream_blocks(admission, &mut bits, ring, |bytes| {
            crc.update(bytes);
            sink(bytes)
        })?;
        let mut trailer = [0u8; 8];
        for slot in &mut trailer {
            *slot = bits.next_aligned()?.ok_or("unexpected EOF")?;
        }
        let [a, b, c, d, size @ ..] = trailer;
        let (want_crc, want_size) = (u32::from_le_bytes([a, b, c, d]), u32::from_le_bytes(size));
        let got_crc = crc.finalize();
        if got_crc != want_crc {
            return Err(GzipError::Crc(got_crc, want_crc));
        }
        // The size is kept modulo 2 to the 32 (RFC 1952 §2.3.1).
        if made as u32 != want_size {
            return Err(GzipError::Size(made as u32, want_size));
        }
        first = bits.next_aligned()?;
    }
    Ok(())
}

fn inflate(
    admission: &impl allocation::Reservations,
    bits: &mut BitReader<impl Source>,
    out: &mut impl Output,
    max_output_bytes: usize,
    max_blocks: usize,
) -> Result<usize, RawError> {
    let mut blocks = 0usize;
    loop {
        blocks = blocks
            .checked_add(1)
            .ok_or(RawError::Message("DEFLATE block count overflow"))?;
        if blocks > max_blocks {
            return Err(RawError::BlockLimit(max_blocks));
        }
        let final_block = bits.read_bits(1)? != 0;
        match bits.read_bits(2)? {
            0 => inflate_stored(admission, bits, out, max_output_bytes)?,
            1 => {
                inflate_huffman(
                    admission,
                    bits,
                    out,
                    &FIXED_LIT,
                    &FIXED_DIST,
                    max_output_bytes,
                )?;
            }
            2 => {
                let (lit, dist) = dynamic_trees(admission, bits)?;
                inflate_huffman(admission, bits, out, &lit, &dist, max_output_bytes)?;
            }
            _ => return Err(RawError::Message("reserved DEFLATE block type")),
        }
        if final_block {
            break;
        }
    }
    Ok(blocks)
}

fn inflate_stored(
    admission: &impl allocation::Reservations,
    bits: &mut BitReader<impl Source>,
    out: &mut impl Output,
    max_output_bytes: usize,
) -> Result<(), RawError> {
    bits.align_to_byte();
    let len = bits.read_aligned_u16()?;
    let nlen = bits.read_aligned_u16()?;
    if len != !nlen {
        return Err(RawError::Message(
            "stored DEFLATE block length check failed",
        ));
    }
    for _ in 0..usize::from(len) {
        let b = bits.read_aligned_u8()?;
        push_output(admission, out, b, max_output_bytes)?;
    }
    Ok(())
}

fn inflate_huffman(
    admission: &impl allocation::Reservations,
    bits: &mut BitReader<impl Source>,
    out: &mut impl Output,
    lit: &Huffman,
    dist: &Huffman,
    max_output_bytes: usize,
) -> Result<(), RawError> {
    loop {
        let sym = lit.decode(bits)?;
        match sym {
            0..=255 => {
                let byte =
                    u8::try_from(sym).map_err(|_| RawError::Message("literal did not fit u8"))?;
                push_output(admission, out, byte, max_output_bytes)?;
            }
            256 => break,
            257..=285 => {
                let len = decode_length(sym, bits)?;
                let dist_sym = dist.decode(bits)?;
                let distance = decode_distance(dist_sym, bits)?;
                copy_match(admission, out, distance, len, max_output_bytes)?;
            }
            _ => {
                return Err(RawError::Value(
                    "invalid DEFLATE literal/length symbol",
                    sym as usize,
                ))
            }
        }
    }
    Ok(())
}

static FIXED_LIT: Huffman = fixed_codes(true);
static FIXED_DIST: Huffman = fixed_codes(false);
const _: () = assert!(SHORT_BITS == 9);

// RFC 1951 §3.2.6 in canonical order, with shorter codes extended to
// nine bits. Both alphabets completely cover the prefix table.
const fn fixed_codes(literal: bool) -> Huffman {
    let mut short = [0; SHORT_CODES];
    let mut rest = short.as_mut_slice();
    let mut prefix = 0u16;
    while let Some((slot, tail)) = rest.split_first_mut() {
        let code = prefix.reverse_bits() >> 7;
        let (symbol, len) = if literal {
            match code {
                0..=95 => (256 + (code >> 2), 7),
                96..=383 => ((code >> 1) - 48, 8),
                384..=399 => (280 + (code >> 1) - 192, 8),
                _ => (144 + code - 400, 9),
            }
        } else {
            (code >> 4, 5)
        };
        *slot = symbol << 4 | len;
        prefix += 1;
        rest = tail;
    }
    // Only truncated input can reach the fallback, with no complete code.
    Huffman {
        counts: [0; MAX_BITS + 1],
        symbols: Vec::new(),
        short,
    }
}

fn dynamic_trees(
    admission: &impl allocation::Reservations,
    bits: &mut BitReader<impl Source>,
) -> Result<(Huffman, Huffman), RawError> {
    let hlit = usize::from(bits.read_bits(5)?)
        .checked_add(257)
        .ok_or(RawError::Message("HLIT overflow"))?;
    if hlit > 286 {
        return Err(RawError::Value("reserved DEFLATE HLIT value", hlit));
    }
    let hdist = usize::from(bits.read_bits(5)?)
        .checked_add(1)
        .ok_or(RawError::Message("HDIST overflow"))?;
    if hdist > 30 {
        return Err(RawError::Value("reserved DEFLATE HDIST value", hdist));
    }
    let hclen = usize::from(bits.read_bits(4)?)
        .checked_add(4)
        .ok_or(RawError::Message("HCLEN overflow"))?;

    let mut code_lengths = [0u8; 19];
    for index in CODE_LENGTH_ORDER.iter().take(hclen) {
        let len = u8::try_from(bits.read_bits(3)?)
            .map_err(|_| RawError::Message("code-length length did not fit u8"))?;
        let slot = code_lengths
            .get_mut(*index)
            .ok_or(RawError::Message("code-length order index out of bounds"))?;
        *slot = len;
    }
    let code_tree = Huffman::from_lengths(admission, Alphabet::Lengths, &code_lengths)?;
    let total = hlit
        .checked_add(hdist)
        .ok_or(RawError::Message("dynamic Huffman length count overflow"))?;
    let mut lengths = Vec::new();
    allocation::reserve_vec_exact(admission, &mut lengths, total)
        .map_err(|_| RawError::Allocation)?;
    while lengths.len() < total {
        let sym = code_tree.decode(bits)?;
        match sym {
            0..=15 => {
                let len = u8::try_from(sym)
                    .map_err(|_| RawError::Message("decoded code length did not fit u8"))?;
                lengths.push(len);
            }
            16 => {
                let prev = *lengths.last().ok_or(RawError::Message(
                    "repeat code length without previous length",
                ))?;
                let count = usize::from(bits.read_bits(2)?)
                    .checked_add(3)
                    .ok_or(RawError::Message("repeat length overflow"))?;
                push_repeated(&mut lengths, prev, count, total)?;
            }
            17 => {
                let count = usize::from(bits.read_bits(3)?)
                    .checked_add(3)
                    .ok_or(RawError::Message("zero repeat length overflow"))?;
                push_repeated(&mut lengths, 0, count, total)?;
            }
            18 => {
                let count = usize::from(bits.read_bits(7)?)
                    .checked_add(11)
                    .ok_or(RawError::Message("long zero repeat length overflow"))?;
                push_repeated(&mut lengths, 0, count, total)?;
            }
            _ => return Err(RawError::Value("invalid code-length symbol", sym as usize)),
        }
    }
    let lit_lengths = lengths
        .get(..hlit)
        .ok_or(RawError::Message("literal length slice out of bounds"))?;
    if lit_lengths.get(256).copied().unwrap_or(0) == 0 {
        return Err(RawError::Message(
            "dynamic Huffman literal tree lacks end-of-block code",
        ));
    }
    let dist_lengths = lengths
        .get(hlit..)
        .ok_or(RawError::Message("distance length slice out of bounds"))?;
    Ok((
        Huffman::from_lengths(admission, Alphabet::Literals, lit_lengths)?,
        Huffman::from_lengths(admission, Alphabet::Distances, dist_lengths)?,
    ))
}

fn push_repeated(
    lengths: &mut Vec<u8>,
    value: u8,
    count: usize,
    total: usize,
) -> Result<(), RawError> {
    let new_len = lengths
        .len()
        .checked_add(count)
        .ok_or(RawError::Message("repeat count overflow"))?;
    if new_len > total {
        return Err(RawError::Message(
            "repeat code length overran dynamic Huffman table",
        ));
    }
    for _ in 0..count {
        lengths.push(value);
    }
    Ok(())
}

fn decode_length(sym: u16, bits: &mut BitReader<impl Source>) -> Result<usize, RawError> {
    let idx = usize::from(
        sym.checked_sub(257)
            .ok_or(RawError::Message("length symbol underflow"))?,
    );
    let base = *LENGTH_BASE
        .get(idx)
        .ok_or(RawError::Value("invalid length symbol", sym as usize))?;
    let extra = *LENGTH_EXTRA
        .get(idx)
        .ok_or(RawError::Value("invalid length symbol", sym as usize))?;
    Ok(base + usize::from(bits.read_bits(extra)?))
}

fn decode_distance(sym: u16, bits: &mut BitReader<impl Source>) -> Result<usize, RawError> {
    let idx = usize::from(sym);
    let base = *DIST_BASE
        .get(idx)
        .ok_or(RawError::Value("invalid distance symbol", sym as usize))?;
    let extra = *DIST_EXTRA
        .get(idx)
        .ok_or(RawError::Value("invalid distance symbol", sym as usize))?;
    Ok(base + usize::from(bits.read_bits(extra)?))
}

/// DEFLATE's history: no distance reaches further back.
pub const WINDOW_BYTES: usize = 32 * 1024;

/// Where inflation writes: a whole buffer, or a window that keeps only
/// DEFLATE's history and hands each byte on as it is made.
trait Output {
    /// The bytes made so far.
    fn produced(&self) -> usize;
    /// Room for `len` more, before they are put.
    fn make_room(
        &mut self,
        admission: &impl allocation::Reservations,
        len: usize,
    ) -> Result<(), RawError>;
    fn put(&mut self, byte: u8) -> Result<(), RawError>;
    /// Repeat from `distance` back after reserving the whole match.
    fn duplicate(
        &mut self,
        admission: &impl allocation::Reservations,
        distance: usize,
        len: usize,
    ) -> Result<(), RawError>;
}

impl Output for Vec<u8> {
    fn produced(&self) -> usize {
        self.len()
    }
    fn make_room(
        &mut self,
        admission: &impl allocation::Reservations,
        len: usize,
    ) -> Result<(), RawError> {
        allocation::reserve_vec(admission, self, len).map_err(|_| RawError::Allocation)
    }
    fn put(&mut self, byte: u8) -> Result<(), RawError> {
        self.push(byte);
        Ok(())
    }
    fn duplicate(
        &mut self,
        admission: &impl allocation::Reservations,
        distance: usize,
        len: usize,
    ) -> Result<(), RawError> {
        let start = self
            .len()
            .checked_sub(distance)
            .filter(|&at| at < self.len())
            .ok_or(RawError::Message("DEFLATE copy source out of bounds"))?;
        let end = self
            .len()
            .checked_add(len)
            .ok_or(RawError::Message("DEFLATE output length overflow"))?;
        allocation::resize_in(admission, self, end, 0).map_err(|_| RawError::Allocation)?;
        let pattern = self
            .get_mut(start..)
            .ok_or(RawError::Message("DEFLATE copy source out of bounds"))?;
        // Double the available pattern until the last partial copy.
        let mut available = distance;
        while available < pattern.len() {
            let count = available.min(pattern.len() - available);
            pattern.copy_within(..count, available);
            available += count;
        }
        Ok(())
    }
}

/// The caller's `ring`, `WINDOW_BYTES` of it, holding the history, and
/// `sink` taking each byte as it is made, with the count made so far and
/// the ring they stand in.
struct Window<'r, F> {
    ring: &'r mut [u8],
    produced: usize,
    sink: F,
}

impl<F: FnMut(u8, usize, &[u8]) -> Result<(), RawError>> Output for Window<'_, F> {
    fn produced(&self) -> usize {
        self.produced
    }
    fn make_room(&mut self, _: &impl allocation::Reservations, _: usize) -> Result<(), RawError> {
        Ok(())
    }
    fn put(&mut self, byte: u8) -> Result<(), RawError> {
        let slot = self
            .ring
            .get_mut(self.produced % WINDOW_BYTES)
            .ok_or(RawError::Message("DEFLATE window too short"))?;
        *slot = byte;
        self.produced = self
            .produced
            .checked_add(1)
            .ok_or(RawError::Message("DEFLATE output length overflow"))?;
        (self.sink)(byte, self.produced, self.ring)
    }
    fn duplicate(
        &mut self,
        _admission: &impl allocation::Reservations,
        distance: usize,
        len: usize,
    ) -> Result<(), RawError> {
        if distance == 0 || distance > WINDOW_BYTES {
            return Err(RawError::Message("DEFLATE copy source out of bounds"));
        }
        let mut at = self
            .produced
            .checked_sub(distance)
            .ok_or(RawError::Message("DEFLATE copy source out of bounds"))?;
        at %= WINDOW_BYTES;
        for _ in 0..len {
            let byte = *self
                .ring
                .get(at)
                .ok_or(RawError::Message("DEFLATE copy source out of bounds"))?;
            self.put(byte)?;
            at = (at + 1) % WINDOW_BYTES;
        }
        Ok(())
    }
}

/// Inflate one raw DEFLATE stream at the beginning of `input`, as
/// `decompress_raw_prefix_checked` does, holding no output: each byte is
/// handed to `sink` as it is made, and only DEFLATE's history is kept, in
/// the caller's `window` of at least `WINDOW_BYTES`. A `sink` refusal
/// stops the stream with it. Returns the input consumed and the bytes
/// made.
pub fn decompress_raw_prefix_streaming(
    admission: &impl allocation::Reservations,
    input: &[u8],
    max_output_bytes: usize,
    window: &mut [u8],
    mut sink: impl FnMut(u8) -> Result<(), RawError>,
) -> Result<(usize, usize), RawError> {
    let ring = window
        .get_mut(..WINDOW_BYTES)
        .ok_or(RawError::Message("DEFLATE window too short"))?;
    if input.len() as u128 > u128::from(MAX_GZIP_INPUT_BYTES) {
        return Err(RawError::Message("raw DEFLATE input exceeds its limit"));
    }
    if input.is_empty() {
        return Err(RawError::Message("empty raw DEFLATE stream"));
    }
    let mut out = Window {
        ring,
        produced: 0,
        sink: |byte, _, _: &[u8]| sink(byte),
    };
    let mut bits = BitReader::new(input);
    inflate(
        admission,
        &mut bits,
        &mut out,
        max_output_bytes,
        MAX_DEFLATE_BLOCKS,
    )?;
    Ok((bits.byte_position(), out.produced))
}

fn push_output(
    admission: &impl allocation::Reservations,
    out: &mut impl Output,
    byte: u8,
    max_output_bytes: usize,
) -> Result<(), RawError> {
    if out.produced() >= max_output_bytes {
        return Err(output_limit_error(max_output_bytes));
    }
    out.make_room(admission, 1)?;
    out.put(byte)
}

fn copy_match(
    admission: &impl allocation::Reservations,
    out: &mut impl Output,
    distance: usize,
    len: usize,
    max_output_bytes: usize,
) -> Result<(), RawError> {
    if distance == 0 || distance > out.produced() {
        return Err(RawError::Value("invalid DEFLATE distance", distance));
    }
    let new_len = out
        .produced()
        .checked_add(len)
        .ok_or(RawError::Message("DEFLATE output length overflow"))?;
    if new_len > max_output_bytes {
        return Err(output_limit_error(max_output_bytes));
    }
    out.make_room(admission, len)?;
    out.duplicate(admission, distance, len)
}

fn output_limit_error(max_output_bytes: usize) -> RawError {
    RawError::OutputLimit(max_output_bytes)
}

/// Where the compressed bytes come from.
trait Source {
    /// The bytes at hand, unread.
    fn rest(&self) -> &[u8];
    /// Pass `count` of them, no more than there are.
    fn pass(&mut self, count: usize);
    /// Called with none at hand: fetch more, or leave none at the end.
    fn fetch(&mut self) -> Result<(), RawError>;

    fn next(&mut self) -> Result<Option<u8>, RawError> {
        if self.rest().is_empty() {
            self.fetch()?;
        }
        let byte = self.rest().first().copied();
        if byte.is_some() {
            self.pass(1);
        }
        Ok(byte)
    }
}

/// The whole of the input, held by the caller.
struct Slice<'a> {
    input: &'a [u8],
    pos: usize,
}

impl Source for Slice<'_> {
    fn rest(&self) -> &[u8] {
        self.input.get(self.pos..).unwrap_or_default()
    }
    fn pass(&mut self, count: usize) {
        self.pos += count;
    }
    fn fetch(&mut self) -> Result<(), RawError> {
        Ok(())
    }
}

/// Input read through the caller's `buffer` a part at a time.
struct Fed<'b, R> {
    read: R,
    buffer: &'b mut [u8],
    pos: usize,
    end: usize,
}

impl<R: FnMut(&mut [u8]) -> Result<usize, RawError>> Source for Fed<'_, R> {
    fn rest(&self) -> &[u8] {
        self.buffer.get(self.pos..self.end).unwrap_or_default()
    }
    fn pass(&mut self, count: usize) {
        self.pos += count;
    }
    fn fetch(&mut self) -> Result<(), RawError> {
        self.pos = 0;
        self.end = 0;
        let end = (self.read)(self.buffer)?;
        if end > self.buffer.len() {
            return Err(RawError::Message("DEFLATE input read past its buffer"));
        }
        self.end = end;
        Ok(())
    }
}

struct BitReader<S> {
    source: S,
    bits: u64,
    bit_count: u8,
}

impl<'a> BitReader<Slice<'a>> {
    fn new(input: &'a [u8]) -> Self {
        BitReader::over(Slice { input, pos: 0 })
    }

    fn byte_position(&self) -> usize {
        // Unread whole bytes may belong to the next member or its envelope.
        self.source.pos - usize::from(self.bit_count / 8)
    }
}

impl<S: Source> BitReader<S> {
    fn over(source: S) -> Self {
        BitReader {
            source,
            bits: 0,
            bit_count: 0,
        }
    }

    // Called with fewer than 16 bits. Even a full refill leaves at
    // most 47 live bits, with the next field at the low end.
    fn refill(&mut self) -> Result<(), RawError> {
        if let Some(next) = self.source.rest().first_chunk::<4>() {
            self.bits |= u64::from(u32::from_le_bytes(*next)) << self.bit_count;
            self.bit_count += 32;
            self.source.pass(4);
            return Ok(());
        }
        for _ in 0..4 {
            let Some(byte) = self.source.next()? else {
                break;
            };
            self.bits |= u64::from(byte) << self.bit_count;
            self.bit_count += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u8) -> Result<u16, RawError> {
        if n > 16 {
            return Err(RawError::Value("cannot read", n as usize));
        }
        if self.bit_count < n {
            self.refill()?;
            if self.bit_count < n {
                return Err(RawError::Message("truncated DEFLATE stream"));
            }
        }
        let value = self.bits & ((1 << n) - 1);
        self.bits >>= n;
        self.bit_count -= n;
        Ok(value as u16)
    }

    fn align_to_byte(&mut self) {
        let part = self.bit_count % 8;
        self.bits >>= part;
        self.bit_count -= part;
    }

    /// The next byte, none at the input's end: first one a refill took
    /// past the last field.
    fn next_aligned(&mut self) -> Result<Option<u8>, RawError> {
        if !self.bit_count.is_multiple_of(8) {
            return Err(RawError::Message(
                "internal error: aligned read with pending bits",
            ));
        }
        if self.bit_count == 0 {
            return self.source.next();
        }
        let byte = self.bits as u8;
        self.bits >>= 8;
        self.bit_count -= 8;
        Ok(Some(byte))
    }

    fn read_aligned_u8(&mut self) -> Result<u8, RawError> {
        self.next_aligned()?
            .ok_or(RawError::Message("truncated DEFLATE stored block"))
    }

    fn read_aligned_u16(&mut self) -> Result<u16, RawError> {
        let lo = u16::from(self.read_aligned_u8()?);
        let hi = u16::from(self.read_aligned_u8()?);
        Ok(lo | (hi << 8))
    }
}

#[derive(Clone, Copy)]
enum Alphabet {
    Lengths,
    Literals,
    Distances,
}

const SHORT_BITS: u8 = 9;
const SHORT_CODES: usize = 1 << SHORT_BITS;

struct Huffman {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
    // Symbol above a four-bit length. Zero falls through to the bit reader.
    short: [u16; SHORT_CODES],
}

impl Huffman {
    fn from_lengths(
        admission: &impl allocation::Reservations,
        alphabet: Alphabet,
        lengths: &[u8],
    ) -> Result<Huffman, RawError> {
        if lengths.len() > 1 << 12 {
            return Err(RawError::Message("Huffman symbol exceeds twelve bits"));
        }
        let mut counts = [0u16; MAX_BITS + 1];
        for len in lengths {
            if usize::from(*len) > MAX_BITS {
                return Err(RawError::Value(
                    "Huffman code length exceeds 15:",
                    usize::from(*len),
                ));
            }
            if *len != 0 {
                let slot = counts
                    .get_mut(usize::from(*len))
                    .ok_or(RawError::Message("Huffman length count out of bounds"))?;
                *slot = slot
                    .checked_add(1)
                    .ok_or(RawError::Message("Huffman length count overflow"))?;
            }
        }

        let mut left = 1i32;
        for bits in 1..=MAX_BITS {
            left <<= 1;
            left -= i32::from(
                *counts
                    .get(bits)
                    .ok_or(RawError::Message("Huffman count index out of bounds"))?,
            );
            if left < 0 {
                return Err(RawError::Message("oversubscribed Huffman tree"));
            }
        }

        let symbol_count = counts.iter().try_fold(0usize, |total, count| {
            total
                .checked_add(usize::from(*count))
                .ok_or(RawError::Message("Huffman symbol count overflow"))
        })?;
        if left > 0 {
            let single = symbol_count == 1 && counts.get(1) == Some(&1);
            let valid = match alphabet {
                Alphabet::Lengths => false,
                Alphabet::Literals => single,
                Alphabet::Distances => single || symbol_count == 0,
            };
            if !valid {
                return Err(RawError::Message("incomplete Huffman tree"));
            }
        }
        let mut offsets = [0usize; MAX_BITS + 1];
        for len in 1..MAX_BITS {
            let previous = *offsets
                .get(len)
                .ok_or(RawError::Message("Huffman offset index out of bounds"))?;
            let count = usize::from(
                *counts
                    .get(len)
                    .ok_or(RawError::Message("Huffman count index out of bounds"))?,
            );
            let next = previous
                .checked_add(count)
                .ok_or(RawError::Message("Huffman symbol offset overflow"))?;
            let slot = offsets
                .get_mut(len + 1)
                .ok_or(RawError::Message("Huffman offset index out of bounds"))?;
            *slot = next;
        }

        let mut symbols = Vec::new();
        allocation::reserve_vec_exact(admission, &mut symbols, symbol_count)
            .map_err(|_| RawError::Allocation)?;
        symbols.resize(symbol_count, 0u16);
        for (symbol, len) in lengths.iter().enumerate() {
            if *len == 0 {
                continue;
            }
            let idx = usize::from(*len);
            let offset = offsets
                .get_mut(idx)
                .ok_or(RawError::Message("Huffman symbol offset out of bounds"))?;
            let at = *offset;
            *offset = offset
                .checked_add(1)
                .ok_or(RawError::Message("Huffman symbol offset overflow"))?;
            let symbol = u16::try_from(symbol)
                .map_err(|_| RawError::Message("Huffman symbol did not fit u16"))?;
            let slot = symbols
                .get_mut(at)
                .ok_or(RawError::Message("Huffman symbol table out of bounds"))?;
            *slot = symbol;
        }
        // Replicate short canonical codes across all unused high bits.
        // The first bit of each code is the low bit in the stream.
        let mut short = [0u16; SHORT_CODES];
        let mut codes = symbols.iter();
        let mut code = 0u16;
        for (len, &count) in counts
            .iter()
            .enumerate()
            .take(usize::from(SHORT_BITS) + 1)
            .skip(1)
        {
            code <<= 1;
            for _ in 0..count {
                let symbol = codes
                    .next()
                    .ok_or(RawError::Message("missing Huffman symbol"))?;
                let start = usize::from(code.reverse_bits() >> (16 - len));
                for slot in short.iter_mut().skip(start).step_by(1 << len) {
                    *slot = symbol << 4 | len as u16;
                }
                code += 1;
            }
        }
        Ok(Huffman {
            counts,
            symbols,
            short,
        })
    }

    fn decode(&self, bits: &mut BitReader<impl Source>) -> Result<u16, RawError> {
        if bits.bit_count < SHORT_BITS {
            bits.refill()?;
        }
        let prefix = bits.bits as usize & (SHORT_CODES - 1);
        let entry = *self
            .short
            .get(prefix)
            .ok_or(RawError::Message("invalid prefix"))?;
        let len = (entry & 15) as u8;
        // At EOF the unused high bits are zero. They cannot complete a code.
        if len != 0 && len <= bits.bit_count {
            bits.bits >>= len;
            bits.bit_count -= len;
            return Ok(entry >> 4);
        }
        self.decode_with_steps(bits).map(|(symbol, _)| symbol)
    }

    fn decode_with_steps(
        &self,
        bits: &mut BitReader<impl Source>,
    ) -> Result<(u16, usize), RawError> {
        let mut code = 0u32;
        let mut first = 0u32;
        let mut symbol_base = 0usize;
        for len in 1..=MAX_BITS {
            code |= u32::from(bits.read_bits(1)?);
            let count = u32::from(
                *self
                    .counts
                    .get(len)
                    .ok_or(RawError::Message("Huffman count index out of bounds"))?,
            );
            let end = first
                .checked_add(count)
                .ok_or(RawError::Message("Huffman decode range overflow"))?;
            if code < end {
                let within = usize::try_from(
                    code.checked_sub(first)
                        .ok_or(RawError::Message("Huffman decode index underflow"))?,
                )
                .map_err(|_| RawError::Message("Huffman decode index did not fit usize"))?;
                let at = symbol_base
                    .checked_add(within)
                    .ok_or(RawError::Message("Huffman symbol index overflow"))?;
                let symbol = *self
                    .symbols
                    .get(at)
                    .ok_or(RawError::Message("Huffman symbol index out of bounds"))?;
                return Ok((symbol, len));
            }
            symbol_base = symbol_base
                .checked_add(
                    usize::try_from(count)
                        .map_err(|_| RawError::Message("Huffman length count did not fit usize"))?,
                )
                .ok_or(RawError::Message("Huffman symbol base overflow"))?;
            first = end
                .checked_shl(1)
                .ok_or(RawError::Message("Huffman first-code shift overflow"))?;
            code = code
                .checked_shl(1)
                .ok_or(RawError::Message("Huffman decode shift overflow"))?;
        }
        Err(RawError::Message("invalid Huffman code"))
    }
}

fn byte(input: &[u8], pos: usize) -> Result<u8, &'static str> {
    input.get(pos).copied().ok_or("unexpected EOF")
}

fn range(input: &[u8], start: usize, len: usize) -> Result<&[u8], &'static str> {
    let end = start.checked_add(len).ok_or("range offset overflow")?;
    input.get(start..end).ok_or("unexpected EOF")
}

fn range_from(input: &[u8], start: usize) -> Result<&[u8], &'static str> {
    input.get(start..).ok_or("range start out of bounds")
}

fn u32_le(input: &[u8], pos: usize) -> Result<u32, &'static str> {
    let bytes = range(input, pos, 4)?;
    Ok(u32::from(byte(bytes, 0)?)
        | (u32::from(byte(bytes, 1)?) << 8)
        | (u32::from(byte(bytes, 2)?) << 16)
        | (u32::from(byte(bytes, 3)?) << 24))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::borrow_interior_mutable_const
    )]

    use super::*;

    fn fixed_trees(
        admission: &impl allocation::Reservations,
    ) -> Result<(Huffman, Huffman), RawError> {
        let mut lit_lengths = [0; 288];
        for (symbol, slot) in lit_lengths.iter_mut().enumerate() {
            let len = match symbol {
                0..=143 => 8,
                144..=255 => 9,
                256..=279 => 7,
                _ => 8,
            };
            *slot = len;
        }
        let dist_lengths = [5u8; 32];
        Ok((
            Huffman::from_lengths(admission, Alphabet::Literals, &lit_lengths)?,
            Huffman::from_lengths(admission, Alphabet::Distances, &dist_lengths)?,
        ))
    }

    #[test]
    fn preallocated_raw_output_has_bounded_capacity_and_fallible_admission() {
        let raw = [1, 3, 0, 252, 255, 1, 2, 3];
        assert_eq!(
            decompress_raw_prefix_preallocated_checked(&allocation::Alloc::new(0), &raw, 3),
            Err(RawError::Allocation)
        );
        let (out, consumed) =
            decompress_raw_prefix_preallocated_checked(&allocation::Alloc::new(1), &raw, 3)
                .unwrap();
        assert_eq!(out, [1, 2, 3]);
        assert_eq!(out.capacity(), 4);
        assert_eq!(consumed, raw.len());
        assert!(matches!(
            decompress_raw_prefix_preallocated_checked(&allocation::Alloc::UNLIMITED, &raw, 2),
            Err(RawError::OutputLimit(2))
        ));
        assert_eq!(
            decompress_raw_prefix_preallocated_checked(
                &allocation::Alloc::UNLIMITED,
                &raw,
                usize::MAX
            ),
            Err(RawError::Allocation)
        );
        for (bound, capacity) in [
            ((16 << 20) - 1, 16 << 20),
            (16 << 20, 16 << 20),
            ((16 << 20) + 1, (16 << 20) + 1),
        ] {
            let (out, consumed) = decompress_raw_prefix_preallocated_checked(
                &allocation::Alloc::UNLIMITED,
                &raw,
                bound,
            )
            .unwrap();
            assert_eq!(out, [1, 2, 3]);
            assert_eq!(out.capacity(), capacity);
            assert_eq!(consumed, raw.len());
        }
        let empty = [1, 0, 0, 255, 255];
        let (out, consumed) =
            decompress_raw_prefix_preallocated_checked(&allocation::Alloc::UNLIMITED, &empty, 0)
                .unwrap();
        assert_eq!(out.capacity(), 0);
        assert_eq!(consumed, empty.len());
    }

    #[test]
    fn zlib_checks_framing_checksum_limits_and_every_truncated_prefix() {
        let bytes = hex_bytes("789ccb48cdc9c957c84027b90070be08bb");
        assert_eq!(
            decompress_zlib_with_limit(&allocation::Alloc::UNLIMITED, &bytes, 24).unwrap(),
            b"hello hello hello hello\n"
        );
        assert!(decompress_zlib_with_limit(&allocation::Alloc::UNLIMITED, &bytes, 23).is_err());
        for end in 0..bytes.len() {
            assert!(
                decompress_zlib_with_limit(&allocation::Alloc::UNLIMITED, &bytes[..end], 24)
                    .is_err()
            );
        }
        for at in [0, 1, bytes.len() - 1] {
            let mut bad = bytes.clone();
            bad[at] ^= 1;
            assert!(decompress_zlib_with_limit(&allocation::Alloc::UNLIMITED, &bad, 24).is_err());
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decompress_zlib_with_limit(&allocation::Alloc::UNLIMITED, &trailing, 24).is_err());
        let mut dictionary = bytes;
        dictionary[1] = 0x20;
        assert!(
            decompress_zlib_with_limit(&allocation::Alloc::UNLIMITED, &dictionary, 24)
                .unwrap_err()
                .contains("dictionary")
        );
        assert!(decompress_zlib_with_limit(
            &allocation::Alloc::UNLIMITED,
            &hex_bytes("cb48cdc9c957c84027b900"),
            24
        )
        .is_err());
        assert_eq!(
            decompress_zlib_with_limit(
                &allocation::Alloc::UNLIMITED,
                &hex_bytes("789c030000000001"),
                0
            )
            .unwrap(),
            b""
        );
    }

    #[test]
    fn decompresses_stored_gzip_member() {
        let gz = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x01, 0x06, 0x00, 0xf9,
            0xff, b'h', b'e', b'l', b'l', b'o', b'\n', 0x20, 0x30, 0x3a, 0x36, 0x06, 0x00, 0x00,
            0x00,
        ];
        // Each stored member needs just its output allocation.
        // The six-byte first member grows the aggregate once; the next
        // six bytes need another grow on the pinned allocator.
        let two = gz.repeat(2);
        for (input, attempts) in [
            (&gz[..], 0),
            (&gz[..], 1),
            (&two[..], 0),
            (&two[..], 1),
            (&two[..], 2),
            (&two[..], 3),
        ] {
            assert_eq!(
                decompress_gzip_checked(
                    &allocation::Alloc::new(attempts),
                    input,
                    12,
                    &mut Vec::new()
                ),
                Err(GzipError::Deflate(RawError::Allocation))
            );
            assert_eq!(
                decompress_bytes(&allocation::Alloc::new(attempts), input).unwrap_err(),
                RawError::Allocation.to_string()
            );
        }
        let mut out = b"start".to_vec();
        assert_eq!(
            decompress_gzip_checked(&allocation::Alloc::UNLIMITED, &two, 11, &mut out),
            Err(GzipError::Deflate(RawError::OutputLimit(5)))
        );
        assert_eq!(out, b"start");
        let mut broken = two.clone();
        *broken.last_mut().unwrap() = 1;
        assert!(matches!(
            decompress_gzip_checked(&allocation::Alloc::UNLIMITED, &broken, 12, &mut out),
            Err(GzipError::Size(..))
        ));
        assert_eq!(out, b"start");
        decompress_gzip_checked(&allocation::Alloc::UNLIMITED, &two, 12, &mut out).unwrap();
        assert_eq!(out, b"starthello\nhello\n");
        assert_eq!(
            decompress_bytes(&allocation::Alloc::new(2), &gz).unwrap(),
            b"hello\n"
        );
        assert_eq!(
            decompress_bytes(&allocation::Alloc::new(4), &two).unwrap(),
            b"hello\nhello\n"
        );
    }

    #[test]
    fn decompresses_fixed_huffman_gzip_member() {
        let gz = hex_bytes("1f8b0800000000000203cb48cdc9c957c84027b9000088590b18000000");
        assert_eq!(
            decompress_bytes(&allocation::Alloc::UNLIMITED, &gz).unwrap(),
            b"hello hello hello hello\n"
        );
    }

    #[test]
    fn decompresses_dynamic_huffman_gzip_member() {
        let gz = hex_bytes(
            "1f8b0800000000000203edcac90182401000b0bf554c6b22878a32b0ec7a55af7d987752cf436ced729aa32bf95c62cc575cdb7ddd231f4389fae3dbf1f38e3ea743755dd7755dd7755dd7755dd7755dd7755dd7755dd7755dd775ffee7e01de757bf560220000",
        );
        let want = ("the quick brown fox jumps over the lazy dog\n").repeat(200);
        assert_eq!(
            decompress_bytes(&allocation::Alloc::UNLIMITED, &gz).unwrap(),
            want.as_bytes()
        );

        // The window is caller-owned. Only the code-length symbols,
        // lengths, literals and distances need storage.
        let raw = &gz[10..gz.len() - 8];
        let mut window = vec![0; WINDOW_BYTES];
        for attempts in 0..=4 {
            let mut made = Vec::new();
            let result = decompress_raw_prefix_streaming(
                &allocation::Alloc::new(attempts),
                raw,
                want.len(),
                &mut window,
                |b| {
                    made.push(b);
                    Ok(())
                },
            );
            if attempts < 4 {
                assert_eq!(result, Err(RawError::Allocation));
                assert!(made.is_empty());
            } else {
                assert_eq!(result, Ok((raw.len(), want.len())));
                assert_eq!(made, want.as_bytes());
            }
        }
    }

    #[test]
    fn raw_stream_reports_its_exact_boundary() {
        let raw = hex_bytes("cb48cdc9c957c84027b900");
        let mut framed = raw.clone();
        framed.extend_from_slice(b"trailer");

        let (decoded, consumed) =
            decompress_raw_prefix(&allocation::Alloc::UNLIMITED, &framed, 64).unwrap();

        assert_eq!(decoded, b"hello hello hello hello\n");
        assert_eq!(consumed, raw.len());
    }

    /// The exact stream's output, read `part` bytes at a time.
    fn exact(raw: &[u8], expected: usize, part: usize) -> Result<Vec<u8>, String> {
        let mut rest = raw;
        let mut made = Vec::new();
        decompress_raw_exact(
            &allocation::Alloc::UNLIMITED,
            |buffer| {
                let (now, later) = rest.split_at(rest.len().min(buffer.len()));
                buffer[..now.len()].copy_from_slice(now);
                rest = later;
                Ok(now.len())
            },
            &mut vec![0; part],
            &mut vec![0; WINDOW_BYTES],
            expected,
            |run| {
                assert!((1..=WINDOW_BYTES).contains(&run.len()));
                made.extend_from_slice(run);
                Ok(())
            },
        )?;
        Ok(made)
    }

    #[test]
    fn exact_raw_streams_are_given_in_runs_that_are_never_empty() {
        for len in [0, 1, WINDOW_BYTES, WINDOW_BYTES + 1] {
            // One stored block.
            let data = vec![7u8; len];
            let size = len as u16;
            let mut raw = vec![1];
            raw.extend(size.to_le_bytes());
            raw.extend((!size).to_le_bytes());
            raw.extend_from_slice(&data);
            assert_eq!(exact(&raw, len, 64).unwrap(), data, "{len}");
        }
        // No room to read into is not a stream that has ended.
        let why = exact(&[3, 0], 0, 0).unwrap_err();
        assert!(why.contains("input buffer is empty"), "{why}");
    }

    #[test]
    fn exact_raw_stream_refuses_wrong_sizes_and_trailing_bytes() {
        let raw = hex_bytes("cb48cdc9c957c84027b900");
        for part in [1, 3, 64] {
            assert_eq!(exact(&raw, 24, part).unwrap(), b"hello hello hello hello\n");
            for (raw, expected, why) in [
                (raw.clone(), 23, "output exceeds 23 byte"),
                (raw.clone(), 25, "output ends early, at 24"),
                ([&raw[..], &[0]].concat(), 24, "ends before its input"),
                (raw[..raw.len() - 1].to_vec(), 24, "truncated"),
                (Vec::new(), 0, "truncated"),
            ] {
                let error = exact(&raw, expected, part).unwrap_err();
                assert!(error.contains(why), "got: {error}");
            }
        }
    }

    #[test]
    fn raw_stream_refuses_reserved_hlit_before_building_trees() {
        let error = exact(&[0xf5], 0, 8).unwrap_err();

        assert!(error.contains("reserved DEFLATE HLIT value 287"));
    }

    #[test]
    fn raw_stream_refuses_reserved_hdist_before_building_trees() {
        let error = exact(&[0x05, 0x1e], 0, 8).unwrap_err();

        assert!(error.contains("reserved DEFLATE HDIST value 31"));
    }

    #[test]
    fn rejects_an_incomplete_code_length_tree_even_if_used_codes_decode() {
        // Only symbols 1 and 18, both two bits. They describe a lone
        // one-bit end-of-block code and one one-bit distance code.
        let raw = [5, 192, 1, 1, 0, 0, 0, 0, 32, 255, 174, 1];
        assert_eq!(
            decompress_raw_prefix_checked(&allocation::Alloc::UNLIMITED, &raw, 0),
            Err(RawError::Message("incomplete Huffman tree"))
        );
    }

    #[test]
    fn only_data_alphabets_admit_a_single_bit_and_only_distances_can_be_empty() {
        let admission = allocation::Alloc::UNLIMITED;
        let accepts =
            |alphabet, lengths: &[u8]| Huffman::from_lengths(&admission, alphabet, lengths).is_ok();
        for alphabet in [Alphabet::Lengths, Alphabet::Literals, Alphabet::Distances] {
            assert!(accepts(alphabet, &[1, 2, 2]));
            assert!(!accepts(alphabet, &[1, 2]));
            assert!(!accepts(alphabet, &[2]));
            assert!(!accepts(alphabet, &[1, 1, 1]));
        }
        assert!(!accepts(Alphabet::Lengths, &[1]));
        assert!(accepts(Alphabet::Literals, &[1]));
        assert!(accepts(Alphabet::Distances, &[1]));
        assert!(!accepts(Alphabet::Lengths, &[0]));
        assert!(!accepts(Alphabet::Literals, &[0]));
        assert!(accepts(Alphabet::Distances, &[0]));
        let mut oversized = vec![0; 4097];
        *oversized.last_mut().unwrap() = 1;
        assert!(!accepts(Alphabet::Literals, &oversized));
    }

    #[test]
    fn buffered_matches_repeat_the_original_pattern_without_growing() {
        let seed: Vec<u8> = (0..WINDOW_BYTES).map(|i| (i ^ (i >> 8)) as u8).collect();
        let mut out = Vec::with_capacity(seed.len() + 258);
        out.extend_from_slice(&seed);
        let capacity = out.capacity();
        // Cover every overlap, both sides of the split and the longest reach.
        for distance in (1..=259).chain([WINDOW_BYTES]) {
            let pattern = &seed[seed.len() - distance..];
            let expected: Vec<_> = pattern.iter().copied().cycle().take(258).collect();
            for len in 3..=258 {
                out.truncate(seed.len());
                copy_match(
                    &allocation::Alloc::new(0),
                    &mut out,
                    distance,
                    len,
                    seed.len() + len,
                )
                .unwrap();
                assert_eq!(&out[seed.len()..], &expected[..len]);
                assert_eq!(out.capacity(), capacity);
            }
        }
        assert_eq!(&out[..seed.len()], &seed);
    }

    #[test]
    fn match_grows_once_or_leaves_partial_spare_capacity_untouched() {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(b"abc");
        assert_eq!(
            copy_match(&allocation::Alloc::new(0), &mut out, 3, 258, 261),
            Err(RawError::Allocation)
        );
        assert_eq!(out, b"abc");
        copy_match(&allocation::Alloc::new(1), &mut out, 3, 258, 261).unwrap();
        assert_eq!(out, b"abc".repeat(87));
    }

    #[test]
    fn overlapping_match_wraps_both_ends_of_the_ring() {
        let mut ring = vec![0; WINDOW_BYTES];
        ring[WINDOW_BYTES - 3..WINDOW_BYTES - 1].copy_from_slice(b"ab");
        let mut output = Vec::new();
        let mut window = Window {
            ring: &mut ring,
            produced: WINDOW_BYTES - 1,
            sink: |byte, _: usize, _: &[u8]| {
                output.push(byte);
                Ok(())
            },
        };
        copy_match(
            &allocation::Alloc::new(0),
            &mut window,
            2,
            9,
            WINDOW_BYTES + 8,
        )
        .unwrap();
        assert_eq!(output, b"ababababa");
        assert_eq!(&ring[..8], b"babababa");
    }

    #[test]
    fn buffered_matches_fail_before_modifying_the_destination() {
        let mut out = vec![1, 2, 3];
        let none = allocation::Alloc::new(0);
        for distance in [0, 4] {
            assert_eq!(
                copy_match(&none, &mut out, distance, 258, 261),
                Err(RawError::Value("invalid DEFLATE distance", distance))
            );
        }
        assert_eq!(
            copy_match(&none, &mut out, 1, 258, 260),
            Err(RawError::OutputLimit(260))
        );
        assert_eq!(
            copy_match(&none, &mut out, 1, 258, 261),
            Err(RawError::Allocation)
        );
        assert_eq!(out, [1, 2, 3]);
    }

    #[test]
    fn buffered_fields_match_the_input_at_every_bit_offset() {
        let data = [
            0x58, 0xb6, 0x7e, 0x13, 0xe5, 0x73, 0xfe, 0x28, 0xc7, 0x8c, 0x24,
        ];
        for end in 0..=data.len() {
            let input = &data[..end];
            for offset in 0..=end * 8 {
                for n in 0..=16 {
                    let mut reader = BitReader::new(input);
                    for _ in 0..offset {
                        reader.read_bits(1).unwrap();
                    }
                    let field = reader.read_bits(n);
                    let next = offset + usize::from(n);
                    if next > end * 8 {
                        assert_eq!(field, Err(RawError::Message("truncated DEFLATE stream")));
                        continue;
                    }
                    let expected = (offset..next).fold(0u16, |value, i| {
                        value | (u16::from((data[i / 8] >> (i % 8)) & 1) << (i - offset))
                    });
                    assert_eq!(field, Ok(expected));
                    let aligned = next.div_ceil(8);
                    assert_eq!(reader.byte_position(), aligned);
                    reader.align_to_byte();
                    assert_eq!(reader.read_aligned_u8().ok(), input.get(aligned).copied());
                }
            }
        }
    }

    #[test]
    fn fixed_then_stored_keeps_payload_and_trailer_bytes() {
        let a = allocation::Alloc::UNLIMITED;
        for count in 1..=16 {
            let mut data = Vec::new();
            let mut at = 0;
            // A nine-bit literal in the second pass covers the even
            // alignments of the following stored block, including zero.
            let literal = count > 8;
            for block in 0..count {
                push_test_bits(&mut data, &mut at, 2, 3);
                if literal && block == 0 {
                    push_test_bits(&mut data, &mut at, 0b000_010_011, 9);
                }
                push_test_bits(&mut data, &mut at, 0, 7);
            }
            push_test_bits(&mut data, &mut at, 1, 3);
            data.extend([3, 0, 252, 255, b'a', b'b', b'c']);
            let consumed = data.len();
            data.extend([0x78, 1, 1, 0, 0, 255, 255]);
            let expected: &[u8] = if literal { b"\x90abc" } else { b"abc" };
            let (out, used, blocks) =
                decompress_raw_prefix_bounded(&a, &data, expected.len(), count + 1).unwrap();
            assert_eq!(out, expected);
            assert_eq!((used, blocks), (consumed, count + 1));
            for end in 0..consumed {
                assert!(decompress_raw_prefix_checked(&a, &data[..end], expected.len()).is_err());
            }
        }
    }

    #[test]
    fn short_lookup_matches_bit_reader_and_leaves_trailers_untouched() {
        let a = allocation::Alloc::UNLIMITED;
        let (lit, dist) = fixed_trees(&a).unwrap();
        assert_eq!(lit.short, FIXED_LIT.short);
        assert_eq!(dist.short, FIXED_DIST.short);
        let mixed = Huffman::from_lengths(
            &a,
            Alphabet::Literals,
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 15],
        )
        .unwrap();
        let single = Huffman::from_lengths(&a, Alphabet::Distances, &[1]).unwrap();
        let empty = Huffman::from_lengths(&a, Alphabet::Distances, &[0]).unwrap();
        for (tree, reference) in [
            (&FIXED_LIT, &lit),
            (&FIXED_DIST, &dist),
            (&mixed, &mixed),
            (&single, &single),
            (&empty, &empty),
        ] {
            for pending in (0..=10).chain([15, 31, 39]) {
                for prefix in 0..SHORT_CODES as u64 {
                    let value = prefix | 0x79bc_25e7_ff00_fa00;
                    let tail = (value >> (pending % 8)).to_le_bytes();
                    let pos = usize::from(pending / 8);
                    for n in pos..=tail.len() {
                        let reader = || BitReader {
                            source: Slice {
                                input: tail.get(..n).unwrap(),
                                pos,
                            },
                            bits: value & ((1 << pending) - 1),
                            bit_count: pending,
                        };
                        let mut fast = reader();
                        let mut slow = reader();
                        assert_eq!(
                            tree.decode(&mut fast),
                            reference.decode_with_steps(&mut slow).map(|p| p.0)
                        );
                        // Different refill points can buffer different amounts.
                        let state = |r: &BitReader<Slice<'_>>| {
                            let n = r.bit_count % 8;
                            let unread = &r.source.input[r.byte_position()..r.source.pos];
                            assert_eq!(unread, &(r.bits >> n).to_le_bytes()[..unread.len()]);
                            (r.byte_position(), r.bits & ((1 << n) - 1), n)
                        };
                        assert_eq!(state(&fast), state(&slow));
                    }
                }
            }
        }
    }

    #[test]
    fn wide_huffman_bucket_lookup_is_bounded_by_code_length() {
        let tree = Huffman::from_lengths(
            &allocation::Alloc::UNLIMITED,
            Alphabet::Literals,
            &vec![8; 256],
        )
        .unwrap();
        let mut bits = BitReader::new(&[0xff]);

        let (symbol, steps) = tree.decode_with_steps(&mut bits).unwrap();

        assert_eq!(symbol, 255);
        assert_eq!(steps, 8);
        assert!(steps <= MAX_BITS);
    }

    #[test]
    fn bounded_prefix_charges_blocks_before_allocating() {
        let stored = [1, 1, 0, 254, 255, 42];
        for (blocks, expected) in [(0, RawError::BlockLimit(0)), (1, RawError::Allocation)] {
            assert_eq!(
                decompress_raw_prefix_bounded(&allocation::Alloc::new(0), &stored, 1, blocks),
                Err(expected)
            );
        }
        let empty = empty_fixed_raw(2);
        assert_eq!(
            decompress_raw_prefix_bounded(&allocation::Alloc::new(0), &empty, 0, 0),
            Err(RawError::BlockLimit(0))
        );
        let admission = allocation::Alloc::UNLIMITED;
        assert_eq!(
            decompress_raw_prefix_bounded(&admission, &empty, 0, 2),
            Ok((Vec::new(), empty.len(), 2))
        );
        let excess = empty_fixed_raw(MAX_DEFLATE_BLOCKS + 1);
        assert_eq!(
            decompress_raw_prefix_bounded(&admission, &excess, 0, usize::MAX),
            Err(RawError::BlockLimit(MAX_DEFLATE_BLOCKS))
        );
    }

    #[test]
    fn raw_stream_has_one_global_block_work_budget() {
        let mut raw = Vec::new();
        let mut bit_len = 0usize;
        for _ in 0..=MAX_DEFLATE_BLOCKS {
            push_test_bits(&mut raw, &mut bit_len, 0, 1);
            push_test_bits(&mut raw, &mut bit_len, 1, 2);
            push_test_bits(&mut raw, &mut bit_len, 0, 7);
        }

        let error = decompress_raw_prefix(&allocation::Alloc::UNLIMITED, &raw, 0).unwrap_err();

        assert!(error.contains("exceeds 1048576 block limit"));
    }

    #[test]
    fn concatenated_gzip_member_count_is_bounded() {
        let empty = hex_bytes("1f8b080000000000000303000000000000000000");
        let mut gzip = Vec::new();
        for _ in 0..=MAX_GZIP_MEMBERS {
            gzip.extend_from_slice(&empty);
        }

        let error = decompress_bytes(&allocation::Alloc::UNLIMITED, &gzip).unwrap_err();

        assert!(error.contains("exceeds 4096 member limit"));
    }

    #[test]
    fn concatenated_gzip_members_share_one_block_budget() {
        const BLOCKS_PER_MEMBER: usize = 1_024;
        let raw = empty_fixed_raw(BLOCKS_PER_MEMBER);
        let mut member = hex_bytes("1f8b0800000000000003");
        member.extend_from_slice(&raw);
        member.extend_from_slice(&[0; 8]);
        let mut gzip = Vec::new();
        for _ in 0..=(MAX_DEFLATE_BLOCKS / BLOCKS_PER_MEMBER) {
            gzip.extend_from_slice(&member);
        }

        let error = decompress_bytes(&allocation::Alloc::UNLIMITED, &gzip).unwrap_err();

        assert!(error.contains("DEFLATE block count exceeds"));
    }

    #[test]
    fn in_memory_inputs_are_bounded_before_parsing() {
        let limit = usize::try_from(MAX_GZIP_INPUT_BYTES).unwrap();

        assert!(require_input_size(limit).is_ok());
        assert_eq!(
            require_input_size(limit + 1).map_err(GzipError::InputLimit),
            Err(GzipError::InputLimit(limit + 1))
        );
    }

    #[test]
    fn gzip_framing_errors_without_storage() {
        let gz = hex_bytes("1f8b08000000000000ff03000000000000000000");
        let check = |input: &[u8]| {
            let mut out = Vec::new();
            let err = decompress_gzip_checked(&allocation::Alloc::new(0), input, 0, &mut out)
                .unwrap_err();
            assert!(out.is_empty());
            assert!(!err.to_string().is_empty());
            err
        };
        assert_eq!(check(b""), GzipError::Message("empty gzip stream"));
        assert_eq!(check(&[0; 10]), GzipError::Message("bad gzip magic"));
        assert_eq!(
            check(&gz.repeat(MAX_GZIP_MEMBERS + 1)),
            GzipError::MemberLimit
        );
        let mut bad = gz.clone();
        bad[3] = 32;
        assert_eq!(check(&bad), GzipError::Flags(32));
        bad[3] = 2;
        assert!(matches!(check(&bad), GzipError::HeaderCrc(..)));
        for flags in [8, 16] {
            bad[3] = flags;
            assert!(matches!(check(&bad[..10]), GzipError::Unterminated(_)));
        }
        bad[3] = 0;
        bad[12] = 1;
        assert_eq!(check(&bad), GzipError::Crc(0, 1));
        bad[12] = 0;
        bad[16] = 1;
        assert_eq!(check(&bad), GzipError::Size(0, 1));
    }

    #[test]
    fn crc_mismatch_errors() {
        let mut gz = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x01, 0x06, 0x00, 0xf9,
            0xff, b'h', b'e', b'l', b'l', b'o', b'\n', 0x20, 0x30, 0x3a, 0x36, 0x06, 0x00, 0x00,
            0x00,
        ];
        gz[21] ^= 0xff;
        let err = decompress_bytes(&allocation::Alloc::UNLIMITED, &gz).unwrap_err();
        assert!(err.contains("CRC mismatch"), "got: {err}");
    }

    #[test]
    fn output_limit_errors_before_inflating_past_bound() {
        let gz = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x01, 0x06, 0x00, 0xf9,
            0xff, b'h', b'e', b'l', b'l', b'o', b'\n', 0x20, 0x30, 0x3a, 0x36, 0x06, 0x00, 0x00,
            0x00,
        ];

        let err = decompress_bytes_with_limit(&allocation::Alloc::UNLIMITED, &gz, 5).unwrap_err();

        assert!(
            err.contains("DEFLATE output exceeds 5 byte limit"),
            "got: {err}"
        );
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for pair in hex.as_bytes().chunks(2) {
            let s = std::str::from_utf8(pair).unwrap();
            out.push(u8::from_str_radix(s, 16).unwrap());
        }
        out
    }

    fn push_test_bits(output: &mut Vec<u8>, bit_len: &mut usize, value: u16, count: u8) {
        for shift in 0..count {
            if (*bit_len).is_multiple_of(8) {
                output.push(0);
            }
            if value & (1u16 << shift) != 0 {
                let byte = output.last_mut().unwrap();
                *byte |= 1u8 << (*bit_len % 8);
            }
            *bit_len += 1;
        }
    }

    fn empty_fixed_raw(blocks: usize) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut bit_len = 0usize;
        for index in 0..blocks {
            push_test_bits(&mut raw, &mut bit_len, u16::from(index + 1 == blocks), 1);
            push_test_bits(&mut raw, &mut bit_len, 1, 2);
            push_test_bits(&mut raw, &mut bit_len, 0, 7);
        }
        raw
    }
}
