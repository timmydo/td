#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! WOFF 1.0 files built here byte by byte, their tables stored or
//! deflated by a small fixed-Huffman encoder, decoded back into the very
//! sfnt they were made from and read by td-font.

use td_font::sfnt::Font;
use td_inflate::allocation::Alloc;
use td_woff::{sniff, Container, Error, Woff, MAX_SFNT_BYTES, MAX_TABLES, WINDOW_BYTES};

fn u16be(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn u32be(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn pad(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

type Tables = Vec<([u8; 4], Vec<u8>)>;

/// A change that breaks a file.
type Break = Box<dyn Fn(&mut Vec<u8>)>;

/// The tables of a font of `glyphs` empty glyphs, `A` and `B` mapped to
/// glyphs 1 and 2, every glyph advancing 500 units but glyph 2, 700:
/// a `loca` and `hmtx` long and repetitive enough to deflate well.
fn tables(glyphs: u16) -> Tables {
    let mut head = vec![0u8; 54];
    head[12..16].copy_from_slice(&0x5f0f_3cf5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut maxp = Vec::new();
    u32be(&mut maxp, 0x0000_5000);
    u16be(&mut maxp, glyphs);
    let mut hhea = vec![0u8; 36];
    hhea[4..6].copy_from_slice(&800u16.to_be_bytes());
    hhea[34..36].copy_from_slice(&glyphs.to_be_bytes());
    let mut hmtx = Vec::new();
    for glyph in 0..glyphs {
        u16be(&mut hmtx, if glyph == 2 { 700 } else { 500 });
        u16be(&mut hmtx, 0);
    }
    let mut cmap = Vec::new();
    u16be(&mut cmap, 0);
    u16be(&mut cmap, 1);
    u16be(&mut cmap, 3);
    u16be(&mut cmap, 1);
    u32be(&mut cmap, 12);
    // Format 4: 'A'..='B' from glyph 1, then the closing segment.
    for value in [4, 32, 0, 4, 0, 0, 0, 0x42, 0xffff, 0, 0x41, 0xffff] {
        u16be(&mut cmap, value);
    }
    u16be(&mut cmap, 1u16.wrapping_sub(0x41));
    for value in [1, 0, 0] {
        u16be(&mut cmap, value);
    }
    vec![
        (*b"cmap", cmap),
        (*b"glyf", Vec::new()),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", vec![0u8; 2 * (usize::from(glyphs) + 1)]),
        (*b"maxp", maxp),
    ]
}

/// The sfnt of `tables`, in their order, each record's checksum its
/// index, as a decoded WOFF writes it.
fn sfnt(flavor: u32, tables: &Tables) -> Vec<u8> {
    let count = tables.len() as u16;
    let power = 1u16 << (15 - count.leading_zeros());
    let mut out = Vec::new();
    u32be(&mut out, flavor);
    u16be(&mut out, count);
    u16be(&mut out, power * 16);
    u16be(&mut out, power.trailing_zeros() as u16);
    u16be(&mut out, count * 16 - power * 16);
    let mut offset = 12 + 16 * tables.len();
    let mut body = Vec::new();
    for (index, (tag, table)) in tables.iter().enumerate() {
        out.extend_from_slice(tag);
        u32be(&mut out, index as u32);
        u32be(&mut out, offset as u32);
        u32be(&mut out, table.len() as u32);
        body.extend_from_slice(table);
        pad(&mut body);
        offset = 12 + 16 * tables.len() + body.len();
    }
    out.extend_from_slice(&body);
    out
}

/// A bit writer as DEFLATE packs: fields least significant bit first,
/// Huffman codes most significant first.
struct Bits {
    out: Vec<u8>,
    at: usize,
}

impl Bits {
    fn bit(&mut self, set: bool) {
        if self.at.is_multiple_of(8) {
            self.out.push(0);
        }
        if set {
            *self.out.last_mut().unwrap() |= 1 << (self.at % 8);
        }
        self.at += 1;
    }
    fn field(&mut self, value: u32, count: u32) {
        for shift in 0..count {
            self.bit(value >> shift & 1 == 1);
        }
    }
    fn code(&mut self, code: u32, len: u32) {
        for shift in (0..len).rev() {
            self.bit(code >> shift & 1 == 1);
        }
    }
    /// A literal or length symbol in the fixed code (RFC 1951 §3.2.6).
    fn symbol(&mut self, symbol: u32) {
        match symbol {
            0..=143 => self.code(0x30 + symbol, 8),
            144..=255 => self.code(0x190 + symbol - 144, 9),
            256..=279 => self.code(symbol - 256, 7),
            _ => self.code(0xc0 + symbol - 280, 8),
        }
    }
}

const LENGTH_BASE: [u32; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u32; 8] = [1, 2, 3, 4, 5, 7, 9, 13];
const DIST_EXTRA: [u32; 8] = [0, 0, 0, 0, 1, 1, 2, 2];

/// `data` as one final fixed-Huffman DEFLATE block, matching greedily at
/// distances up to 16.
fn deflate(data: &[u8]) -> Vec<u8> {
    let mut bits = Bits {
        out: Vec::new(),
        at: 0,
    };
    bits.field(1, 1);
    bits.field(1, 2);
    let mut at = 0;
    while at < data.len() {
        let mut best = (0, 0);
        for distance in 1..=16.min(at) {
            let mut len = 0;
            while len < 258 && at + len < data.len() && data[at + len] == data[at + len - distance]
            {
                len += 1;
            }
            if len > best.0 {
                best = (len, distance);
            }
        }
        let (len, distance) = best;
        if len >= 3 {
            let code = LENGTH_BASE
                .iter()
                .rposition(|&b| b as usize <= len)
                .unwrap();
            bits.symbol(257 + code as u32);
            bits.field(len as u32 - LENGTH_BASE[code], LENGTH_EXTRA[code]);
            let dcode = DIST_BASE
                .iter()
                .rposition(|&b| b as usize <= distance)
                .unwrap();
            bits.code(dcode as u32, 5);
            bits.field(distance as u32 - DIST_BASE[dcode], DIST_EXTRA[dcode]);
            at += len;
        } else {
            bits.symbol(u32::from(data[at]));
            at += 1;
        }
    }
    bits.symbol(256);
    bits.out
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x9c];
    out.extend(deflate(data));
    u32be(&mut out, td_inflate::adler32(data));
    out
}

/// Each table as a WOFF stores it: its bytes, and its own length.
type Stored = Vec<([u8; 4], Vec<u8>, usize)>;

/// `tables` stored, deflated where `compress` says and that is shorter.
fn store(tables: &Tables, compress: bool) -> Stored {
    tables
        .iter()
        .map(|(tag, table)| {
            let packed = zlib(table);
            if compress && packed.len() < table.len() {
                (*tag, packed, table.len())
            } else {
                (*tag, table.clone(), table.len())
            }
        })
        .collect()
}

/// A WOFF of `stored` tables, each record's checksum its index, with
/// optional metadata and private blocks after the tables.
fn woff_with(flavor: u32, stored: &Stored, metadata: &[u8], private: &[u8]) -> Vec<u8> {
    let count = stored.len();
    let mut data = Vec::new();
    let mut entries = Vec::new();
    let start = 44 + 20 * count;
    for (index, (tag, bytes, length)) in stored.iter().enumerate() {
        entries.extend_from_slice(tag);
        u32be(&mut entries, (start + data.len()) as u32);
        u32be(&mut entries, bytes.len() as u32);
        u32be(&mut entries, *length as u32);
        u32be(&mut entries, index as u32);
        data.extend_from_slice(bytes);
        pad(&mut data);
    }
    let meta_at = if metadata.is_empty() {
        0
    } else {
        start + data.len()
    };
    data.extend_from_slice(metadata);
    pad(&mut data);
    let private_at = if private.is_empty() {
        0
    } else {
        start + data.len()
    };
    data.extend_from_slice(private);
    let total = 12
        + 16 * count
        + stored
            .iter()
            .map(|t| t.2.next_multiple_of(4))
            .sum::<usize>();
    let mut out = Vec::new();
    out.extend_from_slice(b"wOFF");
    u32be(&mut out, flavor);
    u32be(&mut out, (start + data.len()) as u32);
    u16be(&mut out, count as u16);
    u16be(&mut out, 0);
    u32be(&mut out, total as u32);
    u16be(&mut out, 1);
    u16be(&mut out, 0);
    for value in [
        meta_at,
        metadata.len(),
        metadata.len(),
        private_at,
        private.len(),
    ] {
        u32be(&mut out, value as u32);
    }
    out.extend_from_slice(&entries);
    out.extend_from_slice(&data);
    out
}

fn woff(flavor: u32, stored: &Stored) -> Vec<u8> {
    woff_with(flavor, stored, &[], &[])
}

fn decode(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let file = Woff::read(bytes)?;
    let mut out = vec![0xaa; file.sfnt_len()];
    let mut window = vec![0u8; WINDOW_BYTES];
    file.decode(&mut out, &mut window, &Alloc::new(usize::MAX))?;
    Ok(out)
}

/// Writes `value` into `bytes` at `at`.
fn poke(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

#[test]
fn the_container_is_known_by_its_first_four_bytes() {
    for (bytes, want) in [
        (&b"\x00\x01\x00\x00rest"[..], Container::TrueType),
        (b"true", Container::TrueType),
        (b"OTTO", Container::Cff),
        (b"ttcf", Container::Collection),
        (b"wOFF", Container::Woff),
        (b"wOF2", Container::Woff2),
        (b"wOF", Container::Unknown),
        (b"", Container::Unknown),
        (b"<svg", Container::Unknown),
        (b"WOFF", Container::Unknown),
    ] {
        assert_eq!(sniff(bytes), want, "{bytes:?}");
    }
}

#[test]
fn stored_tables_decode_to_the_font_they_were_made_from() {
    let tables = tables(3);
    let font = sfnt(0x0001_0000, &tables);
    let bytes = woff(0x0001_0000, &store(&tables, false));
    let file = Woff::read(&bytes).unwrap();
    assert_eq!(file.flavor(), Container::TrueType);
    assert_eq!(file.sfnt_len(), font.len());
    let decoded = decode(&bytes).unwrap();
    assert_eq!(decoded, font);
    let read = Font::parse(&decoded).unwrap();
    assert_eq!(read.glyph('A'), Some(1));
    assert_eq!(read.glyph('B'), Some(2));
    assert_eq!(read.advance(2), Some(700));
}

#[test]
fn deflated_tables_decode_to_the_font_they_were_made_from() {
    let tables = tables(1000);
    let font = sfnt(0x0001_0000, &tables);
    let stored = store(&tables, true);
    let deflated: Vec<&[u8; 4]> = stored
        .iter()
        .filter(|(_, bytes, length)| bytes.len() < *length)
        .map(|(tag, _, _)| tag)
        .collect();
    assert_eq!(
        deflated,
        [b"cmap", b"head", b"hhea", b"hmtx", b"loca"],
        "glyf and maxp stored"
    );
    let bytes = woff(0x0001_0000, &stored);
    assert!(bytes.len() < font.len() / 4);
    let decoded = decode(&bytes).unwrap();
    assert_eq!(decoded, font);
    let read = Font::parse(&decoded).unwrap();
    assert_eq!(read.glyph_count(), 1000);
    assert_eq!(read.advance(999), Some(500));
    assert_eq!(read.advance(2), Some(700));
}

#[test]
fn metadata_and_private_blocks_are_passed_over() {
    let tables = tables(3);
    let bytes = woff_with(0x0001_0000, &store(&tables, true), b"xml", b"mine");
    assert_eq!(decode(&bytes).unwrap(), sfnt(0x0001_0000, &tables));
}

#[test]
fn a_cff_flavour_decodes_and_says_so() {
    let tables = tables(3);
    let bytes = woff(u32::from_be_bytes(*b"OTTO"), &store(&tables, true));
    assert_eq!(Woff::read(&bytes).unwrap().flavor(), Container::Cff);
    let decoded = decode(&bytes).unwrap();
    assert_eq!(sniff(&decoded), Container::Cff);
    let apple = woff(u32::from_be_bytes(*b"true"), &store(&tables, true));
    assert_eq!(Woff::read(&apple).unwrap().flavor(), Container::TrueType);
    let collection = woff(u32::from_be_bytes(*b"ttcf"), &store(&tables, true));
    assert_eq!(
        Woff::read(&collection).err(),
        Some(Error::Malformed("flavor"))
    );
}

#[test]
fn storage_of_another_size_is_refused() {
    let bytes = woff(0x0001_0000, &store(&tables(3), true));
    let file = Woff::read(&bytes).unwrap();
    let mut window = vec![0u8; WINDOW_BYTES];
    for len in [0, file.sfnt_len() - 1, file.sfnt_len() + 1] {
        let mut out = vec![0; len];
        assert_eq!(
            file.decode(&mut out, &mut window, &Alloc::new(usize::MAX)),
            Err(Error::Storage)
        );
    }
    let mut out = vec![0; file.sfnt_len()];
    let mut short = vec![0u8; WINDOW_BYTES - 1];
    assert!(matches!(
        file.decode(&mut out, &mut short, &Alloc::new(usize::MAX)),
        Err(Error::Inflate(_))
    ));
}

#[test]
fn a_header_or_directory_that_does_not_hold_together_is_refused() {
    let good = woff(0x0001_0000, &store(&tables(3), false));
    let entry = |index: usize, field: usize| 44 + 20 * index + field;
    let cases: Vec<(Break, Error)> = vec![
        (Box::new(|b| b.truncate(43)), Error::Truncated("header")),
        (
            Box::new(|b| poke(b, 0, b"wOF2")),
            Error::Malformed("signature"),
        ),
        (
            Box::new(|b| poke(b, 4, b"abcd")),
            Error::Malformed("flavor"),
        ),
        (Box::new(|b| b.push(0)), Error::Malformed("length")),
        (
            Box::new(|b| poke(b, 12, &[0, 0])),
            Error::Malformed("table count"),
        ),
        (
            Box::new(|b| poke(b, 12, &[0, 65])),
            Error::Limit("table count"),
        ),
        (
            Box::new(|b| poke(b, 14, &[0, 1])),
            Error::Malformed("reserved"),
        ),
        (
            Box::new(|b| {
                poke(b, 12, &[0, 64]);
            }),
            Error::Truncated("table directory"),
        ),
        (
            Box::new(move |b| poke(b, entry(1, 0), b"cmap")),
            Error::Malformed("table order"),
        ),
        (
            Box::new(move |b| poke(b, entry(1, 0), b"aaaa")),
            Error::Malformed("table order"),
        ),
        (
            Box::new(move |b| {
                let at = u32::from_be_bytes(b[entry(2, 4)..entry(2, 8)].try_into().unwrap());
                poke(b, entry(2, 4), &(at + 2).to_be_bytes());
            }),
            Error::Malformed("table alignment"),
        ),
        (
            Box::new(move |b| {
                let at: [u8; 4] = b[entry(0, 4)..entry(0, 8)].try_into().unwrap();
                poke(b, entry(2, 4), &at);
            }),
            Error::Malformed("table overlap"),
        ),
        (
            Box::new(move |b| poke(b, entry(0, 4), &40u32.to_be_bytes())),
            Error::Malformed("table offset"),
        ),
        (
            Box::new(move |b| {
                let len = b.len() as u32;
                poke(b, entry(6, 4), &(len - 4).to_be_bytes());
            }),
            Error::Malformed("table offset"),
        ),
        (
            Box::new(move |b| poke(b, entry(0, 4), &u32::MAX.to_be_bytes())),
            Error::Malformed("table offset"),
        ),
        (
            Box::new(move |b| {
                let length: [u8; 4] = b[entry(0, 12)..entry(0, 16)].try_into().unwrap();
                let stored = u32::from_be_bytes(length) + 1;
                poke(b, entry(0, 8), &stored.to_be_bytes());
            }),
            Error::Malformed("table length"),
        ),
        (
            Box::new(move |b| poke(b, entry(0, 12), &u32::MAX.to_be_bytes())),
            Error::Limit("table length"),
        ),
        (
            Box::new(|b| poke(b, 28, &4u32.to_be_bytes())),
            Error::Malformed("metadata block"),
        ),
        (
            Box::new(|b| {
                poke(b, 24, &44u32.to_be_bytes());
                poke(b, 28, &4u32.to_be_bytes());
            }),
            Error::Malformed("metadata block"),
        ),
        (
            Box::new(move |b| {
                let at: [u8; 4] = b[entry(0, 4)..entry(0, 8)].try_into().unwrap();
                poke(b, 36, &at);
                poke(b, 40, &4u32.to_be_bytes());
            }),
            Error::Malformed("table overlap"),
        ),
        (
            Box::new(|b| {
                let len = b.len() as u32;
                poke(b, 36, &len.to_be_bytes());
                poke(b, 40, &1u32.to_be_bytes());
            }),
            Error::Malformed("private block"),
        ),
    ];
    for (index, (break_it, want)) in cases.iter().enumerate() {
        let mut bytes = good.clone();
        break_it(&mut bytes);
        assert_eq!(Woff::read(&bytes).err(), Some(*want), "case {index}");
    }
}

#[test]
fn metadata_and_private_blocks_may_not_overlap() {
    let tables = tables(3);
    let mut bytes = woff_with(0x0001_0000, &store(&tables, false), b"meta", b"priv");
    let meta: [u8; 4] = bytes[24..28].try_into().unwrap();
    poke(&mut bytes, 36, &meta);
    assert_eq!(
        Woff::read(&bytes).err(),
        Some(Error::Malformed("private block"))
    );
}

#[test]
fn a_font_decoding_past_its_bound_is_refused_before_any_is_had() {
    // Four tables each claiming a quarter of the bound and a little more.
    let quarter = MAX_SFNT_BYTES / 4;
    let stored: Stored = [b"aaaa", b"bbbb", b"cccc", b"dddd"]
        .iter()
        .map(|tag| (**tag, zlib(&[0; 64]), quarter))
        .collect();
    assert_eq!(
        Woff::read(&woff(0x0001_0000, &stored)).err(),
        Some(Error::Limit("decoded size"))
    );
    let tags: Vec<[u8; 4]> = (0..=MAX_TABLES as u32).map(|n| n.to_be_bytes()).collect();
    let many: Stored = tags.iter().map(|tag| (*tag, vec![0; 4], 4)).collect();
    assert_eq!(
        Woff::read(&woff(0x0001_0000, &many)).err(),
        Some(Error::Limit("table count"))
    );
    let most: Stored = tags[..MAX_TABLES]
        .iter()
        .map(|tag| (*tag, vec![0; 4], 4))
        .collect();
    assert!(Woff::read(&woff(0x0001_0000, &most)).is_ok());
}

/// A font whose `loca` is stored as `stream` in place of its own zlib.
fn with_loca_stream(stream: Vec<u8>, length: usize) -> Vec<u8> {
    let mut stored = store(&tables(1000), true);
    let loca = stored.iter_mut().find(|(tag, ..)| tag == b"loca").unwrap();
    loca.1 = stream;
    loca.2 = length;
    woff(0x0001_0000, &stored)
}

#[test]
fn a_zlib_stream_that_does_not_hold_together_is_refused() {
    let table = vec![0u8; 2002];
    let good = zlib(&table);
    assert!(decode(&with_loca_stream(good.clone(), 2002)).is_ok());
    let mut header = good.clone();
    header[0] = 0x79;
    let mut check = good.clone();
    check[1] ^= 1;
    let mut dictionary = good.clone();
    dictionary[1] = 0xbb;
    let mut sum = good.clone();
    *sum.last_mut().unwrap() ^= 1;
    let mut trailing = good.clone();
    trailing.push(0);
    let mut short_trailer = good.clone();
    short_trailer.pop();
    let mut longer = vec![0x78, 0x9c];
    longer.extend(deflate(&[0u8; 2003]));
    u32be(&mut longer, td_inflate::adler32(&[0u8; 2003]));
    let mut shorter = vec![0x78, 0x9c];
    shorter.extend(deflate(&[0u8; 2001]));
    u32be(&mut shorter, td_inflate::adler32(&[0u8; 2001]));
    for (stream, want) in [
        (header, Some(Error::Malformed("zlib header"))),
        (check, Some(Error::Malformed("zlib header"))),
        (dictionary, Some(Error::Malformed("zlib preset dictionary"))),
        (sum, Some(Error::Malformed("zlib checksum"))),
        (trailing, Some(Error::Malformed("zlib trailer"))),
        (short_trailer, Some(Error::Malformed("zlib trailer"))),
        (shorter, Some(Error::Malformed("table inflated length"))),
        (vec![0x78], Some(Error::Truncated("zlib header"))),
        (vec![0x78, 0x9c], None),
        (longer, None),
    ] {
        let got = decode(&with_loca_stream(stream, 2002)).err();
        match want {
            Some(want) => assert_eq!(got, Some(want)),
            None => assert!(matches!(got, Some(Error::Inflate(_))), "{got:?}"),
        }
    }
}

#[test]
fn mutated_files_are_read_or_refused_without_a_panic() {
    let tables = tables(300);
    let files = [
        woff(0x0001_0000, &store(&tables, true)),
        woff_with(0x0001_0000, &store(&tables, false), b"meta", b"priv"),
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut decoded = 0;
    for round in 0..3000 {
        let mut bytes = files[round % 2].clone();
        match next() % 4 {
            0 => {
                let at = next() as usize % bytes.len();
                bytes[at] ^= 1 << (next() % 8);
            }
            1 => {
                let at = next() as usize % 120 % bytes.len();
                bytes[at] = next() as u8;
            }
            2 => {
                let len = next() as usize % bytes.len();
                bytes.truncate(len);
            }
            _ => {
                for _ in 0..8 {
                    let at = next() as usize % bytes.len();
                    bytes[at] = next() as u8;
                }
            }
        }
        if let Ok(file) = Woff::read(&bytes) {
            assert!(file.sfnt_len() <= MAX_SFNT_BYTES);
            let mut out = vec![0; file.sfnt_len()];
            let mut window = vec![0u8; WINDOW_BYTES];
            if file
                .decode(&mut out, &mut window, &Alloc::new(usize::MAX))
                .is_ok()
            {
                decoded += 1;
                let _ = Font::parse(&out);
            }
        }
    }
    assert!(decoded > 0, "some mutations leave a file that decodes");
}
#[path = "fixtures/woff2.rs"]
mod packed;

mod woff2 {
    use super::{
        packed::{wrap, Entry},
        tables,
    };
    use td_font::sfnt::{Font, Outline};
    use td_woff::{Error, Woff2, WOFF2_SCRATCH};

    fn entries() -> Vec<Entry> {
        tables(3)
            .into_iter()
            .map(|(tag, data)| {
                let version = if matches!(&tag, b"glyf" | b"loca") {
                    3
                } else {
                    0
                };
                let n = data.len();
                (tag, data, version, n)
            })
            .collect()
    }
    fn get<'a>(tables: &'a mut [Entry], tag: &[u8; 4]) -> &'a mut Entry {
        tables.iter_mut().find(|e| &e.0 == tag).unwrap()
    }
    fn decoded(bytes: &[u8]) -> Result<Vec<u8>, Error> {
        let file = Woff2::read(bytes)?;
        let mut packed = vec![0; file.stream_len()];
        let unpacked = file.unpack(&mut packed, &mut vec![0; WOFF2_SCRATCH], 1 << 22)?;
        let mut out = vec![0xcc; unpacked.sfnt_len()];
        unpacked.write(&mut out)?;
        Ok(out)
    }
    fn table<'a>(sfnt: &'a [u8], tag: &[u8; 4]) -> &'a [u8] {
        let record = sfnt[12..]
            .as_chunks::<16>()
            .0
            .iter()
            .find(|r| &r[..4] == tag)
            .unwrap();
        let at = u32::from_be_bytes(record[8..12].try_into().unwrap()) as usize;
        let len = u32::from_be_bytes(record[12..16].try_into().unwrap()) as usize;
        &sfnt[at..at + len]
    }
    #[test]
    fn stored_tables_in_stream_order_return_sorted_checksums() {
        let mut entries = entries();
        entries.rotate_left(1);
        let mut bytes = wrap(65536, &entries);
        bytes[14..20].fill(255); // reserved and totalSfntSize are advisory
        let sfnt = decoded(&bytes).unwrap();
        let font = Font::parse(&sfnt).unwrap();
        assert_eq!(font.glyph('A'), Some(1));
        assert_eq!(font.advance(2), Some(700));
        assert_eq!(&sfnt[12..16], b"cmap");
        let sum = sfnt
            .as_chunks::<4>()
            .0
            .iter()
            .fold(0u32, |a, &b| a.wrapping_add(u32::from_be_bytes(b)));
        assert_eq!(sum, 0xb1b0afba);
        for n in 0..bytes.len() {
            let mut bad = bytes[..n].to_vec();
            if n >= 12 {
                bad[8..12].copy_from_slice(&(n as u32).to_be_bytes());
            }
            assert!(decoded(&bad).is_err(), "{n}");
        }
    }

    fn transformed(length_code: &[u8]) -> Vec<Entry> {
        let mut entries = entries();
        let mut glyf = vec![0, 0, 0, 1, 0, 3, 0, 0];
        let mut points = vec![8, 8, 5];
        points.extend_from_slice(length_code);
        let streams: &[&[u8]] = &[
            &[0, 0, 0, 1, 255, 255],
            &[3],
            &[11, 1, 10],
            &points,
            &[0, 2, 0, 1, 1, 1],
            &[32, 0, 0, 0, 0, 4, 0, 1, 0, 9, 0, 9],
            &[0; 506],
        ];
        for s in streams {
            glyf.extend_from_slice(&(s.len() as u32).to_be_bytes());
        }
        for s in streams {
            glyf.extend_from_slice(s);
        }
        glyf.push(64);
        *get(&mut entries, b"glyf") = (*b"glyf", glyf, 0, 1); // origLength need not match
        *get(&mut entries, b"loca") = (*b"loca", vec![], 0, 8);
        *get(&mut entries, b"hmtx") = (*b"hmtx", vec![3, 1, 244, 1, 244, 2, 188], 1, 12);
        entries
    }

    #[test]
    fn all_three_standard_506_forms_rebuild_outlines_locations_and_metrics() {
        for code in [&[255, 253][..], &[254, 0], &[253, 1, 250]] {
            let bytes = wrap(65536, &transformed(code));
            let sfnt = decoded(&bytes).unwrap();
            let font = Font::parse(&sfnt).unwrap();
            let mut outline = Outline::new();
            font.outline(1, &mut outline).unwrap();
            assert_eq!(
                outline
                    .points()
                    .iter()
                    .map(|p| (p.x, p.y))
                    .collect::<Vec<_>>(),
                [(8., 0.), (8., 8.), (3., 8.)]
            );
            assert!(outline.overlap());
            font.outline(2, &mut outline).unwrap();
            assert_eq!((outline.points()[0].x, outline.points()[0].y), (9., 1.));
            assert_eq!(
                table(&sfnt, b"hmtx"),
                [1, 244, 0, 0, 1, 244, 0, 3, 2, 188, 0, 4]
            );
        }
    }
    #[test]
    fn paired_triplets_of_each_width_keep_signs_and_off_curve_points() {
        let mut entries = transformed(&[255, 253]);
        let glyf = &mut get(&mut entries, b"glyf").1;
        glyf[42] = 4;
        glyf[16..20].copy_from_slice(&4u32.to_be_bytes());
        glyf[20..24].copy_from_slice(&12u32.to_be_bytes());
        glyf.splice(
            43..49,
            [
                83,
                119 | 128,
                120,
                127,
                0x12,
                1,
                2,
                0x12,
                0x34,
                0x56,
                0x02,
                0x34,
                0x05,
                0x67,
            ],
        );
        let sfnt = decoded(&wrap(65536, &entries)).unwrap();
        let mut outline = Outline::new();
        Font::parse(&sfnt)
            .unwrap()
            .outline(1, &mut outline)
            .unwrap();
        assert_eq!(
            outline
                .points()
                .iter()
                .map(|p| (p.x, p.y, p.on))
                .collect::<Vec<_>>(),
            [
                (50., 51., true),
                (564., 566., false),
                (273., -544., true),
                (837., 839., true)
            ]
        );
    }

    #[test]
    fn a_compressed_head_table_spends_one_fonts_work_allowance() {
        // RFC 7932 single-code trees, command 399. Insert a zero
        // and copy from distance one until the table is 2 MiB long.
        let n = 1usize << 21;
        let mut stream = super::Bits {
            out: Vec::new(),
            at: 0,
        };
        for (value, width) in [
            (0, 1),
            (1, 2),
            (2, 2),
            ((n - 1) as u32, 24),
            (0, 13),
            (1, 4),
            (0, 8),
            (1, 4),
            (399, 10),
            (1, 4),
            (16, 6),
            ((n - 1 - 2118) as u32, 24),
            (0, 1),
        ] {
            stream.field(value, width);
        }
        let mut bytes = vec![0; 48];
        bytes[..8].copy_from_slice(b"wOF2\x00\x01\x00\x00");
        bytes[13] = 1;
        bytes[20..24].copy_from_slice(&(stream.out.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&[1, 129, 128, 128, 0]);
        bytes.extend(stream.out);
        let size = bytes.len() as u32;
        bytes[8..12].copy_from_slice(&size.to_be_bytes());
        assert!(bytes.len() < 70);
        let file = Woff2::read(&bytes).unwrap();
        let mut packed = vec![255; n];
        let mut scratch = vec![0; WOFF2_SCRATCH];
        assert!(matches!(
            file.unpack(&mut packed, &mut scratch, n - 1),
            Err(Error::Limit("Brotli work"))
        ));
        let tables = file.unpack(&mut packed, &mut scratch, 2 * n).unwrap();
        let mut sfnt = vec![0; tables.sfnt_len()];
        tables.write(&mut sfnt).unwrap();
        assert_eq!(table(&sfnt, b"head").len(), n);
        assert!(table(&sfnt, b"head")[12..].iter().all(|&b| b == 0));
    }

    #[test]
    fn mutate_each_woff2_byte_with_fixed_output_space() {
        let bytes = wrap(65536, &transformed(&[255, 253]));
        let mut scratch = vec![0; WOFF2_SCRATCH];
        let mut successes = 0;
        for i in 0..bytes.len() {
            let mut bad = bytes.clone();
            bad[i] ^= 0x81;
            let Ok(file) = Woff2::read(&bad) else {
                continue;
            };
            let mut stream = [0; 4096];
            let Some(buf) = stream.get_mut(..file.stream_len()) else {
                continue;
            };
            let Ok(tables) = file.unpack(buf, &mut scratch, 1 << 18) else {
                continue;
            };
            let mut sfnt = [0; 4096];
            if let Some(out) = sfnt.get_mut(..tables.sfnt_len()) {
                if tables.write(out).is_ok() {
                    successes += 1;
                    let _ = Font::parse(out);
                }
            }
        }
        assert!(successes > 0 && successes < bytes.len());
    }

    #[test]
    fn long_locations_and_missing_tail_bearings() {
        let mut tables = transformed(&[255, 253]);
        get(&mut tables, b"head").1[51] = 1;
        get(&mut tables, b"glyf").1[7] = 1;
        get(&mut tables, b"loca").3 = 16;
        get(&mut tables, b"hhea").1[35] = 2;
        // The long metrics have explicit bearings. Derive the last.
        *get(&mut tables, b"hmtx") = (*b"hmtx", vec![2, 1, 244, 2, 188, 0, 9, 0, 8], 1, 10);
        let sfnt = decoded(&wrap(65536, &tables)).unwrap();
        assert_eq!(table(&sfnt, b"hmtx"), [1, 244, 0, 9, 2, 188, 0, 8, 0, 4]);
        assert_eq!(table(&sfnt, b"loca").len(), 16);
        assert_eq!(Font::parse(&sfnt).unwrap().advance(2), Some(700));
        *get(&mut tables, b"hmtx") = (*b"hmtx", vec![1, 1, 244, 2, 188, 0, 5], 1, 10);
        let sfnt = decoded(&wrap(65536, &tables)).unwrap();
        assert_eq!(table(&sfnt, b"hmtx"), [1, 244, 0, 0, 2, 188, 0, 3, 0, 5]);
    }

    #[test]
    fn private_data_must_end_at_the_end_of_the_file() {
        let mut bytes = wrap(65536, &entries());
        bytes[24..28].fill(0);
        super::pad(&mut bytes);
        let at = bytes.len() as u32;
        bytes[40..44].copy_from_slice(&at.to_be_bytes());
        bytes[47] = 1;
        bytes.extend_from_slice(&[1, 0, 0, 0]);
        bytes[8..12].copy_from_slice(&(at + 4).to_be_bytes());
        assert!(Woff2::read(&bytes).is_err());
    }

    #[test]
    fn header_versions_are_independent_of_optional_blocks() {
        let mut bytes = wrap(65536, &entries());
        bytes[24..28].copy_from_slice(&[0, 1, 0, 9]);
        decoded(&bytes).unwrap();
        bytes[39] = 1;
        assert!(Woff2::read(&bytes).is_err(), "metadata size without block");
    }

    #[test]
    fn a_zero_table_count_is_malformed() {
        let mut bytes = wrap(65536, &entries());
        bytes[12..14].fill(0);
        assert!(matches!(
            Woff2::read(&bytes),
            Err(Error::Malformed("table count"))
        ));
    }

    #[test]
    fn optional_blocks_have_checked_positions_and_padding() {
        let mut bytes = wrap(65536, &entries());
        bytes[24..28].copy_from_slice(&[2, 9, 1, 5]);
        bytes[39] = 12;
        for at in [28, 40] {
            super::pad(&mut bytes);
            let start = bytes.len() as u32;
            bytes[at..at + 4].copy_from_slice(&start.to_be_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&1u32.to_be_bytes());
            bytes.push(7);
        }
        let size = bytes.len() as u32;
        bytes[8..12].copy_from_slice(&size.to_be_bytes());
        decoded(&bytes).unwrap();
        bytes[39] = 0;
        assert!(
            Woff2::read(&bytes).is_err(),
            "no uncompressed metadata size"
        );
        bytes[39] = 12;
        let n = bytes.len();
        bytes[n - 2] = 1;
        assert!(decoded(&bytes).is_err());
        bytes[n - 2] = 0;
        bytes[43] -= 1;
        assert!(decoded(&bytes).is_err());
    }

    #[test]
    fn bad_headers_unknown_transforms_and_stream_mismatch() {
        let bytes = wrap(65536, &entries());
        for (i, value) in [
            (0, 0),
            (11, 0),
            (48, 64),
            (49, 128),
            (23, 0),
            (28, 1),
            (40, 1),
        ] {
            let mut bad = bytes.clone();
            bad[i] = value;
            assert!(decoded(&bad).is_err(), "{i}");
        }
        let file = Woff2::read(&bytes).unwrap();
        let mut packed = vec![0; file.stream_len()];
        assert!(matches!(
            file.unpack(&mut packed, &mut [], 1),
            Err(Error::Limit(_))
        ));
        let mut duplicate = entries();
        duplicate.push(duplicate[0].clone());
        assert!(decoded(&wrap(65536, &duplicate)).is_err());
        let mut lied = entries();
        get(&mut lied, b"cmap").3 += 1;
        assert!(decoded(&wrap(65536, &lied)).is_err());
    }
    #[test]
    fn reject_split_stream_overruns_missing_boxes_and_wrong_loca_lengths() {
        for i in 0..9 {
            let mut tables = transformed(&[255, 253]);
            match i {
                0 => get(&mut tables, b"loca").3 += 2,
                1 => get(&mut tables, b"loca").1.push(0),
                2 => get(&mut tables, b"glyf").1[11] += 1,
                3 => get(&mut tables, b"glyf").1[57] = 0, // missing composite bbox
                4 => get(&mut tables, b"glyf").1[57] |= 128, // empty glyph with bbox
                5 => get(&mut tables, b"hmtx").1[0] = 0,
                6 => get(&mut tables, b"hmtx").1[0] = 4,
                7 => get(&mut tables, b"glyf").1[42] = 4, // extra point
                _ => get(&mut tables, b"loca").2 = 3,
            }
            assert!(decoded(&wrap(65536, &tables)).is_err(), "{i}");
        }
    }
}
