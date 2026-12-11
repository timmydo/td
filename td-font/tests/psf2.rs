#![allow(clippy::unwrap_used)]

use td_font::psf2::{Error, Layout};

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
