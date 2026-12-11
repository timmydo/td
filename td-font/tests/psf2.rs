#![allow(clippy::unwrap_used)]

use td_font::psf2::{Error, Face, Layout};

fn face(header: [u32; 6], glyphs: &[u8], table: &[u8]) -> Vec<u8> {
    let mut data = vec![0x72, 0xb5, 0x4a, 0x86, 0, 0, 0, 0];
    for value in header {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend_from_slice(glyphs);
    data.extend_from_slice(table);
    data
}

#[test]
fn bitmaps_are_bounded_by_the_declared_cell_and_glyph_count() {
    let data = face(
        [32, 1, 2, 4, 2, 9],
        &[0xff, 0xff, 0, 0, 0, 0, 0x40, 0x80],
        b" \xffB\xff",
    );
    let layout = Layout::read(&data).unwrap();
    assert_eq!(
        (layout.width(), layout.height(), layout.glyph_count()),
        (9, 2, 2)
    );
    let (bits, table) = layout.split(&data).unwrap();
    assert_eq!(table, b" \xffB\xff");
    assert_eq!(layout.bitmap(bits, 0), Some([0xff, 0xff, 0, 0].as_slice()));
    assert_eq!(layout.row(bits, 1, 1), Some([0x40, 0x80].as_slice()));
    assert!(layout.pixel(bits, 1, 1, 1));
    assert!(layout.pixel(bits, 1, 8, 1));
    assert!(!layout.pixel(bits, 0, 9, 0));
    assert_eq!(layout.row(bits, 0, 2), None);
    assert_eq!(layout.bitmap(&data, 2), None);
    assert_eq!(layout.bitmap(bits, usize::MAX), None);
    assert_eq!(layout.row(bits, 1, usize::MAX), None);
    assert_eq!(
        layout.split(data.get(..39).unwrap()),
        Err(Error::ShortBitmaps(8))
    );
}

#[test]
fn invalid_headers_fail_before_bitmap_access() {
    let header = [32, 1, 1, 16, 16, 8];
    let good = face(header, &[0; 16], &[]);
    for len in 0..32 {
        assert!(Layout::read(good.get(..len).unwrap()).is_err());
    }
    let mut bad_version = good.clone();
    *bad_version.get_mut(4).unwrap() = 1;
    assert!(Layout::read(&bad_version).is_err());
    for (field, value) in [
        (0, 31),
        (1, 0),
        (2, 0),
        (2, (1 << 20) + 1),
        (3, 15),
        (3, 17),
        (4, 0),
        (4, 65),
        (5, 0),
        (5, 65),
    ] {
        let mut bad = header;
        *bad.get_mut(field).unwrap() = value;
        assert!(Layout::read(&face(bad, &[], &[])).is_err());
    }
}

#[test]
fn mappings_borrow_glyphs_in_file_order_and_skip_sequences() {
    let data = face(
        [32, 1, 3, 1, 1, 8],
        &[0x10, 0x20, 0x40],
        b" A\xfeXY\xfeX\xffA\xef\xbf\xbd\xff\xff",
    );
    let font = Face::parse(&data).unwrap();
    assert_eq!(
        font.mappings().collect::<Vec<_>>(),
        [(' ', 0), ('A', 0), ('A', 1), ('\u{fffd}', 1)]
    );
    assert_eq!(font.fallback(), 1);
    let index = font
        .mappings()
        .find(|(scalar, _)| *scalar == 'A')
        .unwrap()
        .1;
    let (layout, glyphs) = font.bitmaps();
    assert_eq!(layout.bitmap(glyphs, index), data.get(32..33));
    assert_eq!(layout.bitmap(glyphs, font.fallback()), data.get(33..34));
    let only_space = face([32, 1, 1, 1, 1, 8], &[0], b" \xff");
    assert_eq!(Face::parse(&only_space).unwrap().fallback(), 0);
}

#[test]
fn the_whole_unicode_table_is_validated_before_exposing_mappings() {
    for table in [
        b"".as_slice(),
        b" ",
        b" \xfftail",
        b" \xffB\xff",
        b"\xff",
        b"B\xff",
        b"\xc3\xff",
        b" \xfe\xc3\xff",
        b"\xfe \xff",
    ] {
        let data = face([32, 1, 1, 1, 1, 8], &[0], table);
        assert!(Face::parse(&data).is_err(), "{table:?}");
    }
}

#[test]
fn index_uses_caller_words_for_mapped_pages_and_keeps_first_matches() {
    let data = face(
        [32, 1, 3, 1, 1, 8],
        &[0, 1, 2],
        b" AA\xffA\xc4\x80\xfeX\xff\xf4\x8f\xbf\xbf\xff",
    );
    let face = Face::parse(&data).unwrap();
    // Pages 0, 1 and 0x10ff each have one leaf.
    let words = face.index_words();
    assert_eq!(words, 0x1100 + 3 * 256);
    let mut storage = vec![u32::MAX; words + 1];
    assert!(face.index_in(&mut storage[..words - 1]).is_err());
    assert!(storage.iter().all(|word| *word == u32::MAX));
    let index = face.index_in(storage.as_mut_slice()).unwrap();
    for (scalar, glyph) in [(' ', 0), ('A', 0), ('\u{100}', 1), (char::MAX, 2)] {
        assert_eq!(index.get(scalar), Some(glyph));
    }
    for absent in ['X', '\u{ff}', '\u{101}', '\u{200}'] {
        assert_eq!(index.get(absent), None);
    }
    assert_eq!(storage.last(), Some(&u32::MAX));
}

#[test]
fn glyph_resolution_prefers_direct_then_stand_in_then_fallback() {
    for (table, expected) in [(" � ▸ ⏵", 3), (" � ▸ X", 2), (" � A X", 1), (" B A X", 0)]
    {
        let mut entries = vec![b' ', 0xff];
        for word in table.split_whitespace() {
            entries.extend_from_slice(word.as_bytes());
            entries.push(0xff);
        }
        let data = face([32, 1, 4, 1, 1, 8], &[0; 4], &entries);
        let font = Face::parse(&data).unwrap();
        let index = font.index_in(vec![0; font.index_words()]).unwrap();
        assert_eq!(index.resolve('⏵'), expected);
        assert_eq!(index.resolve(' '), 0);
    }
}

#[test]
fn fixed_cells_borrow_whole_glyphs_and_refuse_other_geometry() {
    use td_font::cell::CellFont;
    let mut glyphs = [0u8; 32];
    glyphs[16..].fill(0xa5);
    let data = face([32, 1, 2, 16, 16, 8], &glyphs, b" \xffA\xff");
    let parsed = Face::parse(&data).unwrap();
    let index = parsed.index_in(vec![0; parsed.index_words()]).unwrap();
    let bits = parsed.bitmaps().1;
    let font = CellFont::new(&index, bits).unwrap();
    assert_eq!(font.rows('A'), &[0xa5; 16]);
    assert_eq!(font.rows('Z'), &[0; 16]);
    assert_eq!(font.rows('A').as_slice().as_ptr(), bits[16..].as_ptr());
    assert!(CellFont::new(&index, &bits[..16]).is_err());
    assert!(CellFont::new(&index, &data).is_err());
    let data = face([32, 1, 2, 16, 8, 16], &glyphs, b" \xffA\xff");
    let parsed = Face::parse(&data).unwrap();
    let index = parsed.index_in(vec![0; parsed.index_words()]).unwrap();
    assert!(CellFont::new(&index, parsed.bitmaps().1).is_err());
}
