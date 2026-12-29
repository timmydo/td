//! Synthetic OpenType page faces. The normal face and PDF readers stay unchanged.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod fonts;
use td_font::{
    cff::Cff,
    prose::PageFaces,
    sfnt::{FaceBytes, Font},
};
fn shared(bytes: Vec<u8>) -> FaceBytes {
    std::sync::Arc::<[u8]>::from(bytes).into()
}
#[test]
fn a_cff_face_does_not_have_a_loca_to_size() {
    let mut bytes = fonts::cff_face(fonts::ARCH);
    let record = bytes.windows(4).position(|s| s == b"head").unwrap();
    let start = u32::from_be_bytes(bytes[record + 8..record + 12].try_into().unwrap()) as usize;
    bytes[start + 51] = 1;
    let mut page = PageFaces::default();
    page.add(shared(bytes)).unwrap();
    assert!(page.maps(0, 'A'));
}

#[test]
fn malformed_glyphs_are_refused_individually() {
    let mut out = td_font::sfnt::Outline::default();
    // A line missing a coordinate and a curve without operands.
    for broken in [&[139, 5, 14][..], &[139, 139, 21, 8, 14][..]] {
        let bytes = fonts::cff_face(broken);
        PageFaces::validate(&bytes).unwrap();
        let font = Font::page_metrics(&bytes).unwrap();
        let mut cost = 0;
        assert!(PageFaces::cff_outline(&font, 1, 0.02, &mut out, &mut cost, 100).is_err());
        assert!(cost > 0 && out.is_empty());
    }
}

#[test]
fn a_matrix_moves_the_curve_and_a_refusal_discards_it() {
    let mut bytes = fonts::cff_face(fonts::ARCH);
    // Extra Top DICT font matrix: scale by .001 and translate by
    // .01 em. The CFF is the last table and uses one-byte offsets.
    let dict = [
        30, 0xa0, 0x01, 0xff, 139, 139, 30, 0xa0, 0x01, 0xff, 30, 0xa0, 0x1f, 139, 12, 7,
    ];
    let record = bytes.windows(4).position(|s| s == b"CFF ").unwrap();
    let start = u32::from_be_bytes(bytes[record + 8..record + 12].try_into().unwrap()) as usize;
    bytes[record + 15] += dict.len() as u8;
    bytes[start + 14] += dict.len() as u8;
    bytes[start + 15] += dict.len() as u8;
    bytes.splice(start + 17..start + 17, dict);
    PageFaces::validate(&bytes).unwrap();
    let font = Font::page_metrics(&bytes).unwrap();
    let mut out = td_font::sfnt::Outline::default();
    let mut cost = 0;
    PageFaces::cff_outline(&font, 1, 0.02, &mut out, &mut cost, 11).unwrap();
    let points = out.points();
    assert_eq!((points[0].x, points[0].y), (10., 0.));
    let end = points.last().unwrap();
    assert_eq!((end.x, end.y), (510., 0.));
    assert!(cost > 11 && points.len() > 3);
    assert!(PageFaces::cff_outline(&font, 1, 0.02, &mut out, &mut 0, 10).is_err());
    assert!(out.is_empty());
    // An overlarge transformed coordinate is refused when drawn.
    bytes[start + 18..start + 20].copy_from_slice(&[0x10, 0x00]); // scale x by 1000
    let font = Font::page_metrics(&bytes).unwrap();
    assert!(PageFaces::cff_outline(&font, 1, 0.02, &mut out, &mut 0, 11).is_err());
    assert!(out.is_empty());
}

#[test]
fn cff_is_only_a_page_face() {
    let bytes = fonts::cff_face(fonts::ARCH);
    assert_eq!(Cff::parse_open_type(&bytes).unwrap().glyph_count(), 2);
    assert!(Font::parse(&bytes).is_err());
    assert!(Font::parse_program(&bytes).is_err());
    let mut set = PageFaces::default();
    assert_eq!(set.add(shared(bytes)).unwrap(), 0);
    assert!(set.maps(0, 'A'));
    assert!(!set.maps(0, 'B'));
}
#[test]
fn broken_cff_companions_never_use_a_page_slot() {
    let bytes = fonts::cff_face(fonts::ARCH);
    let mut set = PageFaces::default();
    let cut = bytes
        .windows(fonts::ARCH.len())
        .position(|w| w == fonts::ARCH)
        .unwrap();
    for end in 0..cut + fonts::ARCH.len() {
        assert!(set.add(shared(bytes[..end].to_vec())).is_err(), "{end}");
    }
    for tag in [b"CFF ", b"hhea", b"hmtx", b"head", b"cmap", b"maxp"] {
        let mut bad = bytes.clone();
        let i = bad.windows(4).position(|s| s == tag).unwrap();
        bad[i..i + 4].copy_from_slice(b"CFF2");
        assert!(set.add(shared(bad)).is_err());
    }
    let mut mismatch = bytes.clone();
    let i = bytes.windows(4).position(|s| s == b"maxp").unwrap();
    let at = u32::from_be_bytes(bytes[i + 8..i + 12].try_into().unwrap()) as usize;
    mismatch[at + 5] = 1;
    assert!(set.add(shared(mismatch)).is_err());
    assert_eq!(set.add(shared(bytes)).unwrap(), 0);
}
