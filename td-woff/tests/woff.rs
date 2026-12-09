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
