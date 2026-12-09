#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! Font programs as documents embed them: read by glyph id, through the
//! symbol and Macintosh cmaps and the `post` table's names, with no
//! Unicode map or horizontal metrics required. The fonts are built here,
//! byte by byte, as small as the reader admits.

use td_font::sfnt::{Error, Font};

fn u16be(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn u32be(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// A font of `glyphs` empty glyphs with the given extra tables.
fn font(glyphs: u16, extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut head = vec![0u8; 54];
    head[12..16].copy_from_slice(&0x5f0f_3cf5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut maxp = Vec::new();
    u32be(&mut maxp, 0x0000_5000);
    u16be(&mut maxp, glyphs);
    let loca = vec![0u8; 2 * (usize::from(glyphs) + 1)];
    let mut tables: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"glyf", Vec::new()),
        (b"head", head),
        (b"loca", loca),
        (b"maxp", maxp),
    ];
    tables.extend(extra.iter().cloned());
    let mut out = Vec::new();
    u32be(&mut out, 0x0001_0000);
    u16be(&mut out, tables.len() as u16);
    out.extend_from_slice(&[0; 6]);
    let mut offset = 12 + 16 * tables.len();
    let mut body = Vec::new();
    for (tag, table) in &tables {
        out.extend_from_slice(*tag);
        u32be(&mut out, 0);
        u32be(&mut out, offset as u32);
        u32be(&mut out, table.len() as u32);
        body.extend_from_slice(table);
        while body.len() % 4 != 0 {
            body.push(0);
        }
        offset = 12 + 16 * tables.len() + body.len();
    }
    out.extend_from_slice(&body);
    out
}

/// A `cmap` of the given subtables, each `(platform, encoding, bytes)`.
fn cmap(subtables: &[(u16, u16, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    u16be(&mut out, 0);
    u16be(&mut out, subtables.len() as u16);
    let mut offset = 4 + 8 * subtables.len();
    for (platform, encoding, table) in subtables {
        u16be(&mut out, *platform);
        u16be(&mut out, *encoding);
        u32be(&mut out, offset as u32);
        offset += table.len();
    }
    for (_, _, table) in subtables {
        out.extend_from_slice(table);
    }
    out
}

/// Format 0: 256 one-byte glyph ids.
fn format0(map: &[(u8, u8)]) -> Vec<u8> {
    let mut out = Vec::new();
    u16be(&mut out, 0);
    u16be(&mut out, 262);
    u16be(&mut out, 0);
    let mut ids = [0u8; 256];
    for &(code, glyph) in map {
        ids[usize::from(code)] = glyph;
    }
    out.extend_from_slice(&ids);
    out
}

/// Format 4 of one segment `start..=end` mapped from `first` on, and
/// the closing 0xFFFF segment.
fn format4(start: u16, end: u16, first: u16) -> Vec<u8> {
    let mut out = Vec::new();
    u16be(&mut out, 4);
    u16be(&mut out, 32);
    u16be(&mut out, 0);
    u16be(&mut out, 4); // two segments, doubled
    out.extend_from_slice(&[0; 6]);
    for end in [end, 0xffff] {
        u16be(&mut out, end);
    }
    u16be(&mut out, 0);
    for start in [start, 0xffff] {
        u16be(&mut out, start);
    }
    for delta in [first.wrapping_sub(start), 1] {
        u16be(&mut out, delta);
    }
    for _ in 0..2 {
        u16be(&mut out, 0);
    }
    out
}

/// Format 6: codes from `first`, one glyph id each.
fn format6(first: u16, ids: &[u16]) -> Vec<u8> {
    let mut out = Vec::new();
    u16be(&mut out, 6);
    u16be(&mut out, 10 + 2 * ids.len() as u16);
    u16be(&mut out, 0);
    u16be(&mut out, first);
    u16be(&mut out, ids.len() as u16);
    for &id in ids {
        u16be(&mut out, id);
    }
    out
}

/// A `post` header of the given version, its 32 bytes.
fn post_header(version: u32) -> Vec<u8> {
    let mut out = Vec::new();
    u32be(&mut out, version);
    out.extend_from_slice(&[0; 28]);
    out
}

/// Format 2: an index per glyph and the table's own names.
fn post2(indices: &[u16], names: &[&str]) -> Vec<u8> {
    let mut out = post_header(0x0002_0000);
    u16be(&mut out, indices.len() as u16);
    for &index in indices {
        u16be(&mut out, index);
    }
    for name in names {
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
    }
    out
}

#[test]
fn a_program_needs_no_unicode_map_and_no_metrics() {
    let data = font(4, &[]);
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.glyph_count(), 4);
    assert_eq!(program.glyph('A'), None);
    assert_eq!(program.advance(1), None);
    assert_eq!(program.ascender(), 0);
    assert!(!program.has_cmap(3, 1));
    assert_eq!(program.glyph_name(1), None);
    // A face asks for what a program does without, and says so.
    assert_eq!(Font::parse(&data).err(), Some(Error::Missing("hhea")));
}

#[test]
fn a_face_is_refused_as_it_always_was() {
    let mut hhea = vec![0u8; 36];
    hhea[34..36].copy_from_slice(&1u16.to_be_bytes());
    let hmtx = vec![0u8; 4 + 2 * 3];
    let symbol = cmap(&[(3, 0, format4(0xf020, 0xf07e, 1))]);
    let data = font(4, &[(b"hhea", hhea.clone()), (b"hmtx", hmtx.clone())]);
    assert_eq!(Font::parse(&data).err(), Some(Error::Missing("cmap")));
    let data = font(4, &[(b"hhea", hhea), (b"hmtx", hmtx), (b"cmap", symbol)]);
    assert_eq!(
        Font::parse(&data).err(),
        Some(Error::Missing("unicode cmap"))
    );
    // The program reads the same font through its symbol map.
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.advance(2), Some(0));
    assert_eq!(program.code_glyph(3, 0, 0xf021), Some(2));
}

#[test]
fn symbol_and_macintosh_maps_by_code() {
    let maps = cmap(&[
        (1, 0, format0(&[(65, 3), (66, 9)])),
        (3, 0, format4(0xf041, 0xf043, 1)),
        (3, 1, format6(0x20, &[2, 0, 3])),
    ]);
    let data = font(5, &[(b"cmap", maps)]);
    let program = Font::parse_program(&data).unwrap();
    assert!(program.has_cmap(1, 0) && program.has_cmap(3, 0) && program.has_cmap(3, 1));
    assert!(!program.has_cmap(0, 3));
    // Format 0 by byte; glyph 9 is past the face.
    assert_eq!(program.code_glyph(1, 0, 65), Some(3));
    assert_eq!(program.code_glyph(1, 0, 66), None);
    assert_eq!(program.code_glyph(1, 0, 300), None);
    // Format 4 at 0xF000 plus the byte, as symbol fonts map.
    assert_eq!(program.code_glyph(3, 0, 0xf041), Some(1));
    assert_eq!(program.code_glyph(3, 0, 0xf043), Some(3));
    assert_eq!(program.code_glyph(3, 0, 0x41), None);
    // Format 6 from its first code; the missing glyph is none.
    assert_eq!(program.code_glyph(3, 1, 0x20), Some(2));
    assert_eq!(program.code_glyph(3, 1, 0x21), None);
    assert_eq!(program.code_glyph(3, 1, 0x22), Some(3));
    assert_eq!(program.code_glyph(3, 1, 0x23), None);
    // The (3,1) format 6 map is not a face's Unicode map, which is format
    // 4 or 12 alone.
    assert_eq!(program.glyph(' '), None);
}

#[test]
fn a_truncated_subtable_is_no_map() {
    let mut short = format6(0x20, &[1, 2, 3]);
    short.truncate(12);
    let data = font(5, &[(b"cmap", cmap(&[(3, 0, short)]))]);
    let program = Font::parse_program(&data).unwrap();
    assert!(!program.has_cmap(3, 0));
    assert_eq!(program.code_glyph(3, 0, 0x20), None);
}

#[test]
fn post_format_2_names_standard_and_own() {
    // Glyph 1 is "space" (standard 3), 2 and 3 the table's own names.
    let post = post2(&[0, 3, 258, 259], &["alpha.sc", "f_f_i"]);
    let data = font(4, &[(b"post", post)]);
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.glyph_name(0), Some(&b".notdef"[..]));
    assert_eq!(program.glyph_name(1), Some(&b"space"[..]));
    assert_eq!(program.glyph_name(2), Some(&b"alpha.sc"[..]));
    assert_eq!(program.glyph_name(3), Some(&b"f_f_i"[..]));
    assert_eq!(program.glyph_name(4), None);
    assert_eq!(program.glyph_by_name(b"space"), Some(1));
    assert_eq!(program.glyph_by_name(b"f_f_i"), Some(3));
    assert_eq!(program.glyph_by_name(b"A"), None);
    assert_eq!(program.glyph_by_name(b"nothing"), None);
}

#[test]
fn post_format_1_is_the_standard_order() {
    let data = font(258, &[(b"post", post_header(0x0001_0000))]);
    let program = Font::parse_program(&data).unwrap();
    for (glyph, name) in [
        (0, ".notdef"),
        (3, "space"),
        (36, "A"),
        (68, "a"),
        (98, "Adieresis"),
        (172, "nonbreakingspace"),
        (210, "apple"),
        (257, "dcroat"),
    ] {
        assert_eq!(program.glyph_name(glyph), Some(name.as_bytes()), "{glyph}");
        assert_eq!(program.glyph_by_name(name.as_bytes()), Some(glyph));
    }
    // A face of fewer glyphs names only those it has.
    let data = font(40, &[(b"post", post_header(0x0001_0000))]);
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.glyph_by_name(b"dcroat"), None);
    assert_eq!(program.glyph_by_name(b"A"), Some(36));
}

#[test]
fn a_post_that_does_not_hold_together_names_nothing() {
    // An index count past the table, and a version with no names.
    let mut post = post2(&[0, 258], &["x"]);
    post.truncate(35);
    for post in [post, post_header(0x0003_0000), post_header(0x0002_5000)] {
        let data = font(2, &[(b"post", post)]);
        let program = Font::parse_program(&data).unwrap();
        assert_eq!(program.glyph_name(1), None);
        assert_eq!(program.glyph_by_name(b".notdef"), None);
    }
    // A name past the table's own strings is none, not another's.
    let data = font(2, &[(b"post", post2(&[0, 260], &["x"]))]);
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.glyph_name(1), None);
}

/// Format 12 of one group `start..=end` mapped from `first` on.
fn format12(start: u32, end: u32, first: u32) -> Vec<u8> {
    let mut out = Vec::new();
    u16be(&mut out, 12);
    u16be(&mut out, 0);
    u32be(&mut out, 28);
    u32be(&mut out, 0);
    u32be(&mut out, 1);
    for value in [start, end, first] {
        u32be(&mut out, value);
    }
    out
}

fn hhea(long_metrics: u16) -> Vec<u8> {
    let mut out = vec![0u8; 36];
    out[4..6].copy_from_slice(&800u16.to_be_bytes());
    out[34..36].copy_from_slice(&long_metrics.to_be_bytes());
    out
}

#[test]
fn a_program_takes_metrics_both_or_neither() {
    // One without the other is no metrics, and is not checked.
    for extra in [(b"hhea", vec![0u8; 3]), (b"hmtx", vec![0u8; 1])] {
        let data = font(4, &[extra]);
        let program = Font::parse_program(&data).unwrap();
        assert_eq!(program.advance(0), None);
        assert_eq!(program.ascender(), 0);
    }
    // Both are read, and checked as a face's are.
    let data = font(
        4,
        &[
            (b"hhea", hhea(1)),
            (b"hmtx", vec![0, 7, 0, 0, 0, 0, 0, 0, 0, 0]),
        ],
    );
    let program = Font::parse_program(&data).unwrap();
    assert_eq!((program.ascender(), program.advance(3)), (800, Some(7)));
    let data = font(4, &[(b"hhea", vec![0u8; 20]), (b"hmtx", vec![0u8; 10])]);
    assert_eq!(
        Font::parse_program(&data).err(),
        Some(Error::Truncated("hhea"))
    );
    let data = font(4, &[(b"hhea", hhea(5)), (b"hmtx", vec![0u8; 10])]);
    assert_eq!(
        Font::parse_program(&data).err(),
        Some(Error::Malformed("horizontal metric count"))
    );
    let data = font(4, &[(b"hhea", hhea(2)), (b"hmtx", vec![0u8; 10])]);
    assert_eq!(
        Font::parse_program(&data).err(),
        Some(Error::Truncated("hmtx"))
    );
}

#[test]
fn a_face_reports_hhea_before_looking_for_hmtx() {
    let data = font(4, &[(b"hhea", vec![0u8; 20])]);
    assert_eq!(Font::parse(&data).err(), Some(Error::Truncated("hhea")));
    let data = font(4, &[(b"hhea", hhea(0))]);
    assert_eq!(
        Font::parse(&data).err(),
        Some(Error::Malformed("horizontal metric count"))
    );
    let data = font(4, &[(b"hhea", hhea(1))]);
    assert_eq!(Font::parse(&data).err(), Some(Error::Missing("hmtx")));
}

#[test]
fn a_malformed_unicode_map_leaves_a_program_its_others() {
    let mut broken = format12(0x20, 0x7e, 1);
    broken[12..16].copy_from_slice(&100u32.to_be_bytes());
    let maps = cmap(&[(3, 10, broken), (3, 0, format4(0xf020, 0xf07e, 1))]);
    let metrics = [(b"hhea", hhea(1)), (b"hmtx", vec![0u8; 10])];
    let mut tables = metrics.to_vec();
    tables.push((b"cmap", maps));
    let data = font(4, &tables);
    assert_eq!(
        Font::parse(&data).err(),
        Some(Error::Truncated("cmap format 12"))
    );
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.glyph(' '), None);
    assert!(!program.has_cmap(3, 10));
    assert_eq!(program.code_glyph(3, 0, 0xf020), Some(1));
}

#[test]
fn a_face_passes_byte_and_trimmed_unicode_maps_over_unread() {
    // A truncated (3,1) format 6 is not the face's refusal: it is skipped
    // before it is read, so the face lacks a Unicode map as before.
    let mut short = format6(0x20, &[1, 2, 3]);
    short.truncate(12);
    let metrics = [(b"hhea", hhea(1)), (b"hmtx", vec![0u8; 10])];
    for map in [short, format0(&[(32, 1)])] {
        let mut tables = metrics.to_vec();
        tables.push((b"cmap", cmap(&[(3, 1, map)])));
        let data = font(4, &tables);
        assert_eq!(
            Font::parse(&data).err(),
            Some(Error::Missing("unicode cmap"))
        );
    }
}

#[test]
fn a_code_map_is_resolved_once_and_reused() {
    let maps = cmap(&[(3, 10, format12(0x1f600, 0x1f602, 1))]);
    let data = font(5, &[(b"cmap", maps)]);
    let program = Font::parse_program(&data).unwrap();
    let map = program.code_map(3, 10).unwrap();
    assert_eq!(map.glyph(0x1f600), Some(1));
    assert_eq!(map.glyph(0x1f602), Some(3));
    assert_eq!(map.glyph(0x1f603), None);
    assert_eq!(program.glyph('\u{1f601}'), Some(2));
    assert!(program.code_map(3, 0).is_none());
}

#[test]
fn maps_that_do_not_hold_together_are_none() {
    // A truncated format 0.
    let mut short = format0(&[(65, 1)]);
    short.truncate(100);
    let data = font(5, &[(b"cmap", cmap(&[(1, 0, short)]))]);
    assert!(!Font::parse_program(&data).unwrap().has_cmap(1, 0));
    // A directory claiming 65535 records in four bytes.
    let data = font(5, &[(b"cmap", vec![0, 0, 0xff, 0xff])]);
    let program = Font::parse_program(&data).unwrap();
    assert!(!program.has_cmap(3, 0));
    assert_eq!(program.glyph('A'), None);
    // Format 6 codes far past its range, whatever the pointer width.
    let data = font(5, &[(b"cmap", cmap(&[(3, 0, format6(0x20, &[1, 2]))]))]);
    let map = Font::parse_program(&data).unwrap().code_map(3, 0).unwrap();
    for code in [0x1f, 0x22, 0x8000_0000, 0x8000_0020, u32::MAX] {
        assert_eq!(map.glyph(code), None, "{code:#x}");
    }
    assert_eq!(map.glyph(0x21), Some(2));
}

#[test]
fn post_names_are_found_wherever_the_table_keeps_them() {
    // A standard name among the table's own strings, and one of its own
    // strings twice: each glyph so named is found, the first first.
    let post = post2(&[0, 258, 3, 260, 259], &["space", "alpha", "alpha"]);
    let data = font(5, &[(b"post", post)]);
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.glyph_name(1), Some(&b"space"[..]));
    assert_eq!(program.glyph_by_name(b"space"), Some(1));
    assert_eq!(program.glyph_name(3), Some(&b"alpha"[..]));
    assert_eq!(program.glyph_by_name(b"alpha"), Some(3));
    // A string running past the table ends the table's own names.
    let mut post = post2(&[0, 258, 259], &["ok", "cut"]);
    post.truncate(post.len() - 1);
    let data = font(3, &[(b"post", post)]);
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.glyph_name(1), Some(&b"ok"[..]));
    assert_eq!(program.glyph_name(2), None);
    assert_eq!(program.glyph_by_name(b"cu"), None);
    // A format 1 table shorter than its header names nothing.
    let data = font(4, &[(b"post", 0x0001_0000u32.to_be_bytes().to_vec())]);
    let program = Font::parse_program(&data).unwrap();
    assert_eq!(program.glyph_name(3), None);
    assert_eq!(program.glyph_by_name(b"space"), None);
}

#[test]
fn whether_post_names_glyphs_is_read_from_its_header() {
    // A format 2 table whose glyph 0 names past its strings still names.
    let named = font(4, &[(b"post", post2(&[300, 3, 258, 0], &["alpha.sc"]))]);
    let program = Font::parse_program(&named).unwrap();
    assert!(program.names_glyphs());
    assert_eq!(program.glyph_name(0), None);
    assert_eq!(program.glyph_by_name(b"alpha.sc"), Some(2));
    let standard = font(4, &[(b"post", post_header(0x0001_0000))]);
    assert!(Font::parse_program(&standard).unwrap().names_glyphs());
    for post in [post_header(0x0003_0000), vec![0u8; 8]] {
        let data = font(4, &[(b"post", post)]);
        assert!(!Font::parse_program(&data).unwrap().names_glyphs());
    }
    assert!(!Font::parse_program(&font(4, &[])).unwrap().names_glyphs());
}

fn face_for(scalar: char, width: u16) -> Vec<u8> {
    let code = u32::from(scalar);
    let mut hmtx = width.to_be_bytes().to_vec();
    hmtx.extend_from_slice(&[0; 4]);
    font(
        2,
        &[
            (b"cmap", cmap(&[(3, 10, format12(code, code, 1))])),
            (b"hhea", hhea(1)),
            (b"hmtx", hmtx),
        ],
    )
}

#[test]
fn borrowed_styles_measure_the_original_and_map_cell_stand_ins() {
    use td_font::family::{Advance, Family};
    use td_font::style::Style::{Bold, BoldItalic, Italic, Regular};

    let regular = face_for('M', 650);
    let italic = face_for('▸', 0);
    let family = Family {
        regular: &regular,
        bold: Some(&[]),
        italic: Some(&italic),
        bold_italic: None,
    };
    let cell = Advance {
        units: 650,
        units_per_em: 1000,
    };
    assert_eq!(family.cell_advance(), Some(cell));
    assert_eq!(family.advance(Bold, 'M'), Some((Regular, cell)));
    let zero = Advance {
        units: 0,
        units_per_em: 1000,
    };
    assert_eq!(family.advance(BoldItalic, '▸'), Some((Italic, zero)));
    assert_eq!(family.advance(Italic, '⏵'), None);
    assert!(family.covers_cell(Italic, '⏵'));
    assert!(!family.covers_cell(Regular, '⏵'));
}

#[test]
fn headless_measurement_uses_proportional_then_mono_then_bitmap() {
    use td_font::family::{Advance, Family, Measured, Monospace};
    use td_font::style::Style::{Bold, Regular};

    let letters = face_for('A', 700);
    let grid = face_for('M', 500);
    let mark = face_for('▸', 900);
    let family = Family {
        regular: &letters,
        bold: None,
        italic: None,
        bold_italic: None,
    };
    let mono = Family {
        regular: &grid,
        bold: Some(&mark),
        ..family
    };
    let grid = Monospace::new(mono).unwrap();
    let cell = Measured::Mono(Advance {
        units: 500,
        units_per_em: 1000,
    });
    let lookup = |scalar| Measured::lookup(Some(family), Some(grid), Bold, scalar);

    let missing_cell = Measured::lookup(None, Monospace::new(family), Regular, 'A');
    assert_eq!(missing_cell, Measured::Bitmap);
    assert_eq!(missing_cell.at(20, 512), 512);

    let letter = lookup('A');
    assert_eq!(
        letter,
        Measured::Family {
            style: Regular,
            advance: Advance {
                units: 700,
                units_per_em: 1000
            }
        }
    );
    assert_eq!(letter.at(20, 512), 896);
    let substitute = lookup('⏵');
    assert_eq!(substitute, cell);
    assert_eq!(substitute.at(20, 512), 640);
    assert_eq!(lookup('?'), Measured::Bitmap);
    assert_eq!(lookup('?').at(20, 512), 512);
    assert_eq!(Measured::lookup(None, Some(grid), Bold, 'M'), cell);
    assert_eq!(
        Measured::lookup(Some(mono), None, Bold, '⏵'),
        Measured::Bitmap
    );
}
