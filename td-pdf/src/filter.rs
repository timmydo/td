//! Stream filters (DESIGN.md §5). Each decodes one stage of a chain
//! into storage charged to the caller's budget, held to the stream's
//! limit, its bytes charged as work.

use crate::{Effort, Error, FilterError};
use td_alloc::{Budget, BudgetVec, Charge};
use td_std::vec::Vec;

/// A filter that ends a chain undecoded: its bytes are an image's,
/// which only the image reader reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageFilter {
    Dct,
    Jpx,
    Ccitt,
    Jbig2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Filter {
    Flate,
    Lzw,
    Hex,
    Ascii85,
    RunLength,
    Image(ImageFilter),
    Crypt,
}

impl Filter {
    /// A filter by its name or, in inline images, its abbreviation.
    pub(crate) fn by_name(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"FlateDecode" | b"Fl" => Self::Flate,
            b"LZWDecode" | b"LZW" => Self::Lzw,
            b"ASCIIHexDecode" | b"AHx" => Self::Hex,
            b"ASCII85Decode" | b"A85" => Self::Ascii85,
            b"RunLengthDecode" | b"RL" => Self::RunLength,
            b"DCTDecode" | b"DCT" => Self::Image(ImageFilter::Dct),
            b"JPXDecode" => Self::Image(ImageFilter::Jpx),
            b"CCITTFaxDecode" | b"CCF" => Self::Image(ImageFilter::Ccitt),
            b"JBIG2Decode" => Self::Image(ImageFilter::Jbig2),
            b"Crypt" => Self::Crypt,
            _ => return None,
        })
    }
}

/// A stage's `/DecodeParms` this crate reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Params {
    pub(crate) predictor: i64,
    pub(crate) colors: i64,
    pub(crate) bits: i64,
    pub(crate) columns: i64,
    pub(crate) early_change: i64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            predictor: 1,
            colors: 1,
            bits: 8,
            columns: 1,
            early_change: 1,
        }
    }
}

/// Decoded bytes and what holds their charge.
pub(crate) enum Owned {
    Budgeted(BudgetVec<u8>),
    /// td-inflate's output, charged once it returns: until then it is
    /// held to the stream's limit and the work left.
    Charged {
        bytes: Vec<u8>,
        _charge: Charge,
    },
}

impl Owned {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Budgeted(bytes) => bytes,
            Self::Charged { bytes, .. } => bytes,
        }
    }
}

fn corrupt(what: &'static str) -> Error {
    Error::Filter(FilterError::Corrupt(what))
}

/// The most bytes a stage makes.
#[derive(Clone, Copy)]
pub(crate) struct Limit {
    pub(crate) most: usize,
    /// Whether that many are expected: a stage then takes their room once
    /// and does not grow, so its peak is its input and them.
    pub(crate) whole: bool,
}

impl Limit {
    pub(crate) fn at_most(most: usize) -> Self {
        Self { most, whole: false }
    }

    pub(crate) fn within(self, most: usize) -> Self {
        Self {
            most: self.most.min(most),
            ..self
        }
    }
}

/// Output held to a limit, its growth charged to the budget and its
/// bytes to the work allowance as they are written.
struct Out<'e, 'c> {
    bytes: BudgetVec<u8>,
    limit: usize,
    effort: &'e mut Effort<'c>,
    unpaid: usize,
}

/// Work is charged for output in chunks of this many bytes, so a filter
/// that expands is stopped at its cost without a charge per byte.
const WORK_CHUNK: usize = 1 << 16;

impl<'e, 'c> Out<'e, 'c> {
    fn new(budget: &Budget, limit: Limit, effort: &'e mut Effort<'c>) -> Result<Self, Error> {
        let bytes = if limit.whole {
            BudgetVec::with_capacity(budget, limit.most)?
        } else {
            BudgetVec::new(budget)?
        };
        Ok(Self {
            bytes,
            limit: limit.most,
            effort,
            unpaid: 0,
        })
    }

    fn put(&mut self, b: u8) -> Result<(), Error> {
        if self.bytes.len() >= self.limit {
            return Err(Error::Filter(FilterError::Limit));
        }
        self.bytes.try_push(b)?;
        self.unpaid += 1;
        if self.unpaid >= WORK_CHUNK {
            self.effort.charge_len(self.unpaid)?;
            self.unpaid = 0;
        }
        Ok(())
    }

    fn put_slice(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(Error::Filter(FilterError::Limit));
        }
        self.effort.charge_len(bytes.len())?;
        self.bytes.try_extend_from_slice(bytes)?;
        Ok(())
    }

    fn finish(self) -> Result<Owned, Error> {
        self.effort.charge_len(self.unpaid)?;
        Ok(Owned::Budgeted(self.bytes))
    }
}

/// Decode one stage. `Image` and `Crypt` are not stages; the caller
/// stops before them.
pub(crate) fn decode(
    filter: Filter,
    params: Params,
    input: &[u8],
    limit: Limit,
    budget: &Budget,
    effort: &mut Effort,
) -> Result<Owned, Error> {
    effort.charge_len(input.len())?;
    let decoded = match filter {
        Filter::Flate => flate(input, limit, budget, effort)?,
        Filter::Lzw => {
            let mut out = Out::new(budget, limit, effort)?;
            lzw(input, params.early_change != 0, &mut out)?;
            out.finish()?
        }
        Filter::Hex => {
            let mut out = Out::new(budget, limit, effort)?;
            hex(input, &mut out)?;
            out.finish()?
        }
        Filter::Ascii85 => {
            let mut out = Out::new(budget, limit, effort)?;
            ascii85(input, &mut out)?;
            out.finish()?
        }
        Filter::RunLength => {
            let mut out = Out::new(budget, limit, effort)?;
            run_length(input, &mut out)?;
            out.finish()?
        }
        Filter::Image(_) => return Err(Error::Filter(FilterError::Unknown)),
        Filter::Crypt => return Err(Error::Filter(FilterError::Crypt)),
    };
    if matches!(filter, Filter::Flate | Filter::Lzw) && matches!(params.predictor, 2 | 10..=15) {
        return predict(decoded.as_slice(), params, limit, budget, effort);
    }
    Ok(decoded)
}

/// FlateDecode: a zlib header is skipped if there is one, and the raw
/// stream after it read with no check of its Adler-32 or what trails it.
fn flate(input: &[u8], limit: Limit, budget: &Budget, effort: &mut Effort) -> Result<Owned, Error> {
    let body = match input {
        [cmf, flg, rest @ ..]
            if cmf & 0x0f == 8
                && cmf >> 4 <= 7
                && (u16::from(*cmf) << 8 | u16::from(*flg)) % 31 == 0 =>
        {
            if flg & 0x20 != 0 {
                return Err(corrupt("Flate"));
            }
            rest
        }
        _ => input,
    };
    // Inflate no further than the work left pays for, so a small stream
    // that expands is stopped before its bytes are made, not after.
    let left = usize::try_from(effort.left()).unwrap_or(usize::MAX);
    let cap = limit.most.min(left);
    let inflated = if limit.whole {
        td_inflate::decompress_raw_prefix_preallocated_checked(budget, body, cap)
    } else {
        td_inflate::decompress_raw_prefix_checked(budget, body, cap)
    };
    let (bytes, _) = inflated.map_err(|error| match error {
        td_inflate::RawError::Allocation => Error::Resources,
        td_inflate::RawError::OutputLimit(_) if cap < limit.most => Error::Work,
        td_inflate::RawError::OutputLimit(_) => Error::Filter(FilterError::Limit),
        _ => corrupt("Flate"),
    })?;
    effort.charge_len(bytes.len())?;
    let charge = budget.charge(bytes.capacity())?;
    Ok(Owned::Charged {
        bytes,
        _charge: charge,
    })
}

/// LZWDecode: 9- to 12-bit codes, most significant bit first; the code
/// width grows one code early unless `/EarlyChange` is 0.
fn lzw(input: &[u8], early: bool, out: &mut Out) -> Result<(), Error> {
    const CLEAR: u16 = 256;
    const END: u16 = 257;
    const TABLE: usize = 4096;
    let mut prefix = [0u16; TABLE];
    let mut suffix = [0u8; TABLE];
    let mut first = [0u8; TABLE];
    let mut length = [0u16; TABLE];
    for i in 0..256u16 {
        if let (Some(s), Some(f), Some(l)) = (
            suffix.get_mut(i as usize),
            first.get_mut(i as usize),
            length.get_mut(i as usize),
        ) {
            *s = i as u8;
            *f = i as u8;
            *l = 1;
        }
    }
    let mut string = [0u8; TABLE];
    let mut next: u16 = 258;
    let mut width: u32 = 9;
    let mut prev: Option<u16> = None;
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut bytes = input.iter();
    loop {
        while bits < width {
            let Some(&b) = bytes.next() else {
                return Ok(());
            };
            acc = acc << 8 | u32::from(b);
            bits += 8;
        }
        let code = ((acc >> (bits - width)) & ((1 << width) - 1)) as u16;
        bits -= width;
        if code == CLEAR {
            next = 258;
            width = 9;
            prev = None;
            continue;
        }
        if code == END {
            return Ok(());
        }
        let (emit, head) = if code < next && code != CLEAR && code != END {
            let f = first.get(code as usize).copied().ok_or(corrupt("LZW"))?;
            (code, f)
        } else if code == next {
            let p = prev.ok_or(corrupt("LZW"))?;
            let f = first.get(p as usize).copied().ok_or(corrupt("LZW"))?;
            (p, f)
        } else {
            return Err(corrupt("LZW"));
        };
        // Write `emit`'s string, and for the code not yet in the table
        // (`code == next`) its first byte after it.
        let len = length.get(emit as usize).copied().unwrap_or(0) as usize;
        let mut at = len;
        let mut walk = emit;
        while at > 0 {
            at -= 1;
            if let Some(slot) = string.get_mut(at) {
                *slot = suffix.get(walk as usize).copied().unwrap_or(0);
            }
            walk = prefix.get(walk as usize).copied().unwrap_or(0);
        }
        for &b in string.get(..len).unwrap_or(&[]) {
            out.put(b)?;
        }
        if code == next {
            out.put(head)?;
        }
        if let Some(p) = prev {
            if (next as usize) < TABLE {
                let n = next as usize;
                let plen = length.get(p as usize).copied().unwrap_or(0);
                let pfirst = first.get(p as usize).copied().unwrap_or(0);
                if let (Some(pre), Some(suf), Some(fst), Some(l)) = (
                    prefix.get_mut(n),
                    suffix.get_mut(n),
                    first.get_mut(n),
                    length.get_mut(n),
                ) {
                    *pre = p;
                    *suf = head;
                    *fst = pfirst;
                    *l = plen.saturating_add(1);
                }
                next += 1;
            }
        }
        prev = Some(code);
        if u32::from(next) + u32::from(early) >= 1 << width && width < 12 {
            width += 1;
        }
    }
}

/// ASCIIHexDecode: digits of either case, white space between them, up
/// to `>`; a final odd digit is followed by 0.
fn hex(input: &[u8], out: &mut Out) -> Result<(), Error> {
    let mut high: Option<u8> = None;
    for &b in input {
        if b == b'>' {
            break;
        }
        if crate::lex::is_white(b) {
            continue;
        }
        let d = crate::store::hex_digit(b).ok_or(corrupt("ASCIIHex"))?;
        match high.take() {
            Some(h) => out.put(h << 4 | d)?,
            None => high = Some(d),
        }
    }
    if let Some(h) = high {
        out.put(h << 4)?;
    }
    Ok(())
}

/// ASCII85Decode: groups of five, `z` for four zeros, up to `~>`; a
/// final group of two to four is padded with `u`.
fn ascii85(input: &[u8], out: &mut Out) -> Result<(), Error> {
    let input = input.strip_prefix(b"<~").unwrap_or(input);
    let mut acc: u64 = 0;
    let mut count = 0u32;
    for &b in input {
        match b {
            b'~' => break,
            b'z' if count == 0 => {
                for _ in 0..4 {
                    out.put(0)?;
                }
            }
            b'!'..=b'u' => {
                acc = acc * 85 + u64::from(b - b'!');
                count += 1;
                if count == 5 {
                    let word = u32::try_from(acc).map_err(|_| corrupt("ASCII85"))?;
                    for byte in word.to_be_bytes() {
                        out.put(byte)?;
                    }
                    acc = 0;
                    count = 0;
                }
            }
            b if crate::lex::is_white(b) => {}
            _ => return Err(corrupt("ASCII85")),
        }
    }
    if count == 1 {
        // ISO 32000-2 §7.4.3: a final group of one character is no group.
        return Err(corrupt("ASCII85"));
    }
    if count > 1 {
        for _ in count..5 {
            acc = acc * 85 + 84;
        }
        let word = u32::try_from(acc).map_err(|_| corrupt("ASCII85"))?;
        for &byte in word.to_be_bytes().get(..count as usize - 1).unwrap_or(&[]) {
            out.put(byte)?;
        }
    }
    Ok(())
}

/// RunLengthDecode: a length byte below 128 copies one more byte than
/// it says, one above repeats the next byte 257 less it times, 128 ends.
fn run_length(input: &[u8], out: &mut Out) -> Result<(), Error> {
    let mut i = 0;
    while let Some(&len) = input.get(i) {
        i += 1;
        match len {
            128 => break,
            0..=127 => {
                let end = (i + len as usize + 1).min(input.len());
                out.put_slice(input.get(i..end).unwrap_or(&[]))?;
                i = end;
            }
            _ => {
                let Some(&b) = input.get(i) else { break };
                i += 1;
                for _ in 0..257 - len as usize {
                    out.put(b)?;
                }
            }
        }
    }
    Ok(())
}

/// TIFF predictor 2 and PNG predictors 10 to 15, after Flate or LZW.
fn predict(
    input: &[u8],
    params: Params,
    limit: Limit,
    budget: &Budget,
    effort: &mut Effort,
) -> Result<Owned, Error> {
    let colors = usize::try_from(params.colors)
        .ok()
        .filter(|c| (1..=32).contains(c))
        .ok_or(corrupt("predictor"))?;
    let bits = usize::try_from(params.bits)
        .ok()
        .filter(|b| matches!(b, 1 | 2 | 4 | 8 | 16))
        .ok_or(corrupt("predictor"))?;
    let columns = usize::try_from(params.columns)
        .ok()
        .filter(|c| (1..=1 << 24).contains(c))
        .ok_or(corrupt("predictor"))?;
    let pixel_bits = colors * bits;
    let row = pixel_bits
        .checked_mul(columns)
        .ok_or(corrupt("predictor"))?
        .div_ceil(8);
    let bpp = pixel_bits.div_ceil(8);
    let mut out = Out::new(budget, limit, effort)?;
    match params.predictor {
        2 => {
            for chunk in input.chunks(row) {
                let start = out.bytes.len();
                out.put_slice(chunk)?;
                let written = out.bytes.get_mut(start..).unwrap_or(&mut []);
                tiff_row(written, colors, bits);
            }
        }
        10..=15 => {
            // A row no longer than the data: the parameters are the
            // document's, and a row past them is never read.
            let mut prior = BudgetVec::filled(budget, row.min(input.len()), 0u8)?;
            for chunk in input.chunks(row.saturating_add(1)) {
                let Some((&kind, data)) = chunk.split_first() else {
                    break;
                };
                let start = out.bytes.len();
                out.put_slice(data)?;
                let written = out.bytes.get_mut(start..).unwrap_or(&mut []);
                png_row(kind, written, &prior, bpp)?;
                for (p, &b) in prior.iter_mut().zip(written.iter()) {
                    *p = b;
                }
            }
        }
        _ => out.put_slice(input)?,
    }
    out.finish()
}

fn tiff_row(row: &mut [u8], colors: usize, bits: usize) {
    match bits {
        8 => {
            for i in colors..row.len() {
                let left = row.get(i - colors).copied().unwrap_or(0);
                if let Some(b) = row.get_mut(i) {
                    *b = b.wrapping_add(left);
                }
            }
        }
        16 => {
            let stride = colors * 2;
            let mut i = stride;
            while i + 1 < row.len() {
                let left = u16::from_be_bytes([
                    row.get(i - stride).copied().unwrap_or(0),
                    row.get(i - stride + 1).copied().unwrap_or(0),
                ]);
                let here = u16::from_be_bytes([
                    row.get(i).copied().unwrap_or(0),
                    row.get(i + 1).copied().unwrap_or(0),
                ]);
                let [h, l] = here.wrapping_add(left).to_be_bytes();
                if let Some(b) = row.get_mut(i) {
                    *b = h;
                }
                if let Some(b) = row.get_mut(i + 1) {
                    *b = l;
                }
                i += 2;
            }
        }
        _ => {
            let samples = row.len() * 8 / bits;
            let mask = (1u16 << bits) - 1;
            for s in colors..samples {
                let left = sample(row, s - colors, bits);
                let here = sample(row, s, bits);
                set_sample(row, s, bits, (here + left) & mask);
            }
        }
    }
}

fn sample(row: &[u8], index: usize, bits: usize) -> u16 {
    let bit = index * bits;
    let byte = row.get(bit / 8).copied().unwrap_or(0);
    let shift = 8 - bits - bit % 8;
    u16::from(byte >> shift) & ((1 << bits) - 1)
}

fn set_sample(row: &mut [u8], index: usize, bits: usize, value: u16) {
    let bit = index * bits;
    let shift = 8 - bits - bit % 8;
    let mask = (((1u16 << bits) - 1) << shift) as u8;
    if let Some(byte) = row.get_mut(bit / 8) {
        *byte = (*byte & !mask) | ((value << shift) as u8 & mask);
    }
}

fn png_row(kind: u8, row: &mut [u8], prior: &[u8], bpp: usize) -> Result<(), Error> {
    for i in 0..row.len() {
        let left = if i >= bpp {
            row.get(i - bpp).copied().unwrap_or(0)
        } else {
            0
        };
        let up = prior.get(i).copied().unwrap_or(0);
        let up_left = if i >= bpp {
            prior.get(i - bpp).copied().unwrap_or(0)
        } else {
            0
        };
        let add = match kind {
            0 => 0,
            1 => left,
            2 => up,
            3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
            4 => paeth(left, up, up_left),
            _ => return Err(corrupt("PNG predictor")),
        };
        if let Some(b) = row.get_mut(i) {
            *b = b.wrapping_add(add);
        }
    }
    Ok(())
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let pa = (p - i16::from(a)).abs();
    let pb = (p - i16::from(b)).abs();
    let pc = (p - i16::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicBool;

    fn run(filter: Filter, params: Params, input: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
        let budget = Budget::new(16 << 20).unwrap();
        let cancel = AtomicBool::new(false);
        let mut effort = Effort::new(u64::MAX, &cancel);
        decode(
            filter,
            params,
            input,
            Limit::at_most(limit),
            &budget,
            &mut effort,
        )
        .map(|o| o.as_slice().to_vec())
    }

    fn plain(filter: Filter, input: &[u8]) -> Result<Vec<u8>, Error> {
        run(filter, Params::default(), input, 1 << 20)
    }

    /// "Hello, world" as Python's `zlib.compress` writes it.
    const ZLIB_HELLO: &[u8] = &[
        0x78, 0x9c, 0xf3, 0x48, 0xcd, 0xc9, 0xc9, 0xd7, 0x51, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0x01,
        0x00, 0x1b, 0xd4, 0x04, 0x69,
    ];

    #[test]
    fn flate_reads_zlib_raw_and_a_bad_checksum() {
        assert_eq!(plain(Filter::Flate, ZLIB_HELLO).unwrap(), b"Hello, world");
        let raw = ZLIB_HELLO.get(2..ZLIB_HELLO.len() - 4).unwrap();
        assert_eq!(plain(Filter::Flate, raw).unwrap(), b"Hello, world");
        let mut bad = ZLIB_HELLO.to_vec();
        *bad.last_mut().unwrap() ^= 1;
        bad.extend_from_slice(b"\r\nendstream");
        assert_eq!(plain(Filter::Flate, &bad).unwrap(), b"Hello, world");
        assert_eq!(
            run(Filter::Flate, Params::default(), ZLIB_HELLO, 5),
            Err(Error::Filter(FilterError::Limit))
        );
        assert_eq!(
            plain(Filter::Flate, b"\x78\x9c\xff\xff"),
            Err(Error::Filter(FilterError::Corrupt("Flate")))
        );
    }

    #[test]
    fn hex_and_ascii85() {
        assert_eq!(
            plain(Filter::Hex, b"48 65\n6c6C 6f7>junk").unwrap(),
            b"Hellop"
        );
        assert!(plain(Filter::Hex, b"4G>").is_err());
        // "Man is" and the classic Adobe example's first words.
        assert_eq!(
            plain(Filter::Ascii85, b"9jqo^BlbD-~>").unwrap(),
            b"Man is d"
        );
        assert_eq!(
            plain(Filter::Ascii85, b"<~9jqo^BlbD~>").unwrap(),
            b"Man is "
        );
        assert_eq!(plain(Filter::Ascii85, b"9jqo^Bl~>").unwrap(), b"Man i");
        assert_eq!(plain(Filter::Ascii85, b"z!!~>").unwrap(), b"\0\0\0\0\0");
        assert!(plain(Filter::Ascii85, b"s8W-\"~>").is_err());
        assert!(plain(Filter::Ascii85, b"abc{").is_err());
    }

    #[test]
    fn run_length() {
        assert_eq!(
            plain(
                Filter::RunLength,
                &[2, b'a', b'b', b'c', 254, b'x', 128, b'z']
            )
            .unwrap(),
            b"abcxxx"
        );
        assert_eq!(plain(Filter::RunLength, &[5, b'a']).unwrap(), b"a");
    }

    /// LZW codes written MSB-first at the widths a decoder with the
    /// given early change expects.
    fn lzw_encode(codes: &[u16], early: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut acc: u32 = 0;
        let mut bits = 0;
        let mut next = 258u32;
        let mut width = 9;
        let mut prev_was_data = false;
        for &code in codes {
            acc = acc << width | u32::from(code);
            bits += width;
            while bits >= 8 {
                out.push((acc >> (bits - 8)) as u8);
                bits -= 8;
            }
            if code == 256 {
                next = 258;
                width = 9;
                prev_was_data = false;
                continue;
            }
            if prev_was_data {
                next += 1;
            }
            prev_was_data = true;
            if next + u32::from(early) >= 1 << width && width < 12 {
                width += 1;
            }
        }
        if bits > 0 {
            out.push((acc << (8 - bits)) as u8);
        }
        out
    }

    #[test]
    fn lzw_with_the_specifications_example() {
        // ISO 32000-2 §7.4.4.2: 45 45 45 45 45 65 45 45 45 66.
        let codes = [256, 45, 258, 258, 65, 259, 66, 257];
        let data = lzw_encode(&codes, true);
        assert_eq!(data, [0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01]);
        assert_eq!(
            plain(Filter::Lzw, &data).unwrap(),
            [45, 45, 45, 45, 45, 65, 45, 45, 45, 66]
        );
    }

    #[test]
    fn lzw_grows_its_codes_and_honours_early_change() {
        let mut codes = vec![256];
        codes.extend((0..600u16).map(|i| i % 256));
        codes.push(257);
        let expect: Vec<u8> = (0..600u16).map(|i| (i % 256) as u8).collect();
        for early in [true, false] {
            let params = Params {
                early_change: i64::from(early),
                ..Params::default()
            };
            let data = lzw_encode(&codes, early);
            assert_eq!(run(Filter::Lzw, params, &data, 1 << 20).unwrap(), expect);
        }
        assert!(plain(Filter::Lzw, &lzw_encode(&[256, 300], true)).is_err());
    }

    #[test]
    fn png_and_tiff_predictors() {
        let params = Params {
            predictor: 12,
            colors: 1,
            bits: 8,
            columns: 3,
            ..Params::default()
        };
        // Up, then Sub, then Paeth, then Average rows.
        let rows = [2, 1, 2, 3, 1, 1, 1, 1, 4, 0, 0, 0, 3, 1, 1, 1];
        let input = deflate_stored(&rows);
        assert_eq!(
            run(Filter::Flate, params, &input, 1 << 20).unwrap(),
            [1, 2, 3, 1, 2, 3, 1, 2, 3, 1, 2, 3]
        );
        let tiff = Params {
            predictor: 2,
            colors: 2,
            bits: 8,
            columns: 3,
            ..Params::default()
        };
        let input = deflate_stored(&[1, 10, 1, 1, 1, 1]);
        assert_eq!(
            run(Filter::Flate, tiff, &input, 1 << 20).unwrap(),
            [1, 10, 2, 11, 3, 12]
        );
        let tiff4 = Params {
            predictor: 2,
            colors: 1,
            bits: 4,
            columns: 4,
            ..Params::default()
        };
        let input = deflate_stored(&[0x11, 0x1f]);
        assert_eq!(
            run(Filter::Flate, tiff4, &input, 1 << 20).unwrap(),
            [0x12, 0x32]
        );
        // TIFF at 16 bits: big-endian samples, two colours.
        let tiff16 = Params {
            predictor: 2,
            colors: 2,
            bits: 16,
            columns: 2,
            ..Params::default()
        };
        let input = deflate_stored(&[0x01, 0x00, 0xff, 0xff, 0x00, 0x01, 0x00, 0x02]);
        assert_eq!(
            run(Filter::Flate, tiff16, &input, 1 << 20).unwrap(),
            [0x01, 0x00, 0xff, 0xff, 0x01, 0x01, 0x00, 0x01]
        );
        let bad = Params {
            predictor: 12,
            bits: 3,
            ..Params::default()
        };
        assert!(run(Filter::Flate, bad, &deflate_stored(&[0, 1]), 1 << 20).is_err());
    }

    /// A raw DEFLATE stream of one stored block.
    fn deflate_stored(data: &[u8]) -> Vec<u8> {
        let len = data.len() as u16;
        let mut out = vec![1];
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn expansion_is_held_to_the_limit_and_charged_as_work() {
        let bomb = [129u8, 0].repeat(1000);
        assert_eq!(
            run(Filter::RunLength, Params::default(), &bomb, 1000),
            Err(Error::Filter(FilterError::Limit))
        );
        let budget = Budget::new(16 << 20).unwrap();
        let cancel = AtomicBool::new(false);
        let mut effort = Effort::new(70_000, &cancel);
        assert_eq!(
            decode(
                Filter::RunLength,
                Params::default(),
                &bomb,
                Limit::at_most(1 << 20),
                &budget,
                &mut effort
            )
            .err(),
            Some(Error::Work)
        );
    }

    #[test]
    fn every_refused_reservation_is_resources() {
        let input = deflate_stored(&[2, 1, 2, 3, 1, 1, 1, 1]);
        let params = Params {
            predictor: 12,
            columns: 3,
            ..Params::default()
        };
        for filter in [Filter::Flate, Filter::Hex] {
            let data = if filter == Filter::Flate {
                input.clone()
            } else {
                b"414243".to_vec()
            };
            let cancel = AtomicBool::new(false);
            let mut refused = 0;
            for attempts in 0.. {
                let budget = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
                let mut effort = Effort::new(u64::MAX, &cancel);
                match decode(
                    filter,
                    params,
                    &data,
                    Limit::at_most(1 << 20),
                    &budget,
                    &mut effort,
                ) {
                    Ok(_) => break,
                    Err(error) => {
                        assert_eq!(error, Error::Resources);
                        refused += 1;
                    }
                }
            }
            assert!(refused > 0);
        }
    }
}
