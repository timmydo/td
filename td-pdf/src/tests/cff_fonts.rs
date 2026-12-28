//! CFF programs a font embeds (DESIGN.md §6.4): a simple font's
//! `FontFile3` `/Type1C` and OpenType, each code's glyph by the
//! document's encoding, the program's own, and its names; a CID font's
//! `/CIDFontType0C` through its charset; and the kinds drawn by the face.

use super::content::{record, Call, Source};
use super::image::doc;
use crate::Missing;

/// An INDEX, its offsets four bytes each.
fn index(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = (items.len() as u16).to_be_bytes().to_vec();
    if items.is_empty() {
        return out;
    }
    out.push(4);
    let mut offset = 1u32;
    out.extend_from_slice(&offset.to_be_bytes());
    for item in items {
        offset += item.len() as u32;
        out.extend_from_slice(&offset.to_be_bytes());
    }
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

/// A DICT integer, five bytes, so a DICT's size does not depend on it.
fn int(v: usize) -> Vec<u8> {
    let mut out = vec![29];
    out.extend_from_slice(&(v as i32).to_be_bytes());
    out
}

/// A unit square's charstring, a thousand units to the side.
fn square() -> Vec<u8> {
    let mut out = Vec::new();
    for v in [0i16, 0] {
        out.push(28);
        out.extend_from_slice(&v.to_be_bytes());
    }
    out.push(21);
    for (dx, dy) in [(1000i16, 0i16), (0, 1000), (-1000, 0)] {
        for v in [dx, dy] {
            out.push(28);
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.push(5);
    }
    out.push(14);
    out
}

/// A name-keyed CFF program of glyph 0 and squares named by `sids`
/// (glyph 1 on), its own `strings`, and a custom `encoding` or none
/// (StandardEncoding).
fn name_keyed(sids: &[u16], strings: &[&[u8]], encoding: Option<&[u8]>) -> Vec<u8> {
    name_keyed_with(sids, strings, encoding, None)
}

/// `name_keyed`, its Top DICT naming the charset `predefined`
/// where given in place of its own table.
fn name_keyed_with(
    sids: &[u16],
    strings: &[&[u8]],
    encoding: Option<&[u8]>,
    predefined: Option<usize>,
) -> Vec<u8> {
    let glyphs: Vec<Vec<u8>> = core::iter::once(vec![14])
        .chain(sids.iter().map(|_| square()))
        .collect();
    let mut charset = vec![0];
    for sid in sids {
        charset.extend_from_slice(&sid.to_be_bytes());
    }
    let strings: Vec<Vec<u8>> = strings.iter().map(|s| s.to_vec()).collect();
    // Laid out twice: the second pass writes the places the first found.
    let mut at = [0usize; 4];
    let mut out = Vec::new();
    for _ in 0..2 {
        let mut top = int(at[0]);
        top.push(17);
        top.extend(int(0));
        top.extend(int(at[1]));
        top.push(18);
        top.extend(int(predefined.unwrap_or(at[2])));
        top.push(15);
        if encoding.is_some() {
            top.extend(int(at[3]));
            top.push(16);
        }
        out = vec![1, 0, 4, 4];
        out.extend(index(&[b"F".to_vec()]));
        out.extend(index(&[top]));
        out.extend(index(&strings));
        out.extend(index(&[]));
        at[0] = out.len();
        out.extend(index(&glyphs));
        at[2] = out.len();
        out.extend_from_slice(&charset);
        at[3] = out.len();
        out.extend_from_slice(encoding.unwrap_or(&[]));
        at[1] = out.len();
    }
    out
}

/// A CID-keyed CFF program of glyph 0 and squares for `cids` (glyph 1
/// on), under one Font DICT.
fn cid_keyed(cids: &[u16]) -> Vec<u8> {
    let count = cids.len() + 1;
    let glyphs: Vec<Vec<u8>> = core::iter::once(vec![14])
        .chain(cids.iter().map(|_| square()))
        .collect();
    let mut at = [0usize; 4];
    let mut out = Vec::new();
    for _ in 0..2 {
        let mut top = [int(0), int(0), int(0)].concat();
        top.extend_from_slice(&[12, 30]);
        top.extend(int(at[0]));
        top.push(17);
        top.extend(int(at[1]));
        top.push(15);
        top.extend(int(at[2]));
        top.extend_from_slice(&[12, 36]);
        top.extend(int(at[3]));
        top.extend_from_slice(&[12, 37]);
        out = vec![1, 0, 4, 4];
        out.extend(index(&[b"F".to_vec()]));
        out.extend(index(&[top]));
        out.extend(index(&[]));
        out.extend(index(&[]));
        at[0] = out.len();
        out.extend(index(&glyphs));
        at[1] = out.len();
        out.push(0);
        for cid in cids {
            out.extend_from_slice(&cid.to_be_bytes());
        }
        at[2] = out.len();
        let mut fd = int(0);
        fd.extend(int(0));
        fd.push(18);
        out.extend(index(&[fd]));
        at[3] = out.len();
        out.push(0);
        out.extend(core::iter::repeat_n(0u8, count));
    }
    out
}

/// `cff` as an OpenType program's `CFF ` table.
fn open_type(cff: &[u8]) -> Vec<u8> {
    let mut out = b"OTTO".to_vec();
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&[0; 6]);
    out.extend_from_slice(b"CFF ");
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&28u32.to_be_bytes());
    out.extend_from_slice(&(cff.len() as u32).to_be_bytes());
    out.extend_from_slice(cff);
    out
}

/// Each glyph `content` shows in a simple font of `program`, embedded as
/// `FontFile3` of `subtype`, with the font's `encoding` entry, and what
/// the page met and did not draw.
fn simple(program: &[u8], subtype: &str, encoding: &str, content: &str) -> (Vec<Source>, Missing) {
    let (calls, missing) = simple_calls(program, subtype, encoding, content);
    (sources(&calls), missing)
}

/// What `simple` shows, as calls.
fn simple_calls(
    program: &[u8],
    subtype: &str,
    encoding: &str,
    content: &str,
) -> (Vec<Call>, Missing) {
    let font = format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Minion /FirstChar 0 \
         /LastChar 255 /Widths [] {encoding} /FontDescriptor 6 0 R >>"
    );
    let descriptor = "<< /Type /FontDescriptor /Flags 32 /FontFile3 7 0 R >>";
    let file = format!("/Subtype /{subtype}");
    let data = doc(
        content.as_bytes(),
        "/Font << /F1 5 0 R >>",
        &[
            (5, &font, None),
            (6, descriptor, None),
            (7, &file, Some(program)),
        ],
    );
    record(&data)
}

fn sources(calls: &[Call]) -> Vec<Source> {
    calls
        .iter()
        .filter_map(|c| match c {
            Call::Glyph(shown) => Some(shown.source.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_type1c_programs_glyphs_are_found_by_the_encodings_names() {
    // Glyph 1 is "A" (SID 34), glyph 2 "B" (35), glyph 3 its own "A.alt".
    let program = name_keyed(&[34, 35, 391], &[b"A.alt"], None);
    let (shown, missing) = simple(
        &program,
        "Type1C",
        "/Encoding << /Differences [67 /A.alt] >>",
        "BT /F1 10 Tf (ABCD) Tj ET",
    );
    // D has no glyph: .notdef.
    assert_eq!(
        shown,
        [
            Source::Cff(1),
            Source::Cff(2),
            Source::Cff(3),
            Source::Cff(0)
        ]
    );
    assert_eq!(missing, Missing::NONE);
}

#[test]
fn with_no_encoding_named_the_programs_own_maps_the_codes() {
    // A custom encoding: code 0x41 is glyph 2, 0x42 glyph 1.
    let program = name_keyed(&[34, 35], &[], Some(&[0, 2, 0x42, 0x41]));
    let (shown, missing) = simple(&program, "Type1C", "", "BT /F1 10 Tf (AB) Tj ET");
    assert_eq!(shown, [Source::Cff(2), Source::Cff(1)]);
    assert_eq!(missing, Missing::NONE);
    // A code /Differences names takes that name instead.
    let (shown, _) = simple(
        &program,
        "Type1C",
        "/Encoding << /Differences [65 /A] >>",
        "BT /F1 10 Tf (AB) Tj ET",
    );
    assert_eq!(shown, [Source::Cff(1), Source::Cff(1)]);
    // StandardEncoding, the program's by default: by its names.
    let standard = name_keyed(&[34, 35], &[], None);
    let (shown, _) = simple(&standard, "Type1C", "", "BT /F1 10 Tf (BA) Tj ET");
    assert_eq!(shown, [Source::Cff(2), Source::Cff(1)]);
}

#[test]
fn an_open_type_programs_cff_is_drawn() {
    let program = open_type(&name_keyed(&[34], &[], None));
    let (shown, missing) = simple(
        &program,
        "OpenType",
        "/Encoding /WinAnsiEncoding",
        "BT /F1 10 Tf (A) Tj ET",
    );
    assert_eq!(shown, [Source::Cff(1)]);
    assert_eq!(missing, Missing::NONE);
}

#[test]
fn programs_this_reader_does_not_draw_are_the_faces() {
    // A CID-keyed program in a simple font, another FontFile3 subtype,
    // and bytes that do not read: each drawn by the face, approximately.
    let cid = cid_keyed(&[1]);
    let square = name_keyed(&[34], &[], None);
    for (program, subtype) in [
        (&cid[..], "Type1C"),
        (&square[..], "CIDFontType0C"),
        (&square[..], "Type1"),
        (&b"not a font"[..], "Type1C"),
    ] {
        let (shown, missing) = simple(program, subtype, "", "BT /F1 10 Tf (A) Tj ET");
        assert!(
            matches!(shown.as_slice(), [Source::Face(..)]),
            "{subtype}: {shown:?}"
        );
        assert_eq!(missing, Missing::TEXT, "{subtype}");
    }
}

#[test]
fn a_cid_fonts_cff_draws_each_cid_through_its_charset() {
    let program = cid_keyed(&[500, 7]);
    let font = "<< /Type /Font /Subtype /Type0 /BaseFont /F /Encoding /Identity-H \
                /DescendantFonts [8 0 R] >>";
    let cid_font = "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /F \
                    /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
                    /FontDescriptor 6 0 R >>";
    let descriptor = "<< /Type /FontDescriptor /Flags 4 /FontFile3 7 0 R >>";
    let data = doc(
        b"BT /F1 10 Tf <01F4 0007 0008> Tj ET",
        "/Font << /F1 5 0 R >>",
        &[
            (5, font, None),
            (6, descriptor, None),
            (7, "/Subtype /CIDFontType0C", Some(&program)),
            (8, cid_font, None),
        ],
    );
    let (calls, missing) = record(&data);
    // CID 8 is in no glyph: .notdef.
    assert_eq!(
        sources(&calls),
        [Source::Cff(1), Source::Cff(2), Source::Cff(0)]
    );
    assert_eq!(missing, Missing::NONE);
}

#[test]
fn a_custom_encoded_codes_text_is_its_glyphs_name() {
    // Code 0x42 is glyph 1, "A"; 0x41 glyph 2, "B"; 0x43 none.
    let program = name_keyed(&[34, 35], &[], Some(&[0, 2, 0x42, 0x41]));
    let (calls, _) = simple_calls(&program, "Type1C", "", "BT /F1 10 Tf (ABC) Tj ET");
    assert_eq!(
        sources(&calls),
        [Source::Cff(2), Source::Cff(1), Source::Cff(0)]
    );
    let texts: Vec<String> = calls
        .iter()
        .filter_map(|c| match c {
            Call::Glyph(shown) => Some(shown.text.clone()),
            _ => None,
        })
        .collect();
    // Each the glyph drawn, not StandardEncoding's name for the code; a
    // code the encoding leaves out .notdef, with no text.
    assert_eq!(texts, ["B", "A", ""]);
}

#[test]
fn a_program_whose_charset_names_nothing_is_the_faces() {
    // The predefined Expert and ExpertSubset charsets.
    for charset in [1, 2] {
        let program = name_keyed_with(&[34], &[], None, Some(charset));
        let (shown, missing) = simple(&program, "Type1C", "", "BT /F1 10 Tf (A) Tj ET");
        assert!(
            matches!(shown.as_slice(), [Source::Face(..)]),
            "{charset}: {shown:?}"
        );
        assert_eq!(missing, Missing::TEXT);
    }
}

#[test]
fn a_font_no_encoding_here_maps_is_the_faces_unless_differences_name_it() {
    // Its own encoding does not read (format 2), and no /Encoding.
    let program = name_keyed(&[34], &[], Some(&[2, 0]));
    let (shown, missing) = simple(&program, "Type1C", "", "BT /F1 10 Tf (A) Tj ET");
    assert!(matches!(shown.as_slice(), [Source::Face(..)]), "{shown:?}");
    assert_eq!(missing, Missing::TEXT);
    // With /Differences it is drawn, approximately.
    let (shown, missing) = simple(
        &program,
        "Type1C",
        "/Encoding << /Differences [65 /A] >>",
        "BT /F1 10 Tf (A) Tj ET",
    );
    assert_eq!(shown, [Source::Cff(1)]);
    assert_eq!(missing, Missing::TEXT);
    // A named base encoding this reader does not have.
    let standard = name_keyed(&[34], &[], None);
    let (shown, missing) = simple(
        &standard,
        "Type1C",
        "/Encoding /MacExpertEncoding",
        "BT /F1 10 Tf (A) Tj ET",
    );
    assert!(matches!(shown.as_slice(), [Source::Face(..)]), "{shown:?}");
    assert_eq!(missing, Missing::TEXT);
}

#[test]
fn a_name_keyed_cff_in_a_cid_font_draws_each_cid_at_its_glyph() {
    let program = name_keyed(&[34, 35], &[], None);
    let font = "<< /Type /Font /Subtype /Type0 /BaseFont /F /Encoding /Identity-H \
                /DescendantFonts [8 0 R] >>";
    let cid_font = "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /F \
                    /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
                    /FontDescriptor 6 0 R >>";
    let descriptor = "<< /Type /FontDescriptor /Flags 4 /FontFile3 7 0 R >>";
    let data = doc(
        b"BT /F1 10 Tf <0001 0002 0005> Tj ET",
        "/Font << /F1 5 0 R >>",
        &[
            (5, font, None),
            (6, descriptor, None),
            (7, "/Subtype /CIDFontType0C", Some(&program)),
            (8, cid_font, None),
        ],
    );
    let (calls, _) = record(&data);
    // CID 5 is past its three glyphs: .notdef.
    assert_eq!(
        sources(&calls),
        [Source::Cff(1), Source::Cff(2), Source::Cff(0)]
    );
}

fn type1(custom: bool, recursive: bool, hex: bool) -> (Vec<u8>, usize, usize) {
    fn encode(bytes: &[u8], mut state: u16) -> Vec<u8> {
        [1, 2, 3, 4]
            .into_iter()
            .chain(bytes.iter().copied())
            .map(|b| {
                let c = b ^ ((state >> 8) as u8);
                state = state
                    .wrapping_add(u16::from(c))
                    .wrapping_mul(52845)
                    .wrapping_add(22719);
                c
            })
            .collect()
    }
    let encoding = if custom {
        "256 array dup 66 /A put readonly"
    } else {
        "StandardEncoding"
    };
    let mut header=format!("%!FontType1\n/FontMatrix [0.001 0 0 .001 0 0] def\n/Encoding {encoding} def\ncurrentfile eexec\n").into_bytes();
    let first = header.len() - 1;
    // Ten unit sidebearing, one call of a subroutine drawing a square.
    let glyph = encode(&[149, 248, 136, 13, 139, 139, 21, 139, 10, 9, 14], 4330);
    let sub = if recursive {
        encode(&[139, 10, 11], 4330)
    } else {
        encode(&[239, 6, 239, 7, 39, 6, 11], 4330)
    };
    let mut body = format!(
        "/Private 4 dict dup begin /Subrs 1 array dup 0 {} RD ",
        sub.len()
    )
    .into_bytes();
    body.extend(sub);
    body.extend(
        format!(
            " NP ND /OtherSubrs 4 array dup 0 {{ }} put def 2 index /CharStrings 1 dict dup begin /A {} RD ",
            glyph.len()
        )
        .bytes(),
    );
    body.extend(glyph);
    body.extend(b" ND end end\n");
    let encoded = encode(&body, 55665);
    if hex {
        for b in encoded {
            header.extend(format!("{b:02x}").bytes());
        }
    } else {
        header.extend(encoded)
    }
    let second = header.len() - first;
    (header, first, second)
}

#[test]
fn embedded_type1_outlines_and_encoding() {
    use td_font::cff::{Cff, Sink};
    struct Points(Vec<(f32, f32)>);
    impl Sink for Points {
        fn move_to(&mut self, x: f32, y: f32) -> bool {
            self.0.push((x, y));
            true
        }
        fn line_to(&mut self, x: f32, y: f32) -> bool {
            self.move_to(x, y)
        }
        fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) -> bool {
            false
        }
        fn close(&mut self) -> bool {
            true
        }
    }
    let cancel = super::AtomicBool::new(false);
    let mut effort = super::effort(&cancel);
    let budget = super::scratch();
    for (custom, hex) in [(false, false), (true, true)] {
        let (bytes, first, second) = type1(custom, false, hex);
        let decoded =
            crate::type1::convert(&bytes, first as i64, second as i64, &budget, &mut effort)
                .unwrap()
                .unwrap();
        let font = Cff::parse(decoded.bytes()).unwrap();
        assert_eq!(font.glyph_by_name(b"A"), Some(1));
        let mut points = Points(vec![]);
        font.outline(1, &mut points).unwrap();
        assert_eq!(points.0, [(10., 0.), (110., 0.), (110., 100.), (10., 100.)]);
        let text = if custom {
            b"BT /F1 10 Tf (B) Tj ET"
        } else {
            b"BT /F1 10 Tf (A) Tj ET"
        };
        let file = format!("/Length1 {first} /Length2 {second} /Length3 0");
        let data=doc(text,"/Font << /F1 5 0 R >>",&[
          (5,"<< /Type /Font /Subtype /Type1 /BaseFont /X /FirstChar 65 /LastChar 66 /Widths [500 500] /FontDescriptor 6 0 R >>",None),
          (6,"<< /Type /FontDescriptor /Flags 32 /FontFile 7 0 R >>",None),
          (7,&file,Some(&bytes)),
        ]);
        let (calls, missing) = record(&data);
        assert_eq!(sources(&calls), [Source::Cff(1)]);
        assert_eq!(missing, Missing::NONE);
    }
}

#[test]
fn type1_limits_subroutines_and_lengths() {
    let cancel = super::AtomicBool::new(false);
    let mut effort = super::effort(&cancel);
    let budget = super::scratch();
    let (bytes, first, second) = type1(false, true, false);
    for n in [0, second, second + 1] {
        assert!(
            crate::type1::convert(&bytes, first as i64, n as i64, &budget, &mut effort).is_err()
        );
    }
}

#[test]
fn type1_custom_encodings_cover_all_codes_and_reject_unknown_programs() {
    let cancel = super::AtomicBool::new(false);
    let mut effort = super::effort(&cancel);
    let budget = super::scratch();
    let (bytes, first, second) = type1(false, false, true);
    let mappings = (0..=255)
        .map(|i| format!(" dup {i} /A put"))
        .collect::<String>();
    let header = String::from_utf8(bytes[..first].to_vec()).unwrap();
    for (encoding, accept) in [
        ("ISOLatin1Encoding", false),
        ("256 array", false),
        ("[/A /B]", false),
        (&format!("256 array{mappings}"), true),
    ] {
        let mut file = header.replace("StandardEncoding", encoding).into_bytes();
        let n = file.len();
        file.extend(&bytes[first..]);
        let result = crate::type1::convert(&file, n as i64, second as i64, &budget, &mut effort);
        if accept {
            let decoded = result.unwrap().unwrap();
            let font = td_font::cff::Cff::parse(decoded.bytes()).unwrap();
            for i in 0..=255 {
                assert_eq!(font.encoded_glyph(i), Some(1));
            }
        } else {
            assert!(result.is_err());
        }
    }
}
