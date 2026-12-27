//! Images to the pixels a device is given: samples at each width,
//! colour through §6.2, masks as alpha, JPEG through td-jpeg, inline
//! images, and the gaps.

use super::content::{record, Call, Recorder};
use super::*;
use crate::Missing;

/// One page whose content is `content`, with `resources`, and objects
/// from 5 on: a body alone, or a stream's dictionary and bytes.
pub(super) fn doc(
    content: &[u8],
    resources: &str,
    objects: &[(u32, &str, Option<&[u8]>)],
) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj(
            3,
            &format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] /Resources << {resources} >> /Contents 4 0 R >>"),
        )
        .stream(4, "", content);
    for &(num, dict, data) in objects {
        match data {
            Some(data) => pdf.stream(num, dict, data),
            None => pdf.obj(num, dict),
        };
    }
    pdf.table("<< /Size 40 /Root 1 0 R >>", 0);
    pdf.out
}

/// The one image drawn by `Do` of object 5 with `dict` and `data`.
fn image(
    dict: &str,
    data: &[u8],
    extra: &[(u32, &str, Option<&[u8]>)],
) -> (Option<(usize, usize, Vec<u8>)>, Missing) {
    let mut objects = vec![(5, dict, Some(data))];
    objects.extend_from_slice(extra);
    let (calls, missing) = record(&doc(b"/Im Do", "/XObject << /Im 5 0 R >>", &objects));
    let found = calls.into_iter().find_map(|c| match c {
        Call::Image(w, h, rgba, _) => Some((w, h, rgba)),
        _ => None,
    });
    (found, missing)
}

fn rgba(pixels: &[[u8; 4]]) -> Vec<u8> {
    pixels.concat()
}

const BLACK: [u8; 4] = [0, 0, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

#[test]
fn samples_of_each_width_and_their_decode() {
    let x = "/Type /XObject /Subtype /Image /ColorSpace /DeviceGray";
    for (bits, data, decode, expected) in [
        // Four pixels, row by row: dark, light, light, dark.
        (
            8,
            &b"\x00\xff\xff\x00"[..],
            "",
            [BLACK, WHITE, WHITE, BLACK],
        ),
        (1, &b"\x40\x80"[..], "", [BLACK, WHITE, WHITE, BLACK]),
        (2, &b"\x30\xc0"[..], "", [BLACK, WHITE, WHITE, BLACK]),
        (4, &b"\x0f\xf0"[..], "", [BLACK, WHITE, WHITE, BLACK]),
        (
            16,
            &b"\x00\x00\xff\xff\xff\xff\x00\x00"[..],
            "",
            [BLACK, WHITE, WHITE, BLACK],
        ),
        // Decode [1 0] inverts.
        (
            8,
            &b"\x00\xff\xff\x00"[..],
            "/Decode [1 0]",
            [WHITE, BLACK, BLACK, WHITE],
        ),
    ] {
        let dict = format!("{x} /Width 2 /Height 2 /BitsPerComponent {bits} {decode}");
        let (found, missing) = image(&dict, data, &[]);
        assert!(missing.is_none(), "{bits}: {missing:?}");
        assert_eq!(found, Some((2, 2, rgba(&expected))), "{bits} {decode}");
    }
    // Short data is padded with zeros, as readers pad it.
    let dict = format!("{x} /Width 2 /Height 2 /BitsPerComponent 8");
    let (found, _) = image(&dict, b"\xff", &[]);
    assert_eq!(found, Some((2, 2, rgba(&[WHITE, BLACK, BLACK, BLACK]))));
}

#[test]
fn colour_images_through_their_spaces() {
    let base = "/Type /XObject /Subtype /Image /Width 2 /Height 1 /BitsPerComponent 8";
    // RGB and CMYK.
    let (found, _) = image(
        &format!("{base} /ColorSpace /DeviceRGB"),
        b"\xff\x00\x00\x00\x00\xff",
        &[],
    );
    assert_eq!(
        found.unwrap().2,
        rgba(&[[255, 0, 0, 255], [0, 0, 255, 255]])
    );
    let (found, _) = image(
        &format!("{base} /ColorSpace /DeviceCMYK"),
        b"\x00\x00\x00\xff\x00\xff\xff\x00",
        &[],
    );
    assert_eq!(found.unwrap().2, rgba(&[BLACK, [255, 0, 0, 255]]));
    // Indexed by a resource-free array; its decode is the index range.
    let (found, _) = image(
        &format!("{base} /ColorSpace [/Indexed /DeviceRGB 1 <00ff00 ff00ff>]"),
        b"\x01\x00",
        &[],
    );
    assert_eq!(
        found.unwrap().2,
        rgba(&[[255, 0, 255, 255], [0, 255, 0, 255]])
    );
    // A Separation through its function: full tint is black.
    let sep =
        "[/Separation /K /DeviceGray << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>]";
    let (found, _) = image(&format!("{base} /ColorSpace {sep}"), b"\xff\x00", &[]);
    assert_eq!(found.unwrap().2, rgba(&[BLACK, WHITE]));
    // A named space from the resources.
    let (calls, missing) = record(&doc(
        b"/Im Do",
        "/XObject << /Im 5 0 R >> /ColorSpace << /CS0 [/Indexed /DeviceGray 1 <00ff>] >>",
        &[(5, &format!("{base} /ColorSpace /CS0"), Some(b"\x01\x00"))],
    ));
    assert!(missing.is_none(), "{missing:?}");
    assert!(matches!(&calls[..], [Call::Image(2, 1, rgba, _)] if *rgba == [WHITE, BLACK].concat()));
}

#[test]
fn masks_become_alpha() {
    // An image mask paints the fill colour where its bit is 0, at the
    // fill's alpha.
    let (calls, _) = record(&doc(
        b"1 0 0 rg /M gs /Im Do",
        "/XObject << /Im 5 0 R >> /ExtGState << /M << /ca 0.5 >> >>",
        &[(
            5,
            "/Type /XObject /Subtype /Image /Width 2 /Height 1 /ImageMask true",
            Some(b"\x40"),
        )],
    ));
    assert!(
        matches!(&calls[..], [Call::Image(2, 1, rgba, _)] if *rgba == [[255, 0, 0, 128], [0, 0, 0, 0]].concat()),
        "{calls:?}"
    );
    // Decode [1 0] paints the ones.
    let (found, _) = image(
        "/Type /XObject /Subtype /Image /Width 2 /Height 1 /ImageMask true /Decode [1 0]",
        b"\x40",
        &[],
    );
    assert_eq!(found.unwrap().2, rgba(&[[0, 0, 0, 0], BLACK]));
    // A soft mask of another size, sampled at its nearest pixel.
    let base = "/Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 /ColorSpace /DeviceGray";
    let (found, _) = image(
        &format!("{base} /SMask 6 0 R"),
        b"\xff\xff\xff\xff",
        &[(6, "/Type /XObject /Subtype /Image /Width 1 /Height 2 /BitsPerComponent 8 /ColorSpace /DeviceGray", Some(b"\x00\x80"))],
    );
    assert_eq!(
        found.unwrap().2,
        rgba(&[
            [255, 255, 255, 0],
            [255, 255, 255, 0],
            [255, 255, 255, 128],
            [255, 255, 255, 128]
        ])
    );
    // A stencil mask.
    let (found, _) = image(
        &format!("{base} /Mask 6 0 R"),
        b"\x00\x00\x00\x00",
        &[(
            6,
            "/Type /XObject /Subtype /Image /Width 2 /Height 2 /ImageMask true",
            Some(b"\x80\x40"),
        )],
    );
    assert_eq!(
        found.unwrap().2,
        rgba(&[[0, 0, 0, 0], BLACK, BLACK, [0, 0, 0, 0]])
    );
    // A colour key: samples within its ranges are left out.
    let (found, _) = image(&format!("{base} /Mask [0 16]"), b"\x00\x10\x11\xff", &[]);
    assert_eq!(
        found.unwrap().2,
        rgba(&[[0, 0, 0, 0], [16, 16, 16, 0], [17, 17, 17, 255], WHITE])
    );
}

/// A JPEG of `width` by `height` of one colour.
fn jpeg(width: usize, height: usize, rgb: [u8; 3]) -> Vec<u8> {
    let rows: Vec<u8> = (0..width * height).flat_map(|_| rgb).collect();
    let mut encoder = td_jpeg::Encoder::new(width, height, 95).unwrap();
    encoder.encode_rows(&rows, &td_jpeg::InOrder).unwrap();
    encoder.finish(&td_jpeg::InOrder).unwrap()
}

/// The same JPEG with an Adobe APP14 segment of `transform` after SOI.
fn with_app14(jpeg: &[u8], transform: u8) -> Vec<u8> {
    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xff, 0xee, 0, 14]);
    out.extend_from_slice(b"Adobe\0\x64\0\0\0\0");
    out.push(transform);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[test]
fn jpeg_through_td_jpeg_and_its_transform() {
    let red = jpeg(8, 8, [255, 0, 0]);
    let base = "/Type /XObject /Subtype /Image /Width 8 /Height 8 /BitsPerComponent 8 /ColorSpace /DeviceRGB /Filter /DCTDecode";
    let reddish = |px: &[u8]| px[0] > 200 && px[1] < 60 && px[2] < 60;
    let (found, missing) = image(base, &red, &[]);
    assert!(missing.is_none(), "{missing:?}");
    let (w, h, pixels) = found.unwrap();
    assert_eq!((w, h), (8, 8));
    assert!(pixels.chunks(4).all(reddish), "{:?}", &pixels[..4]);
    // /ColorTransform 0: the components as they are, red's YCbCr read as
    // RGB, more blue than red.
    let untransformed = format!("{base} /DecodeParms << /ColorTransform 0 >>");
    let (found, _) = image(&untransformed, &red, &[]);
    let pixels = found.unwrap().2;
    assert!(
        pixels.chunks(4).all(|px| px[2] > px[0]),
        "{:?}",
        &pixels[..4]
    );
    // The Adobe marker overrides /ColorTransform: transform 1 is YCbCr.
    let (found, _) = image(&untransformed, &with_app14(&red, 1), &[]);
    assert!(found.unwrap().2.chunks(4).all(reddish));
    // A JPEG whose size is not the image's, or that is not one, is a gap.
    let (found, missing) = image(&base.replace("/Width 8", "/Width 9"), &red, &[]);
    assert!(found.is_none() && missing.contains(Missing::IMAGE));
    let (found, missing) = image(base, b"not a jpeg", &[]);
    assert!(found.is_none() && missing.contains(Missing::IMAGE));
}

#[test]
fn inline_images_with_abbreviations_and_filters() {
    // An inline Indexed space and an ASCIIHex filter.
    let (calls, missing) = record(&doc(
        b"BI /W 2 /H 1 /BPC 8 /CS [/I /RGB 1 <ff0000 0000ff>] /F /AHx ID 0100> EI",
        "",
        &[],
    ));
    assert!(missing.is_none(), "{missing:?}");
    assert!(
        matches!(&calls[..], [Call::Image(2, 1, rgba, _)] if *rgba == [[0, 0, 255, 255], [255, 0, 0, 255]].concat()),
        "{calls:?}"
    );
    // An image mask, and a named space from the resources.
    let (calls, _) = record(&doc(b"0 1 0 rg BI /W 1 /H 1 /IM true ID \x00 EI", "", &[]));
    assert!(matches!(&calls[..], [Call::Image(1, 1, rgba, _)] if *rgba == [0, 255, 0, 255]));
    let (calls, _) = record(&doc(
        b"BI /W 1 /H 1 /BPC 8 /CS /Grey ID \xff EI",
        "/ColorSpace << /Grey [/CalGray << /WhitePoint [1 1 1] >>] >>",
        &[],
    ));
    assert!(matches!(&calls[..], [Call::Image(1, 1, rgba, _)] if *rgba == WHITE));
    // A dictionary that does not read is a gap, its data still read past.
    let (calls, missing) = record(&doc(b"BI /W 1 /H ] ID \x00 EI 0 0 1 1 re f", "", &[]));
    assert!(missing.contains(Missing::IMAGE));
    assert!(matches!(&calls[..], [Call::Fill(..)]));
}

#[test]
fn what_is_not_drawn_is_a_gap() {
    let base = "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray";
    for dict in [
        format!("{base} /Filter /JPXDecode"),
        format!("{base} /Filter /CCITTFaxDecode"),
        format!("{base} /Filter /JBIG2Decode"),
        base.replace("/Width 1", "/Width 0"),
        base.replace("/BitsPerComponent 8", "/BitsPerComponent 3"),
        base.replace("/DeviceGray", "/Nowhere"),
        // Too large for the page's room: a gap, not a refusal.
        base.replace("/Width 1 /Height 1", "/Width 100000 /Height 100000"),
    ] {
        let (found, missing) = image(&dict, b"\x00", &[]);
        assert!(
            found.is_none() && missing.contains(Missing::IMAGE),
            "{dict}"
        );
    }
}

#[test]
fn an_image_drawn_by_the_reference_painter() {
    // A 2x2 image over the page, row 0 at the top.
    let data = doc(
        b"q 8 0 0 8 0 0 cm /Im Do Q",
        "/XObject << /Im 5 0 R >>",
        &[(5, "/Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 /ColorSpace /DeviceRGB", Some(b"\xff\x00\x00\x00\xff\x00\x00\x00\xff\xff\xff\xff"))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut painter = super::content::Painter::new(8);
    doc.draw_page(
        &page,
        &mut painter,
        &scratch(),
        1 << 20,
        &mut effort(&cancel),
    )
    .unwrap();
    let expected = ["rrrrgggg"; 4].join("\n") + "\n" + &["bbbbwwww"; 4].join("\n");
    assert_eq!(painter.picture(), expected);
}

#[test]
fn budget_and_work_refuse_images_by_name() {
    let red = jpeg(8, 8, [255, 0, 0]);
    let jpeg_dict = "/Type /XObject /Subtype /Image /Width 8 /Height 8 /BitsPerComponent 8 /ColorSpace /DeviceRGB /Filter /DCTDecode";
    let raw = "/Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 /ColorSpace /DeviceGray /SMask 7 0 R";
    let mask = "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray";
    let data = doc(
        b"/A Do /B Do BI /W 1 /H 1 /BPC 8 /CS /G ID \x80 EI",
        "/XObject << /A 5 0 R /B 6 0 R >>",
        &[
            (5, jpeg_dict, Some(&red)),
            (6, raw, Some(b"\x00\x40\x80\xff")),
            (7, mask, Some(b"\xff")),
        ],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut work = 0;
    loop {
        let mut recorder = Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(missing) => {
                assert!(missing.is_none(), "{missing:?}");
                break;
            }
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        // Coarse: a JPEG's Huffman tables cost half a million units.
        work += 4099;
    }
    // A budget short of the page: refused by name, or a gap where the room
    // is reckoned short before the image is read; never a panic.
    let mut bytes = 1;
    loop {
        let Ok(budget) = Budget::new(bytes) else {
            bytes += 64;
            continue;
        };
        let mut recorder = Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(missing) if missing.is_none() => break,
            Ok(missing) => assert_eq!(missing, Missing::IMAGE, "at {bytes}"),
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        bytes += 64;
    }
}

#[test]
fn mutated_images_end() {
    let red = jpeg(8, 8, [255, 0, 0]);
    let mut seed = 0x1234_5678u64;
    for _ in 0..300 {
        let mut bytes = red.clone();
        for _ in 0..4 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let at = (seed % bytes.len() as u64) as usize;
            bytes[at] = (seed >> 40) as u8;
        }
        let _ = image(
            "/Type /XObject /Subtype /Image /Width 8 /Height 8 /BitsPerComponent 8 /ColorSpace /DeviceRGB /Filter /DCTDecode",
            &bytes,
            &[],
        );
    }
    let inline =
        b"BI /W 2 /H 2 /BPC 4 /CS [/I /RGB 1 <ff0000 0000ff>] /F /AHx /D [0 1] ID 0f10> EI";
    for _ in 0..2000 {
        let mut bytes = inline.to_vec();
        for _ in 0..3 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let at = (seed % bytes.len() as u64) as usize;
            let table = b"[]<>/ 0123456789EIDBW";
            bytes[at] = table[(seed >> 32) as usize % table.len()];
        }
        let _ = record(&doc(&bytes, "", &[]));
    }
}

const BASE: &str = "/Type /XObject /Subtype /Image /BitsPerComponent 8";

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

/// A JPEG fixture of td-jpeg's, read through `jpeg_dict` at its size.
fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../td-jpeg/tests/fixtures/progressive/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn jpeg_image(bytes: &[u8], space: &str) -> (Option<(usize, usize, Vec<u8>)>, Missing) {
    let head = td_jpeg::header(&UNLIMITED, bytes).unwrap();
    let dict = format!(
        "{BASE} /Width {} /Height {} /ColorSpace {space} /Filter /DCTDecode",
        head.width, head.height
    );
    image(&dict, bytes, &[])
}

#[test]
fn progressive_and_grey_jpegs_match_their_baseline_twins() {
    for (name, space) in [
        ("grey", "/DeviceGray"),
        ("420", "/DeviceRGB"),
        ("444", "/DeviceRGB"),
    ] {
        let (base, missing) = jpeg_image(&fixture(&format!("{name}-base.jpg")), space);
        assert!(missing.is_none(), "{name}: {missing:?}");
        let (progressive, _) = jpeg_image(&fixture(&format!("{name}-prog.jpg")), space);
        assert_eq!(base, progressive, "{name}");
        assert!(base.is_some());
    }
}

#[test]
fn jpeg_misdeclared_is_a_gap() {
    let red = jpeg(8, 8, [255, 0, 0]);
    let dct = "/Width 8 /Height 8 /ColorSpace /DeviceRGB /Filter /DCTDecode";
    for dict in [
        // A JPEG image mask, a JPEG not of eight bits, filters after DCT.
        String::from(
            "/Type /XObject /Subtype /Image /Width 8 /Height 8 /ImageMask true /Filter /DCTDecode",
        ),
        format!("/Type /XObject /Subtype /Image /BitsPerComponent 4 {dct}"),
        format!(
            "{BASE} /Width 8 /Height 8 /ColorSpace /DeviceRGB /Filter [/DCTDecode /FlateDecode]"
        ),
    ] {
        let (found, missing) = image(&dict, &red, &[]);
        assert!(
            found.is_none() && missing.contains(Missing::IMAGE),
            "{dict}"
        );
    }
    // An inline JPEG under /ColorTransform 0 reads untransformed.
    let mut content =
        b"BI /W 8 /H 8 /BPC 8 /CS /RGB /F /DCT /DP << /ColorTransform 0 >> ID ".to_vec();
    content.extend_from_slice(&red);
    content.extend_from_slice(b" EI");
    let (calls, _) = record(&doc(&content, "", &[]));
    assert!(
        matches!(&calls[..], [Call::Image(8, 8, rgba, _)] if rgba[2] > rgba[0]),
        "{calls:?}"
    );
}

#[test]
fn work_and_room_are_taken_before_a_jpeg_is_decoded() {
    // Too little work for its samples: refused before td-jpeg runs.
    let bytes = fixture("420-prog.jpg");
    let head = td_jpeg::header(&UNLIMITED, &bytes).unwrap();
    let dict = format!(
        "{BASE} /Width {} /Height {} /ColorSpace /DeviceRGB /Filter /DCTDecode",
        head.width, head.height
    );
    let data = doc(
        b"/Im Do",
        "/XObject << /Im 5 0 R >>",
        &[(5, &dict, Some(&bytes))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut recorder = Recorder::default();
    let little = bytes.len() as u64 + 200;
    assert_eq!(
        doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(little, &cancel)
        ),
        Err(Error::Work)
    );
    // A page's budget inside a parent with less room: the image is a gap,
    // not a refusal of the page.
    let parent = Budget::new(256 << 10).unwrap();
    let child = parent.child(64 << 20).unwrap();
    let mut recorder = Recorder::default();
    let missing = doc
        .draw_page(&page, &mut recorder, &child, 1 << 20, &mut effort(&cancel))
        .unwrap();
    assert_eq!(missing, Missing::IMAGE);
}

#[test]
fn masks_that_cannot_be_read_leave_their_image_opaque() {
    let image_dict = "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray";
    let opaque = Some((1, 1, rgba(&[WHITE])));
    for (mask_entry, mask) in [
        // Corrupt soft and stencil masks.
        ("/SMask 6 0 R", "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /Filter /FlateDecode"),
        ("/Mask 6 0 R", "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ImageMask true /Filter /FlateDecode"),
        // A soft mask that says it is an image mask, and a stencil that
        // is not one.
        ("/SMask 6 0 R", "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ImageMask true"),
        ("/Mask 6 0 R", "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray"),
    ] {
        let (found, missing) = image(&format!("{image_dict} {mask_entry}"), b"\xff", &[(6, mask, Some(b"\x00garbage"))]);
        assert_eq!(found, opaque, "{mask_entry} {mask}");
        assert!(missing.is_none());
    }
    // A soft mask is read as grey whatever it names, and is taken before
    // /Mask.
    let (found, _) = image(
        &format!("{image_dict} /SMask 6 0 R /Mask [0 255]"),
        b"\xff",
        &[(6, "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB", Some(b"\x80"))],
    );
    assert_eq!(found, Some((1, 1, rgba(&[[255, 255, 255, 128]]))));
}

#[test]
fn a_matte_is_taken_back_out() {
    // A white matte at half alpha: grey 0x80 was white blended with black
    // by half; taken back out, black.
    let (found, _) = image(
        "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /SMask 6 0 R",
        b"\x80",
        &[(6, "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /Matte [1]", Some(b"\x80"))],
    );
    let (_, _, px) = found.unwrap();
    assert!(px[0] <= 1 && px[3] == 128, "{px:?}");
}

#[test]
fn none_colorants_mark_no_image() {
    let ink = "<< /FunctionType 2 /Domain [0 1] /N 1 >>";
    // An image mask in a /None fill, and an image in a /None space.
    let (calls, missing) = record(&doc(
        b"/N cs 1 sc /Im Do",
        &format!(
            "/XObject << /Im 5 0 R >> /ColorSpace << /N [/Separation /None /DeviceGray {ink}] >>"
        ),
        &[(
            5,
            "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ImageMask true",
            Some(b"\x00"),
        )],
    ));
    assert!(
        calls.is_empty() && missing.is_none(),
        "{calls:?} {missing:?}"
    );
    let (found, missing) = image(
        &format!("{BASE} /Width 1 /Height 1 /ColorSpace [/Separation /None /DeviceGray {ink}]"),
        b"\x80",
        &[],
    );
    assert!(found.is_none() && missing.is_none());
}

#[test]
fn default_decodes_and_unaligned_rows() {
    // ICCBased's default decode is its /Range: 255 is 0.5.
    let (found, _) = image(
        &format!("{BASE} /Width 1 /Height 1 /ColorSpace [/ICCBased 6 0 R]"),
        b"\xff",
        &[(6, "/N 1 /Range [0 0.5]", Some(b"profile"))],
    );
    assert_eq!(found.unwrap().2, rgba(&[[128, 128, 128, 255]]));
    // Three 4-bit RGB pixels a row: rows of 36 bits, padded to 5 bytes.
    let (found, _) = image(
        "/Type /XObject /Subtype /Image /Width 3 /Height 2 /BitsPerComponent 4 /ColorSpace /DeviceRGB",
        b"\xf0\x00\xf0\x00\xf0\x00\x00\x00\x00\x00",
        &[],
    );
    assert_eq!(
        found.unwrap().2,
        rgba(&[
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            BLACK,
            BLACK,
            BLACK
        ])
    );
    // A decode range past binary64: 0x80 maps just past its middle, a
    // large positive grey, white once held to 0..1, never NaN.
    let huge = format!("{}.0", "9".repeat(308));
    let (found, missing) = image(
        &format!("{BASE} /Width 1 /Height 1 /ColorSpace /DeviceGray /Decode [-{huge} {huge}]"),
        b"\x80",
        &[],
    );
    assert!(
        found.map(|(_, _, px)| px) == Some(rgba(&[WHITE])),
        "{missing:?}"
    );
    // A resource space named /G is the resource's in an XObject, not the
    // inline abbreviation.
    let (calls, _) = record(&doc(
        b"/Im Do",
        "/XObject << /Im 5 0 R >> /ColorSpace << /G [/Indexed /DeviceRGB 0 <ff0000>] >>",
        &[(
            5,
            &format!("{BASE} /Width 1 /Height 1 /ColorSpace /G"),
            Some(b"\x00"),
        )],
    ));
    assert!(
        matches!(&calls[..], [Call::Image(1, 1, px, _)] if *px == [255, 0, 0, 255]),
        "{calls:?}"
    );
}

#[test]
fn inline_dictionaries_at_their_edges() {
    for (content, expected) in [
        // A filter array with its parameters, a null filter, escaped names.
        (
            &b"BI /W 1 /H 1 /BPC 8 /CS /G /F [/AHx] /DP [null] ID ff> EI"[..],
            Some(WHITE),
        ),
        (
            &b"BI /W 1 /H 1 /BPC 8 /CS /G /F null ID \xff EI"[..],
            Some(WHITE),
        ),
        (
            &b"BI /#57 1 /H 1 /BPC 8 /C#53 /G ID \xff EI"[..],
            Some(WHITE),
        ),
        // A stray value is passed over, not read as a key's.
        (&b"BI 5 /W 1 /H 1 /BPC 8 /CS /G ID \xff EI"[..], Some(WHITE)),
        // An inline Indexed over Indexed is no space.
        (
            &b"BI /W 1 /H 1 /BPC 8 /CS [/I /Ix 0 <00>] ID \x00 EI"[..],
            None,
        ),
        // A parameters dictionary with a key and no value reads nothing
        // from past its end.
        (
            &b"BI /W 1 /H 1 /BPC 8 /CS /G /F /AHx /DP << /Predictor >> ID ff> EI"[..],
            Some(WHITE),
        ),
    ] {
        let (calls, missing) = record(&doc(
            content,
            "/ColorSpace << /Ix [/Indexed /DeviceGray 0 <00>] >>",
            &[],
        ));
        match expected {
            Some(px) => assert!(
                matches!(&calls[..], [Call::Image(1, 1, rgba, _)] if *rgba == px),
                "{}: {calls:?} {missing:?}",
                String::from_utf8_lossy(content)
            ),
            None => assert!(
                missing.contains(Missing::IMAGE),
                "{}",
                String::from_utf8_lossy(content)
            ),
        }
    }
    // An inline Indexed over Lab: its bytes onto Lab's ranges, L* 100 white.
    let (calls, _) = record(&doc(
        b"BI /W 1 /H 1 /BPC 8 /CS [/I /L 0 <ff8080>] ID \x00 EI",
        "/ColorSpace << /L [/Lab << /WhitePoint [0.9642 1 0.8249] >>] >>",
        &[],
    ));
    assert!(
        matches!(&calls[..], [Call::Image(1, 1, px, _)] if px[0] > 250 && px[1] > 250 && px[2] > 250),
        "{calls:?}"
    );
    // Content that ends before ID is a gap.
    let (_, missing) = record(&doc(b"BI /W 1 /H 1", "", &[]));
    assert!(missing.contains(Missing::IMAGE));
}

#[test]
fn a_spent_allowance_of_reservations_is_the_pages_not_a_gap() {
    let data = doc(
        b"/Im Do BI /W 2 /H 1 /BPC 8 /CS /G ID \x00\xff EI",
        "/XObject << /Im 5 0 R >>",
        &[(5, "/Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 /ColorSpace /DeviceGray", Some(b"\x00\x40\x80\xff"))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    for attempts in 0..64 {
        let budget = Budget::with_reservation_limit(64 << 20, attempts).unwrap();
        let mut recorder = Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(missing) => assert!(missing.is_none(), "at {attempts}: {missing:?}"),
            Err(e) => assert_eq!(e, Error::Resources, "at {attempts}"),
        }
    }
}

#[test]
fn huffman_tables_are_paid_for_before_they_are_built() {
    // Thirty-two table definitions and no frame: a gap, but only once their
    // tables' building is paid.
    let mut bytes = vec![0xFF, 0xD8];
    for id in 0..32u8 {
        bytes.extend_from_slice(&[0xFF, 0xC4, 0, 20, id % 4]);
        let mut counts = [0u8; 16];
        counts[0] = 1;
        bytes.extend_from_slice(&counts);
        bytes.push(0);
    }
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    let dict = format!("{BASE} /Width 1 /Height 1 /ColorSpace /DeviceGray /Filter /DCTDecode");
    let data = doc(
        b"/Im Do",
        "/XObject << /Im 5 0 R >>",
        &[(5, &dict, Some(&bytes))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut recorder = Recorder::default();
    assert_eq!(
        doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(1 << 20, &cancel)
        ),
        Err(Error::Work)
    );
}

#[test]
fn inline_and_xobject_indexed_spaces_agree_on_paint() {
    // A base three ICCBased alternates above a /None Separation (inline by
    // its resource name, which only an inline image may give there): past the
    // colour depth either way, so inline and XObject draw alike.
    let ink = "<< /FunctionType 2 /Domain [0 1] /N 1 >>";
    let objects: [(u32, &str, Option<&[u8]>); 4] = [
        (
            5,
            format!("{BASE} /Width 1 /Height 1 /ColorSpace [/Indexed [/ICCBased 6 0 R] 0 <00>]")
                .leak(),
            Some(b"\x00"),
        ),
        (6, "/N 1 /Alternate [/ICCBased 7 0 R]", Some(b"p")),
        (7, "/N 1 /Alternate [/ICCBased 8 0 R]", Some(b"p")),
        (
            8,
            format!("/N 1 /Alternate [/Separation /None /DeviceGray {ink}]").leak(),
            Some(b"p"),
        ),
    ];
    let resources = "/XObject << /Im 5 0 R >> /ColorSpace << /B [/ICCBased 6 0 R] >>";
    let (xobject, _) = record(&doc(b"/Im Do", resources, &objects));
    let (inline, _) = record(&doc(
        b"BI /W 1 /H 1 /BPC 8 /CS [/I /B 0 <00>] ID \x00 EI",
        resources,
        &objects,
    ));
    assert_eq!(xobject.len(), inline.len(), "{xobject:?} {inline:?}");
}

#[test]
fn broken_images_are_not_filled_for_nothing() {
    // A JPX image of 4000 by 4000 and no data: its pixels are charged as
    // work before anything is filled, so a small allowance refuses it.
    let dict =
        format!("{BASE} /Width 4000 /Height 4000 /ColorSpace /DeviceGray /Filter /JPXDecode");
    let data = doc(
        b"/Im Do",
        "/XObject << /Im 5 0 R >>",
        &[(5, &dict, Some(b""))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut recorder = Recorder::default();
    assert_eq!(
        doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(1 << 20, &cancel)
        ),
        Err(Error::Work)
    );
}

#[test]
fn huffman_tables_in_one_segment_are_each_paid_for() {
    // Thirty-two definitions in one DHT segment, each of seventeen bytes.
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC4, 0x02, 0x22];
    for id in 0..32u8 {
        bytes.push(id % 4);
        bytes.extend_from_slice(&[0u8; 16]);
    }
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    let dict = format!("{BASE} /Width 1 /Height 1 /ColorSpace /DeviceGray /Filter /DCTDecode");
    let data = doc(
        b"/Im Do",
        "/XObject << /Im 5 0 R >>",
        &[(5, &dict, Some(&bytes))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut recorder = Recorder::default();
    assert_eq!(
        doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(1 << 20, &cancel)
        ),
        Err(Error::Work)
    );
}

/// A page with one grey image of `side` pixels a side and `data`, drawn in
/// `room` bytes with streams held to 10,000.
fn big_image(side: usize, filter: &str, data: &[u8], room: usize) -> (bool, Missing) {
    let dict = format!("{BASE} /Width {side} /Height {side} /ColorSpace /DeviceGray {filter}");
    let data = doc(
        b"/Im Do",
        "/XObject << /Im 5 0 R >>",
        &[(5, &dict, Some(data))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let budget = Budget::new(room).unwrap();
    let mut recorder = Recorder::default();
    let missing = doc
        .draw_page(&page, &mut recorder, &budget, 10_000, &mut effort(&cancel))
        .unwrap();
    let drawn = recorder
        .calls
        .iter()
        .any(|call| matches!(call, Call::Image(..)));
    (drawn, missing)
}

/// Bytes as a DEFLATE stream of stored blocks.
fn stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut parts = data.chunks(65_535).peekable();
    while let Some(part) = parts.next() {
        let len = part.len() as u16;
        out.push(u8::from(parts.peek().is_none()));
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(part);
    }
    out
}

#[test]
fn an_image_out_of_memory_is_a_gap_and_the_page_goes_on() {
    // One row of a PNG predictor as long as the data, after another filter:
    // the chain holds four buffers of the data's size, one more than the
    // room looked for before it is tried.
    let side = 256;
    let mut runs = Vec::new();
    for part in stored(&vec![0u8; side * side * 6 + 1]).chunks(128) {
        runs.push(part.len() as u8 - 1);
        runs.extend_from_slice(part);
    }
    let dict = format!(
        "/Type /XObject /Subtype /Image /BitsPerComponent 16 /ColorSpace /DeviceRGB \
         /Width {side} /Height {side} /Filter [/RunLengthDecode /FlateDecode] /DecodeParms \
         [null << /Predictor 15 /Colors 3 /BitsPerComponent 16 /Columns 1000000 >>]"
    );
    let data = doc(
        b"/Im Do 0 0 1 1 re f",
        "/XObject << /Im 5 0 R >>",
        &[(5, &dict, Some(&runs))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut outcomes = Vec::new();
    for room in (300_000..3_000_000).step_by(20_000) {
        let budget = Budget::new(room).unwrap();
        let mut recorder = Recorder::default();
        let missing = doc
            .draw_page(&page, &mut recorder, &budget, 10_000, &mut effort(&cancel))
            .unwrap_or_else(|error| panic!("{room}: {error}"));
        let drawn = recorder
            .calls
            .iter()
            .any(|call| matches!(call, Call::Image(..)));
        assert_ne!(drawn, missing.contains(Missing::IMAGE), "{room}");
        // The rectangle after it is painted either way.
        assert_eq!(recorder.calls.len(), 1 + usize::from(drawn), "{room}");
        outcomes.push(drawn);
    }
    assert!(outcomes.is_sorted(), "{outcomes:?}");
    assert!(outcomes.contains(&true) && outcomes.contains(&false));
}

/// A picture with a mask that takes all of it away, each with parameters
/// in an object of their own; the one of these that `long` names is long.
/// A long matte or colour key is a mask's that names an object of its own.
fn parameters(long: &str) -> Vec<u8> {
    let entries: String = (0..400).map(|i| format!("/K{i} {i} ")).collect();
    let part = "/Width 1 /Height 1 /ColorSpace /DeviceGray /Filter /RunLengthDecode";
    let of = |name: &str| {
        if name == long {
            entries.as_str()
        } else {
            ""
        }
    };
    let mask = match long {
        "colour key" => "/Mask [9 0 R 255]",
        _ => "/SMask 6 0 R",
    };
    let matte = match long {
        "matte" => "/Matte [9 0 R]",
        _ => of("mask"),
    };
    doc(
        b"/Im Do",
        "/XObject << /Im 5 0 R >>",
        &[
            (
                5,
                &format!("{BASE} {part} /DecodeParms 7 0 R {mask}"),
                Some(b"\x00\xff\x80"),
            ),
            (
                6,
                &format!("{BASE} {part} /DecodeParms 8 0 R {matte}"),
                Some(b"\x00\x00\x80"),
            ),
            (7, &format!("<< {} >>", of("image parameters")), None),
            (8, &format!("<< {} >>", of("mask parameters")), None),
            (9, &format!("<< {entries} >>"), None),
        ],
    )
}

#[test]
fn a_mask_out_of_memory_leaves_its_image_opaque() {
    let masked = masked_by_room("mask", &[b"DecodeParms"]);
    assert!(masked.contains(&true) && masked.contains(&false));
    for long in ["mask parameters", "matte"] {
        let masked = masked_by_room(long, &[b"DecodeParms", b"SMask"]);
        assert!(masked.contains(&true) && masked.contains(&false), "{long}");
    }
    // The key's long object is no number, so it masks nothing once it is read.
    let masked = masked_by_room("colour key", &[b"DecodeParms"]);
    assert!(!masked.contains(&true));
}

/// Whether the mask is applied, else the image drawn opaque, as the
/// document's store may grow further. It has the page, its image and what
/// `there` of it names, but not the `long` object.
fn masked_by_room(long: &str, there: &[&[u8]]) -> Vec<bool> {
    let data = parameters(long);
    let cancel = AtomicBool::new(false);
    let mut masked = Vec::new();
    for room in (0..200_000).step_by(1_000) {
        let budget = Budget::new(64 << 20).unwrap();
        let mut effort = effort(&cancel);
        let mut doc = Document::open(&data, &budget, 16 << 20, &mut effort).unwrap();
        let page = doc.page(0).unwrap();
        doc.get(page.dict, b"Contents", &mut effort).unwrap();
        let mut at = page.resources;
        for key in [&b"XObject"[..], b"Im"] {
            let dict = doc.dict(at, &mut effort).unwrap().unwrap();
            at = doc.get(dict, key, &mut effort).unwrap();
        }
        let dict = doc.dict(at, &mut effort).unwrap().unwrap();
        for key in there {
            let named = doc.get(dict, key, &mut effort).unwrap();
            assert_ne!(named, Value::NULL);
        }
        let _rest = budget
            .charge(budget.limit() - budget.used() - room)
            .unwrap();
        let mut recorder = Recorder::default();
        let missing = doc
            .draw_page(&page, &mut recorder, &scratch(), 1 << 20, &mut effort)
            .unwrap();
        assert!(missing.is_none(), "{long}, {room}: {missing:?}");
        let [Call::Image(_, _, rgba, _)] = recorder.calls.as_slice() else {
            panic!("{long}, {room}: not one image");
        };
        masked.push(rgba.as_slice() == [255, 255, 255, 0]);
        assert!(masked.last() == Some(&true) || rgba.as_slice() == [255; 4]);
    }
    assert!(masked.is_sorted(), "{long}: {masked:?}");
    masked
}

#[test]
fn the_documents_spent_allowance_stops_the_page_at_an_image_too() {
    for long in ["image parameters", "mask", "mask parameters", "matte"] {
        let data = parameters(long);
        let cancel = AtomicBool::new(false);
        let (mut stopped, mut whole) = (0, false);
        for attempts in 0..256 {
            let budget = Budget::with_reservation_limit(64 << 20, attempts).unwrap();
            let mut effort = effort(&cancel);
            let Ok(mut doc) = Document::open(&data, &budget, 16 << 20, &mut effort) else {
                continue;
            };
            let Some(page) = doc.page(0) else { continue };
            let mut recorder = Recorder::default();
            match doc.draw_page(&page, &mut recorder, &scratch(), 1 << 20, &mut effort) {
                Ok(missing) => {
                    assert!(missing.is_none(), "{long} at {attempts}: {missing:?}");
                    let [Call::Image(_, _, rgba, _)] = recorder.calls.as_slice() else {
                        panic!("{long} at {attempts}: not one image");
                    };
                    assert_eq!(rgba.as_slice(), [255, 255, 255, 0], "{long} at {attempts}");
                    whole = true;
                }
                Err(error) => {
                    assert_eq!(error, Error::Resources, "{long} at {attempts}");
                    stopped += 1;
                }
            }
        }
        assert!(whole && stopped > 0, "{long}: {stopped}");
    }
}

#[test]
fn an_image_may_hold_what_its_size_says_past_the_stream_limit() {
    const ROOM: usize = 16 << 20;
    let rows = 512 * 512;
    // A predictor's tag on each row counts, and some bytes after the last.
    let flate = |count: usize| deflate_bomb(count.div_ceil(258));
    for (filter, data) in [
        ("", vec![7u8; rows]),
        ("/Filter /FlateDecode", flate(rows)),
        (
            "/Filter /FlateDecode /DecodeParms << /Predictor 2 /Columns 512 >>",
            flate(rows),
        ),
        ("/Filter /RunLengthDecode", [129u8, 7].repeat(rows / 128)),
    ] {
        let (drawn, missing) = big_image(512, filter, &data, ROOM);
        assert!(drawn && missing.is_none(), "{filter}: {missing:?}");
        // Without room for the data the picture is a gap; the page goes on.
        let (drawn, missing) = big_image(512, filter, &data, rows * 4 + 100_000);
        assert!(!drawn && missing.contains(Missing::IMAGE), "{filter}");
    }
    // Data that goes on past the rows and their padding is a gap still.
    let most = rows + 512 + 4096;
    for (len, fits) in [(most, true), (most + 1, false)] {
        let (drawn, missing) = big_image(512, "", &vec![7u8; len], ROOM);
        assert_eq!((drawn, missing.is_none()), (fits, fits), "{len}");
    }
}
