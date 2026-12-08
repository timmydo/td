//! Simple fonts shown (DESIGN.md §6.4): each code's glyph, text and
//! advance, through the encodings, `/ToUnicode`, an embedded TrueType
//! program's maps or a substitute face, placed by the text state.

use super::content::{page, record, Call, Shown, Source};
use super::image::doc;
use super::{effort, open, scratch};
use crate::{Effort, Error};
use core::sync::atomic::AtomicBool;
use td_alloc::Budget;

use crate::text::{name_in, unicode_of, Encoding, ASCII, LATIN1_UPPER, MAC_ROMAN_UPPER};
use crate::text::{STANDARD_UPPER, WIN_ANSI_CONTROL};
use crate::{Face, Matrix, Missing, Rgba};

fn glyphs(calls: &[Call]) -> Vec<Shown> {
    calls
        .iter()
        .filter_map(|c| match c {
            Call::Glyph(shown) => Some(shown.clone()),
            _ => None,
        })
        .collect()
}

/// The em matrix of an unscaled glyph of `size` at (x, y).
fn at(x: f64, y: f64, size: f64) -> Matrix {
    Matrix {
        a: size,
        b: 0.0,
        c: 0.0,
        d: size,
        e: x,
        f: y,
    }
}

/// Each glyph's text, its x and y, and its size along x.
fn placed(shown: &[Shown]) -> Vec<(String, f64, f64, f64)> {
    shown
        .iter()
        .map(|s| (s.text.clone(), s.em.e, s.em.f, s.em.a))
        .collect()
}

/// Shows `content` with `/F1` the font dictionary `font`.
fn show(font: &str, content: &str) -> (Vec<Shown>, Missing) {
    let resources = format!("/Font << /F1 {font} >>");
    let data = page(100, content.as_bytes(), &resources, &[]);
    let (calls, missing) = record(&data);
    (glyphs(&calls), missing)
}

const HELVETICA: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";

fn texts(shown: &[Shown]) -> String {
    shown.iter().map(|s| s.text.as_str()).collect()
}

#[test]
fn an_unembedded_font_is_drawn_by_a_face_at_its_advances() {
    let (shown, missing) = show(HELVETICA, "BT /F1 10 Tf 1 0 0 1 20 30 Tm (Hi H) Tj ET");
    assert_eq!(missing, Missing::NONE);
    assert_eq!(shown.len(), 4);
    assert_eq!(shown[0].source, Source::Face(Face::Sans, Some('H')));
    assert_eq!(shown[0].em, at(20.0, 30.0, 10.0));
    assert_eq!(
        shown[0].fill,
        Some(Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0
        })
    );
    assert_eq!(shown[0].stroke, None);
    // Half an em for each letter, a quarter for the space.
    let xs: Vec<f64> = shown.iter().map(|s| s.em.e).collect();
    assert_eq!(xs, [20.0, 25.0, 30.0, 32.5]);
    assert_eq!(texts(&shown), "Hi H");
    // The face follows the name and the flags.
    for (font, face) in [
        ("/BaseFont /Times-Roman", Face::Serif),
        ("/BaseFont /ABCDEF+Courier-Bold", Face::Mono),
        (
            "/BaseFont /Unknown /FontDescriptor << /Flags 2 >>",
            Face::Serif,
        ),
        (
            "/BaseFont /Unknown /FontDescriptor << /Flags 1 >>",
            Face::Mono,
        ),
        ("/BaseFont /Arial", Face::Sans),
    ] {
        let dict = format!("<< /Type /Font /Subtype /Type1 {font} >>");
        let (shown, _) = show(&dict, "BT /F1 1 Tf (A) Tj ET");
        assert_eq!(shown[0].source, Source::Face(face, Some('A')), "{font}");
    }
}

#[test]
fn widths_spacing_scaling_and_adjustments_place_each_glyph() {
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 65 \
                /Widths [600 400] /Encoding /WinAnsiEncoding >>";
    let (shown, missing) = show(
        font,
        "BT /F1 10 Tf 2 Tc 50 Tz [(A) -500 (B)] TJ 3 Tw (A A) Tj 4 Ts (B) Tj ET",
    );
    assert_eq!(missing, Missing::NONE);
    // A at 0, by (6 + 2) / 2; back 2.5 for the adjustment; B by (4 + 2)
    // / 2; A again; the space, of no width, by (0 + 2 + 3) / 2; A; then
    // B raised by the rise.
    assert_eq!(
        placed(&shown),
        [
            ("A".to_string(), 0.0, 0.0, 5.0),
            ("B".to_string(), 6.5, 0.0, 5.0),
            ("A".to_string(), 9.5, 0.0, 5.0),
            (" ".to_string(), 13.5, 0.0, 5.0),
            ("A".to_string(), 16.0, 0.0, 5.0),
            ("B".to_string(), 20.0, 4.0, 5.0),
        ]
    );
}

#[test]
fn the_line_operators_move_by_the_leading() {
    let (shown, _) = show(
        HELVETICA,
        "BT /F1 10 Tf 5 40 Td (A) Tj 0 -12 TD (B) Tj T* (C) Tj (D) ' 1 2 (EE) \" ET",
    );
    assert_eq!(
        placed(&shown),
        [
            ("A".to_string(), 5.0, 40.0, 10.0),
            ("B".to_string(), 5.0, 28.0, 10.0),
            ("C".to_string(), 5.0, 16.0, 10.0),
            ("D".to_string(), 5.0, 4.0, 10.0),
            // `"` sets the word and character spacing first.
            ("E".to_string(), 5.0, -8.0, 10.0),
            ("E".to_string(), 12.0, -8.0, 10.0),
        ]
    );
    // BT resets the text matrix; a saved state keeps the text state but
    // not the matrix.
    let (shown, _) = show(
        HELVETICA,
        "BT /F1 10 Tf 50 50 Td ET BT q /F1 20 Tf 5 Tc Q (AA) Tj ET",
    );
    assert_eq!(
        placed(&shown),
        [
            ("A".to_string(), 0.0, 0.0, 10.0),
            ("A".to_string(), 5.0, 0.0, 10.0),
        ]
    );
}

#[test]
fn the_current_transform_and_the_graphics_state_font_reach_the_glyph() {
    let resources = "/Font << /F1 5 0 R >> /ExtGState << /G << /Font [5 0 R 12] >> >>";
    let data = page(
        100,
        b"2 0 0 2 0 0 cm BT /G gs (A) Tj ET",
        resources,
        &[(5, HELVETICA)],
    );
    let (calls, missing) = record(&data);
    let shown = glyphs(&calls);
    assert_eq!(missing, Missing::NONE);
    assert_eq!(shown[0].em, at(0.0, 0.0, 12.0));
    assert_eq!(shown[0].ctm, at(0.0, 0.0, 2.0));
}

#[test]
fn the_latin_encodings_and_differences_name_each_code() {
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << \
                /BaseEncoding /WinAnsiEncoding /Differences [65 /Euro /uni00E9 67 /quoteright \
                /u1F600 /ff.alt /bogus] >> >>";
    let (shown, missing) = show(font, "BT /F1 10 Tf <414243444546478096C5AD> Tj ET");
    assert_eq!(missing, Missing::NONE);
    // ff.alt is ff's variant, which this reader does not name; bogus is
    // nothing.
    assert_eq!(texts(&shown), "€é’😀G€–Å-");
    assert_eq!((shown[4].text.as_str(), shown[5].text.as_str()), ("", ""));
    assert_eq!(shown[5].source, Source::Face(Face::Sans, None));
    let mac = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /MacRomanEncoding >>";
    let (shown, _) = show(mac, "BT /F1 10 Tf <8A27A5DE> Tj ET");
    assert_eq!(texts(&shown), "ä'•ﬁ");
    // No encoding: StandardEncoding, its quotes curly.
    let (shown, _) = show(HELVETICA, "BT /F1 10 Tf <276041AE> Tj ET");
    assert_eq!(texts(&shown), "’‘Aﬁ");
}

#[test]
fn the_encoding_tables_are_whole() {
    assert_eq!(ASCII.len(), 95);
    assert_eq!(STANDARD_UPPER.len(), 128);
    assert_eq!(WIN_ANSI_CONTROL.len(), 32);
    assert_eq!(LATIN1_UPPER.len(), 96);
    assert_eq!(MAC_ROMAN_UPPER.len(), 128);
    // Every name an encoding gives has its character.
    for encoding in [Encoding::Standard, Encoding::WinAnsi, Encoding::MacRoman] {
        for code in 0..256 {
            let name = name_in(encoding, code);
            assert!(
                name.is_empty() || unicode_of(name.as_bytes()).is_some(),
                "{name}"
            );
        }
    }
    // Spot checks against ISO 32000-2 Annex D.
    assert_eq!(name_in(Encoding::Standard, 0xE1), "AE");
    assert_eq!(name_in(Encoding::Standard, 0xFB), "germandbls");
    assert_eq!(name_in(Encoding::WinAnsi, 0x9F), "Ydieresis");
    assert_eq!(name_in(Encoding::WinAnsi, 0xFF), "ydieresis");
    assert_eq!(name_in(Encoding::MacRoman, 0xF0), "");
    assert_eq!(name_in(Encoding::MacRoman, 0xFF), "caron");
    assert_eq!(name_in(Encoding::MacRoman, 0x7E), "asciitilde");
    assert_eq!(name_in(Encoding::WinAnsi, 0x10), "");
}

#[test]
fn to_unicode_says_each_codes_text() {
    let cmap = "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
                1 begincodespacerange <00> <FF> endcodespacerange \
                2 beginbfchar <41> <0066006C> <42> <D83DDE00> endbfchar \
                4 beginbfrange <61> <63> <0410> <0100> <0101> <0041> <78> <79> [<0058> <0059>] \
                <7A> <7A> <005A> endbfrange endcmap end end";
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 5 0 R >>";
    let resources = format!("/Font << /F1 {font} >>");
    let stream = format!("stream:|{cmap}");
    let data = page(
        100,
        b"BT /F1 10 Tf (ABabcdxyz) Tj ET",
        &resources,
        &[(5, &stream)],
    );
    let (calls, missing) = record(&data);
    let shown = glyphs(&calls);
    assert_eq!(missing, Missing::NONE);
    let each: Vec<&str> = shown.iter().map(|s| s.text.as_str()).collect();
    // A range of wider codes is passed over, the ranges after it read.
    assert_eq!(each, ["fl", "😀", "А", "Б", "В", "d", "X", "Y", "Z"]);
    // The face draws the encoding's character, not the text.
    assert_eq!(shown[0].source, Source::Face(Face::Sans, Some('A')));
}

fn u16be(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn u32be(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// A TrueType program of `glyphs` empty glyphs with the given tables,
/// as td-font's tests build one.
fn program(glyphs: u16, extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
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
    tables.sort_by_key(|(tag, _)| **tag);
    let mut out = Vec::new();
    u32be(&mut out, 0x0001_0000);
    u16be(&mut out, tables.len() as u16);
    out.extend_from_slice(&[0; 6]);
    let mut body = Vec::new();
    for (tag, table) in &tables {
        out.extend_from_slice(*tag);
        u32be(&mut out, 0);
        u32be(&mut out, (12 + 16 * tables.len() + body.len()) as u32);
        u32be(&mut out, table.len() as u32);
        body.extend_from_slice(table);
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }
    out.extend_from_slice(&body);
    out
}

/// A `cmap` of `(platform, encoding, subtable)`s.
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

/// Format 0: one-byte codes to glyph ids.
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

/// Format 4: `start..=end` to glyphs from `first`.
fn format4(start: u16, end: u16, first: u16) -> Vec<u8> {
    let mut out = Vec::new();
    u16be(&mut out, 4);
    u16be(&mut out, 32);
    u16be(&mut out, 0);
    u16be(&mut out, 4);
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

/// Shows `content` in an embedded TrueType font of `program`, with the
/// descriptor's `flags` and the font's `encoding` entry.
fn embedded(program: &[u8], flags: u32, encoding: &str, content: &str) -> (Vec<Shown>, Missing) {
    let font = format!(
        "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Arial /FirstChar 0 \
         /LastChar 0 /Widths [0] {encoding} /FontDescriptor 6 0 R >>"
    );
    let descriptor = format!("<< /Type /FontDescriptor /Flags {flags} /FontFile2 7 0 R >>");
    let length = format!("<< /Length1 {} >>", program.len());
    let data = doc(
        content.as_bytes(),
        "/Font << /F1 5 0 R >>",
        &[
            (5, &font, None),
            (6, &descriptor, None),
            (7, &length, Some(program)),
        ],
    );
    let (calls, missing) = record(&data);
    (glyphs(&calls), missing)
}

fn ids(shown: &[Shown]) -> Vec<u16> {
    shown
        .iter()
        .map(|s| match s.source {
            Source::TrueType(id) | Source::Cff(id) => id,
            Source::Face(..) | Source::Played => panic!("{s:?} not drawn by a program"),
        })
        .collect()
}

#[test]
fn an_embedded_truetype_program_draws_through_its_maps() {
    let font = program(
        16,
        &[(
            b"cmap",
            cmap(&[
                (1, 0, format0(&[(0x80, 7), (0x41, 9)])),
                (3, 0, format4(0xF041, 0xF042, 5)),
                (3, 1, format4(0x41, 0x42, 1)),
            ]),
        )],
    );
    // With an encoding, by each code's Unicode through (3,1); Ä has
    // none there and is found through (1,0) by its Mac Roman code.
    let (shown, missing) = embedded(
        &font,
        32,
        "/Encoding /WinAnsiEncoding",
        "BT /F1 10 Tf (AB\\304) Tj ET",
    );
    assert_eq!(missing, Missing::NONE);
    assert_eq!(ids(&shown), [1, 2, 7]);
    assert_eq!(texts(&shown), "ABÄ");
    // Symbolic, by the code through (3,0) at 0xF000 on.
    let (shown, _) = embedded(&font, 4, "", "BT /F1 10 Tf (AB) Tj ET");
    assert_eq!(ids(&shown), [5, 6]);
    // A program that does not read is drawn by the face, approximately.
    let (shown, missing) = embedded(b"not a font", 32, "", "BT /F1 10 Tf (A) Tj ET");
    assert_eq!(shown[0].source, Source::Face(Face::Sans, Some('A')));
    assert_eq!(missing, Missing::TEXT);
}

#[test]
fn render_modes_fill_stroke_and_hide() {
    let (shown, missing) = show(
        HELVETICA,
        "0.5 G 2 w BT /F1 10 Tf 1 Tr (A) Tj 2 Tr (B) Tj 3 Tr (C) Tj 9 Tr (D) Tj ET",
    );
    let grey = Rgba {
        r: 0.5,
        g: 0.5,
        b: 0.5,
        a: 1.0,
    };
    let black = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    assert_eq!(missing, Missing::NONE);
    assert_eq!((shown[0].fill, shown[0].stroke), (None, Some((grey, 2.0))));
    assert_eq!(
        (shown[1].fill, shown[1].stroke),
        (Some(black), Some((grey, 2.0)))
    );
    // Invisible text is still handed over, for its text; a mode past 7
    // is no mode.
    assert_eq!(
        (shown[2].fill, shown[2].stroke, shown[2].text.as_str()),
        (None, None, "C")
    );
    assert_eq!((shown[3].fill, shown[3].stroke), (None, None));
    // The clipping modes are drawn as their painting part, each glyph
    // joining the clip.
    let (shown, missing) = show(HELVETICA, "BT /F1 10 Tf 4 Tr (A) Tj 7 Tr (B) Tj ET");
    assert_eq!(missing, Missing::NONE);
    assert_eq!((shown[0].fill, shown[1].fill), (Some(black), None));
    assert!(shown[0].clip && shown[1].clip);
}

#[test]
fn fonts_this_reader_does_not_show_are_reported() {
    for font in [
        "<< /Type /Font /Subtype /Type0 /BaseFont /X /Encoding /Identity-H >>",
        "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0] >>",
        "(not a font)",
    ] {
        let (shown, missing) = show(font, "BT /F1 10 Tf (A) Tj ET");
        assert!(shown.is_empty(), "{font}");
        assert_eq!(missing, Missing::TEXT, "{font}");
    }
    // No font at all, and a font the resources do not name.
    let (shown, missing) = show(HELVETICA, "BT (A) Tj /F9 10 Tf (A) Tj () Tj ET");
    assert!(shown.is_empty());
    assert_eq!(missing, both(Missing::TEXT, Missing::RESOURCE));
    // A program of a kind this reader does not read is drawn by the face
    // and reported.
    let font =
        "<< /Type /Font /Subtype /Type1 /BaseFont /X /FontDescriptor << /FontFile3 4 0 R >> >>";
    let (shown, missing) = show(font, "BT /F1 10 Tf (A) Tj ET");
    assert_eq!((shown.len(), missing), (1, Missing::TEXT));
}

#[test]
fn a_page_holds_its_bound_of_fonts() {
    let mut fonts = String::new();
    let mut content = String::from("BT ");
    for i in 0..=crate::MAX_FONTS {
        fonts += &format!("/F{i} {HELVETICA} ");
        content += &format!("/F{i} 10 Tf (A) Tj ");
    }
    content += "/F0 10 Tf (A) Tj ET";
    let data = page(
        100,
        content.as_bytes(),
        &format!("/Font << {fonts} >>"),
        &[],
    );
    let (calls, missing) = record(&data);
    // Each font read is kept; the one past the bound is not shown, and
    // the first is still shown.
    assert_eq!(glyphs(&calls).len(), crate::MAX_FONTS + 1);
    assert_eq!(missing, both(Missing::BOUND, Missing::TEXT));
}

fn both(a: Missing, b: Missing) -> Missing {
    let mut m = a;
    m.add(b);
    m
}

/// A page showing text in an embedded TrueType font with a `/ToUnicode`
/// CMap and in a substitute face, its program and CMap given.
fn text_page(program: &[u8], cmap: &[u8]) -> Vec<u8> {
    let font = "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Arial /Encoding \
                /WinAnsiEncoding /FontDescriptor 6 0 R /ToUnicode 8 0 R >>";
    let descriptor = "<< /Type /FontDescriptor /Flags 32 /FontFile2 7 0 R >>";
    doc(
        b"BT /F1 10 Tf 1 2 Td (AB\\304) Tj /F2 12 Tf [(Hi) -250 (there)] TJ 1 Tr (x) ' ET",
        &format!("/Font << /F1 5 0 R /F2 {HELVETICA} >>"),
        &[
            (5, font, None),
            (6, descriptor, None),
            (7, "", Some(program)),
            (8, "", Some(cmap)),
        ],
    )
}

fn sample_program() -> Vec<u8> {
    program(
        16,
        &[(
            b"cmap",
            cmap(&[
                (1, 0, format0(&[(0x80, 7), (0x41, 9)])),
                (3, 1, format4(0x41, 0x42, 1)),
            ]),
        )],
    )
}

const SAMPLE_CMAP: &[u8] = b"begincmap 1 beginbfchar <41> <0041> endbfchar \
                             1 beginbfrange <42> <43> <0062> endbfrange endcmap";

#[test]
fn budget_and_work_refuse_text_by_name() {
    let data = text_page(&sample_program(), SAMPLE_CMAP);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut bytes = 1;
    loop {
        let Ok(budget) = Budget::new(bytes) else {
            bytes += 1;
            continue;
        };
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(missing) => {
                assert!(missing.is_none(), "{missing:?}");
                assert_eq!(glyphs(&recorder.calls).len(), 11);
                break;
            }
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        bytes += 7;
    }
    // A font costs some hundred thousand units to read: work is stepped
    // coarsely.
    let mut work = 0;
    loop {
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(_) => break,
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        work += 1009;
    }
}

#[test]
fn mutated_fonts_and_cmaps_end() {
    let program = sample_program();
    let mut seed = 0x9e37_79b9u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..1000 {
        let mut bytes = program.clone();
        let mut cmap = SAMPLE_CMAP.to_vec();
        for _ in 0..4 {
            let r = next();
            let at = (r % bytes.len() as u64) as usize;
            bytes[at] = (r >> 40) as u8;
            let r = next();
            let at = (r % cmap.len() as u64) as usize;
            let table = b"<>[]0123456789abcdef begin";
            cmap[at] = table[(r >> 32) as usize % table.len()];
        }
        let data = text_page(&bytes, &cmap);
        let mut doc = open(&data).unwrap();
        let page = doc.page(0).unwrap();
        let cancel = AtomicBool::new(false);
        let mut recorder = super::content::Recorder::default();
        doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut effort(&cancel),
        )
        .unwrap();
    }
}

/// A `post` of format 2 naming glyph `glyph` its own `name`, the rest
/// `.notdef`.
fn post_naming(glyphs: u16, glyph: u16, name: &str) -> Vec<u8> {
    let mut out = vec![0, 2, 0, 0];
    out.extend_from_slice(&[0; 28]);
    u16be(&mut out, glyphs);
    for g in 0..glyphs {
        u16be(&mut out, if g == glyph { 258 } else { 0 });
    }
    out.push(name.len() as u8);
    out.extend_from_slice(name.as_bytes());
    out
}

/// `hhea` and `hmtx` giving each of `glyphs` glyphs `advance(g)` units.
fn metrics(glyphs: u16, advance: impl Fn(u16) -> u16) -> [(&'static [u8; 4], Vec<u8>); 2] {
    let mut hhea = vec![0u8; 36];
    hhea[4..6].copy_from_slice(&800u16.to_be_bytes());
    hhea[34..36].copy_from_slice(&glyphs.to_be_bytes());
    let mut hmtx = Vec::new();
    for g in 0..glyphs {
        u16be(&mut hmtx, advance(g));
        u16be(&mut hmtx, 0);
    }
    [(b"hhea", hhea), (b"hmtx", hmtx)]
}

#[test]
fn a_named_code_is_found_by_its_name_or_is_notdef() {
    let font = program(
        16,
        &[
            (
                b"cmap",
                cmap(&[
                    (1, 0, format0(&[(0x27, 5)])),
                    (3, 1, format4(0x41, 0x42, 1)),
                ]),
            ),
            (b"post", post_naming(16, 3, "myglyph")),
        ],
    );
    // An encoded code whose name's character the program lacks is
    // `.notdef`, not the glyph its byte would reach; a name `post` has
    // is found there.
    let (shown, missing) = embedded(
        &font,
        32,
        "/Encoding << /Differences [65 /Euro /myglyph] >>",
        "BT /F1 10 Tf (AB) Tj ET",
    );
    assert_eq!(missing, Missing::NONE);
    assert_eq!(ids(&shown), [0, 3]);
    // Nonsymbolic with no encoding: by StandardEncoding's names, so 0x27
    // is quoteright, which (3,1) and (1,0) lack.
    let (shown, _) = embedded(&font, 32, "", "BT /F1 10 Tf (\\047A) Tj ET");
    assert_eq!(ids(&shown), [0, 1]);
    assert_eq!(texts(&shown), "’A");
    // With neither flag nor encoding, by code: 0x27 through (1,0).
    let (shown, _) = embedded(&font, 0, "", "BT /F1 10 Tf (\\047) Tj ET");
    assert_eq!(ids(&shown), [5]);
    // An encoding this reader lacks is still an encoding: by name, as
    // Standard's, and approximate.
    let (shown, missing) = embedded(
        &font,
        32,
        "/Encoding /MacExpertEncoding",
        "BT /F1 10 Tf (A) Tj ET",
    );
    assert_eq!((ids(&shown), missing), (vec![1], Missing::TEXT));
}

#[test]
fn a_program_with_only_a_symbol_map_is_read_by_code_and_is_exact() {
    let font = program(
        16,
        &[(b"cmap", cmap(&[(3, 0, format4(0xF041, 0xF042, 5))]))],
    );
    // A nonsymbolic encoded font whose program has no (3,1) or (1,0) map
    // is read through (3,0), as readers do; a program named Symbol is its
    // own, not a substitute's.
    let font_dict = "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Symbol \
         /Encoding /WinAnsiEncoding /FontDescriptor 6 0 R >>";
    let length = format!("<< /Length1 {} >>", font.len());
    let data = doc(
        b"BT /F1 10 Tf (AB) Tj () Tj ET",
        "/Font << /F1 5 0 R >>",
        &[
            (5, font_dict, None),
            (
                6,
                "<< /Type /FontDescriptor /Flags 32 /FontFile2 7 0 R >>",
                None,
            ),
            (7, &length, Some(&font)),
        ],
    );
    let (calls, missing) = record(&data);
    assert_eq!(ids(&glyphs(&calls)), [5, 6]);
    assert_eq!(missing, Missing::NONE);
}

#[test]
fn a_program_without_widths_is_placed_by_its_advances() {
    let mut tables = vec![(b"cmap", cmap(&[(3, 1, format4(0x41, 0x42, 1))]))];
    tables.extend(metrics(16, |g| 100 * g + 300));
    let font = program(16, &tables);
    let font_dict = "<< /Type /Font /Subtype /TrueType /BaseFont /F /Encoding /WinAnsiEncoding \
                     /FontDescriptor 6 0 R >>";
    let length = format!("<< /Length1 {} >>", font.len());
    let data = doc(
        b"BT /F1 10 Tf (ABA) Tj ET",
        "/Font << /F1 5 0 R >>",
        &[
            (5, font_dict, None),
            (
                6,
                "<< /Type /FontDescriptor /Flags 32 /FontFile2 7 0 R >>",
                None,
            ),
            (7, &length, Some(&font)),
        ],
    );
    let (calls, _) = record(&data);
    // A is glyph 1, 400 units; B glyph 2, 500.
    let xs: Vec<f64> = glyphs(&calls).iter().map(|s| s.em.e).collect();
    assert_eq!(xs, [0.0, 4.0, 9.0]);
}

#[test]
fn missing_width_and_last_char_bound_the_widths() {
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 65 /LastChar 65 \
                /Widths [600 900] /FontDescriptor << /MissingWidth 250 >> >>";
    let (shown, _) = show(font, "BT /F1 10 Tf (ABA) Tj ET");
    let xs: Vec<f64> = shown.iter().map(|s| s.em.e).collect();
    // B is past /LastChar: /MissingWidth, not the 900 beyond it.
    assert_eq!(xs, [0.0, 6.0, 8.5]);
}

#[test]
fn to_unicode_keeps_long_texts_and_ranges_to_their_bounds() {
    let hello = "0048006500650065006500650065006500650065006500650065006500650065006500650065";
    let cmap = format!(
        "1 beginbfchar <41> <{hello}> endbfchar \
         3 beginbfrange <61> <62> [<0058> <0059> <005A>] <63> <61> [<0051>] \
         <64> <65> <{hello}0021> endbfrange"
    );
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 5 0 R >>";
    let resources = format!("/Font << /F1 {font} >>");
    let stream = format!("stream:|{cmap}");
    let data = page(
        100,
        b"BT /F1 10 Tf (Aabcde) Tj ET",
        &resources,
        &[(5, &stream)],
    );
    let (calls, _) = record(&data);
    let each: Vec<String> = glyphs(&calls).iter().map(|s| s.text.clone()).collect();
    // Sixteen bytes of a nineteen-character text; an array's extra
    // destination and an inverted range written nowhere; a destination
    // cut short not raised along its range.
    assert_eq!(
        each,
        [
            "Heeeeeeeeeeeeeee",
            "X",
            "Y",
            "c",
            "Heeeeeeeeeeeeeee",
            "Heeeeeeeeeeeeeee",
        ]
    );
    // A CMap stream that ends at an image filter is not read.
    let stream = format!("stream:/Filter /DCTDecode|{cmap}");
    let data = page(100, b"BT /F1 10 Tf (A) Tj ET", &resources, &[(5, &stream)]);
    let (calls, _) = record(&data);
    assert_eq!(glyphs(&calls)[0].text, "A");
}

#[test]
fn a_rotated_text_matrix_moves_along_its_baseline() {
    let (shown, _) = show(
        HELVETICA,
        "BT /F1 10 Tf 0 1 -1 0 50 50 Tm (AB) Tj 2 Ts (A) Tj ET",
    );
    let rotated = |e: f64, f: f64| Matrix {
        a: 0.0,
        b: 10.0,
        c: -10.0,
        d: 0.0,
        e,
        f,
    };
    assert_eq!(shown[0].em, rotated(50.0, 50.0));
    assert_eq!(shown[1].em, rotated(50.0, 55.0));
    // The rise moves across the baseline, here along -x.
    assert_eq!(shown[2].em, rotated(48.0, 60.0));
}

#[test]
fn text_in_none_colorants_is_handed_over_unpainted() {
    let resources = format!(
        "/Font << /F1 {HELVETICA} >> /ColorSpace << /N [/Separation /None /DeviceGray \
         << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>] >>"
    );
    let data = page(100, b"/N cs 1 sc BT /F1 10 Tf (A) Tj ET", &resources, &[]);
    let (calls, missing) = record(&data);
    let shown = glyphs(&calls);
    assert_eq!(missing, Missing::NONE);
    assert_eq!((shown[0].fill, shown[0].text.as_str()), (None, "A"));
}

#[test]
fn word_spacing_follows_the_single_byte_code_32() {
    // Code 32 renamed is still spaced; WinAnsi's 0xA0, a space by name,
    // is not.
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /BaseEncoding \
                /WinAnsiEncoding /Differences [32 /A] >> >>";
    let (shown, _) = show(font, "BT /F1 10 Tf 4 Tw ( \\240A) Tj ET");
    let xs: Vec<f64> = shown.iter().map(|s| s.em.e).collect();
    assert_eq!(xs, [0.0, 9.0, 11.5]);
    assert_eq!(texts(&shown), "A A");
}

#[test]
fn tj_refuses_nested_containers_and_fonts_are_kept_once() {
    let (shown, missing) = show(
        HELVETICA,
        "BT /F1 10 Tf [(a) [(hidden)] (b)] TJ [(c) << /K (d) >>] TJ ET",
    );
    assert!(shown.is_empty());
    assert_eq!(missing, Missing::OPERATOR);
    // Names past the bound for one font are one font.
    let mut fonts = String::new();
    let mut content = String::from("BT ");
    for i in 0..=crate::MAX_FONTS {
        fonts += &format!("/F{i} 5 0 R ");
        content += &format!("/F{i} 10 Tf (A) Tj ");
    }
    content += "ET";
    let data = page(
        100,
        content.as_bytes(),
        &format!("/Font << {fonts} >>"),
        &[(5, HELVETICA)],
    );
    let (calls, missing) = record(&data);
    assert_eq!(glyphs(&calls).len(), crate::MAX_FONTS + 1);
    assert_eq!(missing, Missing::NONE);
    // An empty string in an approximate font shows nothing to report.
    let approximate =
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /MacExpertEncoding >>";
    let (_, missing) = show(approximate, "BT /F1 10 Tf () Tj 5 Tr () Tj ET");
    assert_eq!(missing, Missing::NONE);
}

#[test]
fn long_names_are_read_no_further_than_a_known_name_reaches() {
    let long = "A".repeat(40);
    let suffix = format!("A.{}", "x".repeat(4000));
    let font = format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier{} /Encoding << \
         /Differences [65 /{long} /{suffix}] >> >>",
        "x".repeat(4000)
    );
    let (shown, _) = show(&font, "BT /F1 10 Tf (AB) Tj ET");
    // A name longer than any known one is no character; a long suffix
    // after a known one is that one's.
    assert_eq!((shown[0].text.as_str(), shown[1].text.as_str()), ("", "A"));
    assert_eq!(shown[1].source, Source::Face(Face::Mono, Some('A')));
    // A face is chosen by the name's first 64 bytes.
    let font = format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /{}Courier >>",
        "x".repeat(64)
    );
    let (shown, _) = show(&font, "BT /F1 10 Tf (A) Tj ET");
    assert_eq!(shown[0].source, Source::Face(Face::Sans, Some('A')));
}

#[test]
fn a_symbolic_program_ignores_its_encoding_and_reads_every_symbol_range() {
    let font = program(
        16,
        &[(b"cmap", cmap(&[(3, 0, format4(0xF141, 0xF142, 5))]))],
    );
    // Its encoding, one this reader lacks, is ignored: exact, and the
    // codes found at 0xF100 on.
    let (shown, missing) = embedded(
        &font,
        4,
        "/Encoding /MacExpertEncoding",
        "BT /F1 10 Tf (AB) Tj ET",
    );
    assert_eq!((ids(&shown), missing), (vec![5, 6], Missing::NONE));
}

#[test]
fn an_empty_name_is_no_mac_roman_code_and_post_is_read_from_its_header() {
    // Glyph 0's own name runs past the strings; glyph 3 is named.
    let mut post = vec![0, 2, 0, 0];
    post.extend_from_slice(&[0; 28]);
    u16be(&mut post, 16);
    for g in 0..16u16 {
        u16be(
            &mut post,
            match g {
                0 => 300,
                3 => 258,
                _ => 0,
            },
        );
    }
    post.push(7);
    post.extend_from_slice(b"myglyph");
    let font = program(
        16,
        &[
            (b"cmap", cmap(&[(1, 0, format0(&[(0, 7)]))])),
            (b"post", post),
        ],
    );
    let (shown, _) = embedded(
        &font,
        32,
        "/Encoding << /Differences [65 / /myglyph] >>",
        "BT /F1 10 Tf (AB) Tj ET",
    );
    assert_eq!(ids(&shown), [0, 3]);
}

#[test]
fn an_empty_name_is_no_post_name() {
    // Glyph 4's own name is the empty string.
    let mut post = vec![0, 2, 0, 0];
    post.extend_from_slice(&[0; 28]);
    u16be(&mut post, 16);
    for g in 0..16u16 {
        u16be(&mut post, if g == 4 { 258 } else { 0 });
    }
    post.push(0);
    let font = program(16, &[(b"post", post)]);
    let (shown, _) = embedded(
        &font,
        32,
        "/Encoding << /Differences [65 /] >>",
        "BT /F1 10 Tf (A) Tj ET",
    );
    assert_eq!(ids(&shown), [0]);
}

/// Shows `content` in a Type0 font (object 5) with `type0` entries and
/// the CID font `cid_font` (object 6), beside `objects` from 7 on.
fn composite(
    type0: &str,
    cid_font: &str,
    objects: &[(u32, &str, Option<&[u8]>)],
    content: &str,
) -> (Vec<Shown>, Missing) {
    let font =
        format!("<< /Type /Font /Subtype /Type0 /BaseFont /X {type0} /DescendantFonts [6 0 R] >>");
    let mut all: Vec<(u32, &str, Option<&[u8]>)> = vec![(5, &font, None), (6, cid_font, None)];
    all.extend_from_slice(objects);
    let data = doc(content.as_bytes(), "/Font << /F1 5 0 R >>", &all);
    let (calls, missing) = record(&data);
    (glyphs(&calls), missing)
}

fn xs(shown: &[Shown]) -> Vec<f64> {
    shown.iter().map(|s| s.em.e).collect()
}

#[test]
fn identity_h_places_cids_by_w_and_dw_and_draws_them_by_gid() {
    let font = program(32, &[]);
    let length = format!("<< /Length1 {} >>", font.len());
    let cid_font = "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /X /CIDSystemInfo \
                    << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
                    /FontDescriptor << /Flags 4 /FontFile2 7 0 R >> /CIDToGIDMap /Identity \
                    /DW 800 /W [1 [500 600] 10 20 300] >>";
    let to_unicode = b"1 begincodespacerange <0000> <FFFF> endcodespacerange \
                       1 beginbfrange <0001> <0002> <0041> endbfrange";
    let (shown, missing) = composite(
        "/Encoding /Identity-H /ToUnicode 8 0 R",
        cid_font,
        &[(7, &length, Some(&font)), (8, "", Some(to_unicode))],
        "BT /F1 10 Tf <00010002000F0005> Tj ET",
    );
    assert_eq!(missing, Missing::NONE);
    assert_eq!(ids(&shown), [1, 2, 15, 5]);
    // 500, 600 and 300 (10 to 20) by /W; 5 by /DW.
    assert_eq!(xs(&shown), [0.0, 5.0, 11.0, 14.0]);
    assert_eq!(texts(&shown), "AB");
    // An odd byte at the end is a code of its own, CID 0.
    let (shown, _) = composite(
        "/Encoding /Identity-H",
        cid_font,
        &[(7, &length, Some(&font))],
        "BT /F1 10 Tf <000100> Tj ET",
    );
    assert_eq!(ids(&shown), [1, 0]);
}

#[test]
fn a_cid_to_gid_map_stream_names_each_glyph() {
    let font = program(32, &[]);
    let length = format!("<< /Length1 {} >>", font.len());
    let cid_font = "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /X \
                    /FontDescriptor << /Flags 4 /FontFile2 7 0 R >> /CIDToGIDMap 8 0 R >>";
    let map: &[u8] = &[0, 0, 0, 7, 0, 9];
    let (shown, _) = composite(
        "/Encoding /Identity-H",
        cid_font,
        &[(7, &length, Some(&font)), (8, "", Some(map))],
        "BT /F1 10 Tf <000100020003> Tj ET",
    );
    // A CID past the map is glyph 0.
    assert_eq!(ids(&shown), [7, 9, 0]);
}

#[test]
fn an_embedded_cmap_reads_codes_of_each_length() {
    let cmap = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
                 2 begincodespacerange <00> <80> <8140> <FEFE> endcodespacerange \
                 1 begincidrange <20> <7E> 1 endcidrange \
                 1 begincidchar <8140> 633 endcidchar endcmap";
    let to_unicode = b"2 begincodespacerange <00> <80> <8140> <FEFE> endcodespacerange \
                       2 beginbfchar <41> <0041> <8140> <D83DDE00> endbfchar";
    let cid_font = "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /X /DW 0 \
                    /W [34 [400] 633 [1000]] >>";
    let (shown, missing) = composite(
        "/Encoding 7 0 R /ToUnicode 8 0 R",
        cid_font,
        &[(7, "", Some(cmap)), (8, "", Some(to_unicode))],
        "BT /F1 10 Tf 3 Tw <418140FF2081> Tj ET",
    );
    // Unembedded: drawn by the face, approximately, by ToUnicode's text.
    assert_eq!(missing, Missing::TEXT);
    let each: Vec<&str> = shown.iter().map(|s| s.text.as_str()).collect();
    // A, the two-byte 8140, FF outside the codespace (one byte, CID 0),
    // the space, and 81 cut short (one byte left, CID 0).
    assert_eq!(each, ["A", "😀", "", "", ""]);
    assert_eq!(shown[0].source, Source::Face(Face::Sans, Some('A')));
    // A at 0 (400), 8140 at 4 (1000), FF at 14 (DW 0), the space at 14
    // then word spacing after it, 81 at 17.
    assert_eq!(xs(&shown), [0.0, 4.0, 14.0, 14.0, 17.0]);
}

#[test]
fn identity_v_stacks_glyphs_by_their_vertical_metrics() {
    let cid_font = "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /X \
                    /W2 [2 [-500 250 700]] >>";
    let (shown, _) = composite(
        "/Encoding /Identity-V",
        cid_font,
        &[],
        "BT /F1 10 Tf 0 100 Td [<0001> 1000 <0002> <0001>] TJ ET",
    );
    let placed: Vec<(f64, f64)> = shown.iter().map(|s| (s.em.e, s.em.f)).collect();
    // CID 1 by /DW2's default: its origin 500 across and 880 up from the
    // pen; the pen then down 10, and the adjustment (a thousandth of the
    // size a unit, along the writing) down 10 more; CID 2 by its own
    // metrics, the pen down 5 after it.
    assert_eq!(
        placed,
        [(-5.0, 100.0 - 8.8), (-2.5, 80.0 - 7.0), (-5.0, 75.0 - 8.8)]
    );
}

#[test]
fn composite_fonts_this_reader_cannot_read_are_reported() {
    let cid_font = "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /X >>";
    for (type0, cid) in [
        ("/Encoding /UniGB-UCS2-H", cid_font),
        ("/Encoding /Identity-H", "<< /Type /Font /Subtype /Type1 >>"),
        ("/Encoding 7 0 R", cid_font),
    ] {
        let (shown, missing) = composite(
            type0,
            cid,
            &[(7, "", Some(b"no codespace"))],
            "BT /F1 10 Tf <0001> Tj ET",
        );
        assert!(shown.is_empty(), "{type0}");
        assert_eq!(missing, Missing::TEXT, "{type0}");
    }
    // A CMap built on another is read for what it holds, approximately.
    let cmap = b"/Base usecmap 1 begincodespacerange <00> <FF> endcodespacerange";
    let (shown, missing) = composite(
        "/Encoding 7 0 R",
        cid_font,
        &[(7, "", Some(cmap))],
        "BT /F1 10 Tf (A) Tj ET",
    );
    assert_eq!((shown.len(), missing), (1, Missing::TEXT));
}

fn composite_page(cmap: &[u8], to_unicode: &[u8]) -> Vec<u8> {
    let font = program(32, &[]);
    let length = format!("<< /Length1 {} >>", font.len());
    doc(
        b"BT /F1 10 Tf <0041000100FF> Tj /F2 9 Tf <41814081> Tj ET",
        "/Font << /F1 5 0 R /F2 9 0 R >>",
        &[
            (5, "<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 8 0 R >>", None),
            (6, "<< /Type /Font /Subtype /CIDFontType2 /FontDescriptor << /Flags 4 /FontFile2 7 0 R >> /W [1 [500] 65 70 300] >>", None),
            (7, &length, Some(&font)),
            (8, "", Some(to_unicode)),
            (9, "<< /Type /Font /Subtype /Type0 /Encoding 10 0 R /DescendantFonts [11 0 R] /ToUnicode 8 0 R >>", None),
            (10, "", Some(cmap)),
            (11, "<< /Type /Font /Subtype /CIDFontType0 /W [1 [1 2 3] 2 9 4] /DW2 [800 -900] >>", None),
        ],
    )
}

const SAMPLE_CODESPACE: &[u8] = b"2 begincodespacerange <00> <80> <8140> <FEFE> endcodespacerange \
                                  1 begincidrange <20> <7E> 1 endcidrange 1 begincidchar <8140> 5 endcidchar";

const SAMPLE_TO_UNICODE: &[u8] = b"1 begincodespacerange <0000> <FFFF> endcodespacerange \
                                   2 beginbfrange <0041> <0046> <0061> <0001> <0001> [<D83DDE00>] endbfrange";

#[test]
fn budget_work_and_mutation_hold_composite_fonts() {
    let data = composite_page(SAMPLE_CODESPACE, SAMPLE_TO_UNICODE);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut bytes = 1;
    loop {
        let Ok(budget) = Budget::new(bytes) else {
            bytes += 1;
            continue;
        };
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(_) => {
                assert_eq!(glyphs(&recorder.calls).len(), 6);
                break;
            }
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        bytes += 7;
    }
    let mut work = 0;
    loop {
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(_) => break,
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        work += 101;
    }
    let mut seed = 0x51ed_270bu64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let table = b"<>[]0123456789ABCDEF begin endcidrange usecmap";
    for _ in 0..1000 {
        let mut cmap = SAMPLE_CODESPACE.to_vec();
        let mut to_unicode = SAMPLE_TO_UNICODE.to_vec();
        for _ in 0..4 {
            let r = next();
            let at = (r % cmap.len() as u64) as usize;
            cmap[at] = table[(r >> 32) as usize % table.len()];
            let r = next();
            let at = (r % to_unicode.len() as u64) as usize;
            to_unicode[at] = table[(r >> 32) as usize % table.len()];
        }
        let data = composite_page(&cmap, &to_unicode);
        let mut doc = open(&data).unwrap();
        let page = doc.page(0).unwrap();
        let mut recorder = super::content::Recorder::default();
        doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut effort(&cancel),
        )
        .unwrap();
    }
}

/// A TrueType CID font drawing each CID by its own id.
const CID_TRUETYPE: &str = "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /X \
                            /FontDescriptor << /Flags 4 /FontFile2 7 0 R >> >>";

fn by_id(
    type0: &str,
    extra: &[(u32, &str, Option<&[u8]>)],
    content: &str,
) -> (Vec<Shown>, Missing) {
    let font = program(16, &[]);
    let length = format!("<< /Length1 {} >>", font.len());
    let mut objects: Vec<(u32, &str, Option<&[u8]>)> = vec![(7, &length, Some(&font))];
    objects.extend_from_slice(extra);
    composite(type0, CID_TRUETYPE, &objects, content)
}

#[test]
fn overlapping_ranges_give_the_one_given_last() {
    // A narrower /W entry inside a range: the range keeps its tail.
    let (shown, _) = composite(
        "/Encoding /Identity-H",
        "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /X /DW 0 /W [2 9 400 3 [100]] >>",
        &[],
        "BT /F1 10 Tf <000200030005> Tj ET",
    );
    assert_eq!(xs(&shown), [0.0, 4.0, 5.0]);
    // A cidchar inside a cidrange, and a bfchar inside a bfrange, given
    // after it; a code given twice, the later.
    let cmap = b"1 begincodespacerange <00> <FF> endcodespacerange \
                 1 begincidrange <20> <7E> 1 endcidrange 1 begincidchar <41> 999 endcidchar";
    let to_unicode = b"1 begincodespacerange <00> <FF> endcodespacerange \
                       1 beginbfrange <41> <45> <0061> endbfrange \
                       2 beginbfchar <42> <0058> <44> <0031> endbfchar \
                       1 beginbfchar <44> <0032> endbfchar";
    let (shown, _) = by_id(
        "/Encoding 8 0 R /ToUnicode 9 0 R",
        &[(8, "", Some(cmap)), (9, "", Some(to_unicode))],
        "BT /F1 10 Tf (ABCD) Tj ET",
    );
    assert_eq!(ids(&shown), [999, 35, 36, 37]);
    assert_eq!(texts(&shown), "aXc2");
}

#[test]
fn an_unreadable_cid_to_gid_map_draws_by_the_face() {
    let font = program(16, &[]);
    let length = format!("<< /Length1 {} >>", font.len());
    let cid_font = "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /X \
                    /FontDescriptor << /Flags 4 /FontFile2 7 0 R >> /CIDToGIDMap 8 0 R >>";
    let (shown, missing) = composite(
        "/Encoding /Identity-H",
        cid_font,
        &[
            (7, &length, Some(&font)),
            (8, "/Filter /Unknown", Some(b"\x00\x07")),
        ],
        "BT /F1 10 Tf <0001> Tj ET",
    );
    assert_eq!(missing, Missing::TEXT);
    assert_eq!(shown[0].source, Source::Face(Face::Sans, None));
}

#[test]
fn only_a_held_one_byte_32_is_spaced_and_codes_outside_have_no_text() {
    let to_unicode = b"1 begincodespacerange <0000> <FFFF> endcodespacerange \
                       1 beginbfchar <20> <0021> endbfchar 1 beginbfchar <0020> <0020> endbfchar";
    // A two-byte 0020 is no word space; nor is a lone 20 at the end, which
    // the codespace does not hold and which has no text.
    let (shown, _) = by_id(
        "/Encoding /Identity-H /ToUnicode 8 0 R",
        &[(8, "", Some(to_unicode))],
        "BT /F1 10 Tf 5 Tw <0020002020> Tj ET",
    );
    assert_eq!(xs(&shown), [0.0, 10.0, 20.0]);
    assert_eq!(texts(&shown), "  ");
    assert_eq!(shown[2].text, "");
}

#[test]
fn a_codespace_reads_partial_matches_by_their_longest_range() {
    // Inverted ranges hold nothing: no codespace.
    let (shown, missing) = by_id(
        "/Encoding 8 0 R",
        &[(
            8,
            "",
            Some(b"1 begincodespacerange <FF> <00> endcodespacerange"),
        )],
        "BT /F1 10 Tf (A) Tj ET",
    );
    assert!(shown.is_empty());
    assert_eq!(missing, Missing::TEXT);
    // Two-byte codes only: 80 41 is one code, outside, then 0042.
    let cmap = b"1 begincodespacerange <0000> <7FFF> endcodespacerange \
                 1 begincidrange <0000> <7FFF> 0 endcidrange";
    let (shown, _) = by_id(
        "/Encoding 8 0 R",
        &[(8, "", Some(cmap))],
        "BT /F1 10 Tf <80410042> Tj ET",
    );
    assert_eq!(ids(&shown), [0, 0x42]);
    // Two- and four-byte ranges: 81 30 00 00 matches two bytes of the
    // four-byte range, one of the two-byte, and is four bytes long.
    let cmap = b"2 begincodespacerange <8140> <81FE> <81308130> <8139FE39> endcodespacerange \
                 1 begincidrange <8140> <81FE> 1 endcidrange \
                 1 begincidrange <81308130> <81308139> 200 endcidrange";
    let (shown, _) = by_id(
        "/Encoding 8 0 R",
        &[(8, "", Some(cmap))],
        "BT /F1 10 Tf <813000008141813081318140> Tj ET",
    );
    assert_eq!(ids(&shown), [0, 2, 201, 1]);
}

#[test]
fn bfrange_names_keep_their_places_and_simple_fonts_pass_wide_ranges() {
    let to_unicode = b"1 begincodespacerange <00> <FF> endcodespacerange \
                       2 beginbfrange <61> <63> [<0041> /notdef <0043>] <64> <64> <0044> endbfrange";
    let (shown, _) = by_id(
        "/Encoding 8 0 R /ToUnicode 9 0 R",
        &[
            (8, "", Some(b"1 begincodespacerange <00> <FF> endcodespacerange 1 begincidrange <00> <FF> 0 endcidrange")),
            (9, "", Some(to_unicode)),
        ],
        "BT /F1 10 Tf (abcd) Tj ET",
    );
    let each: Vec<&str> = shown.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(each, ["A", "", "C", "D"]);
    // A simple font's range reaching past one byte is passed over.
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 5 0 R >>";
    let data = page(
        100,
        b"BT /F1 10 Tf (A) Tj ET",
        &format!("/Font << /F1 {font} >>"),
        &[(5, "stream:|1 beginbfrange <0000> <0100> <0058> endbfrange")],
    );
    let (calls, _) = record(&data);
    assert_eq!(glyphs(&calls)[0].text, "A");
}

#[test]
fn a_vertical_embedded_cmap_takes_its_own_metrics_and_no_horizontal_scale() {
    let cmap = b"1 begincodespacerange <00> <FF> endcodespacerange 1 begincidrange <00> <FF> 0 endcidrange";
    let cid_font = "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /X /DW2 [900 -800] \
                    /W2 [65 66 -600 300 800] >>";
    let (shown, missing) = composite(
        "/Encoding 7 0 R",
        cid_font,
        &[(7, "/WMode 1 /UseCMap 8 0 R", Some(cmap))],
        "BT /F1 10 Tf 50 Tz 1 Tc (AAC) Tj ET",
    );
    // /UseCMap is not followed: approximate.
    assert_eq!(missing, Missing::TEXT);
    let placed: Vec<(f64, f64)> = shown.iter().map(|s| (s.em.e, s.em.f)).collect();
    // A and B by the /W2 range (w1y -600, v 300 800), C by /DW2 (w1y
    // -800, vy 900, vx half its 1000 width); the pen down 6 less the
    // character spacing each, unscaled by Tz.
    assert_eq!(placed, [(-1.5, -8.0), (-1.5, -13.0), (-2.5, -19.0)]);
}

#[test]
fn wide_array_ranges_and_unexpected_maps_are_not_taken() {
    // A simple font's array range reaching past one byte is of wider
    // codes, whichever of its codes is one byte.
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 5 0 R >>";
    let data = page(
        100,
        b"BT /F1 10 Tf (A) Tj ET",
        &format!("/Font << /F1 {font} >>"),
        &[(
            5,
            "stream:|1 beginbfrange <0041> <0100> [<0058> <0059>] endbfrange",
        )],
    );
    let (calls, _) = record(&data);
    assert_eq!(glyphs(&calls)[0].text, "A");
    // A /CIDToGIDMap neither /Identity nor a stream draws by the face.
    let font = program(16, &[]);
    let length = format!("<< /Length1 {} >>", font.len());
    let cid_font = "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /X \
                    /FontDescriptor << /Flags 4 /FontFile2 7 0 R >> /CIDToGIDMap /Other >>";
    let (shown, missing) = composite(
        "/Encoding /Identity-H",
        cid_font,
        &[(7, &length, Some(&font))],
        "BT /F1 10 Tf <0001> Tj ET",
    );
    assert_eq!(missing, Missing::TEXT);
    assert_eq!(shown[0].source, Source::Face(Face::Sans, None));
}

/// A Type 3 font whose `/a` (code 65) is `proc`, 600 units wide, in
/// thousandths of its glyph space; with `more` in its dictionary.
fn type3_font(more: &str) -> String {
    format!(
        "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] \
         /CharProcs << /a 6 0 R >> /Encoding << /Differences [65 /a] >> /FirstChar 65 /LastChar 65 \
         /Widths [600] {more} >>"
    )
}

fn type3(proc: &str, content: &str) -> (Vec<Call>, Missing) {
    let stream = format!("stream:|{proc}");
    let data = page(
        100,
        content.as_bytes(),
        "/Font << /F1 5 0 R >>",
        &[(5, &type3_font("")), (6, &stream)],
    );
    record(&data)
}

#[test]
fn type3_glyphs_are_played_in_glyph_space() {
    let (calls, missing) = type3(
        "600 0 d0 0 0 500 500 re f",
        "1 0 0 rg BT /F1 10 Tf 1 0 0 1 20 30 Tm (AA) Tj ET",
    );
    assert_eq!(missing, Missing::NONE);
    let red = Rgba {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    let glyph = |x: f64| Matrix {
        a: 0.01,
        b: 0.0,
        c: 0.0,
        d: 0.01,
        e: x,
        f: 30.0,
    };
    let fills: Vec<(Matrix, Rgba)> = calls
        .iter()
        .filter_map(|c| match c {
            Call::Fill(_, _, m, colour) => Some((*m, *colour)),
            _ => None,
        })
        .collect();
    // Each glyph's square through the font matrix, the size and the text
    // matrix; the second 600 thousandths of 10 on.
    assert_eq!(fills, [(glyph(20.0), red), (glyph(26.0), red)]);
    let shown = glyphs(&calls);
    assert_eq!(shown[0].source, Source::Played);
    assert_eq!(texts(&shown), "aa");
}

#[test]
fn an_uncoloured_type3_glyph_takes_the_fill_colour() {
    let red = Rgba {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    let green = Rgba {
        r: 0.0,
        g: 1.0,
        b: 0.0,
        a: 1.0,
    };
    let colour = |proc: &str| {
        let (calls, _) = type3(proc, "1 0 0 rg BT /F1 10 Tf (A) Tj ET 0 0 1 1 re f");
        calls
            .iter()
            .filter_map(|c| match c {
                Call::Fill(_, _, _, colour) => Some(*colour),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // d1 ignores the glyph's own colour; d0 keeps it; neither leaks out.
    assert_eq!(
        colour("600 0 0 0 500 500 d1 0 1 0 rg 0 0 1 1 re f"),
        [red, red]
    );
    assert_eq!(colour("600 0 d0 0 1 0 rg 0 0 1 1 re f"), [green, red]);
}

#[test]
fn a_type3_glyph_keeps_the_text_state_and_its_own_depth() {
    // A glyph that moves its own text matrix leaves the caller's.
    let (calls, _) = type3(
        "600 0 d0 BT 100 100 Td ET 0 0 1 1 re f",
        "BT /F1 10 Tf (AA) Tj ET",
    );
    let xs: Vec<f64> = glyphs(&calls).iter().map(|s| s.em.e).collect();
    assert_eq!(xs, [0.0, 6.0]);
    // Invisible text plays nothing, but is handed over.
    let (calls, _) = type3("600 0 d0 0 0 1 1 re f", "BT /F1 10 Tf 3 Tr (A) Tj ET");
    assert!(!calls.iter().any(|c| matches!(c, Call::Fill(..))));
    assert_eq!(glyphs(&calls).len(), 1);
    // A glyph showing itself ends at the depth bound.
    let stream = "stream:|600 0 d0 BT /T 1 Tf (A) Tj ET 0 0 1 1 re f";
    let font = type3_font("/Resources << /Font << /T 5 0 R >> >>");
    let data = page(
        100,
        b"BT /F1 10 Tf (A) Tj ET",
        "/Font << /F1 5 0 R >>",
        &[(5, &font), (6, stream)],
    );
    let (calls, missing) = record(&data);
    assert!(missing.contains(Missing::RESOURCE));
    let fills = calls.iter().filter(|c| matches!(c, Call::Fill(..))).count();
    assert_eq!(fills, crate::MAX_FORM_DEPTH);
    // A Type 3 glyph has no outline to clip by.
    let (_, missing) = type3("600 0 d0", "BT /F1 10 Tf 7 Tr (A) Tj ET");
    assert_eq!(missing, Missing::TEXT);
}

#[test]
fn clipping_text_is_pushed_at_et_and_popped_as_any_clip() {
    let (calls, missing) = show(HELVETICA, "q BT /F1 10 Tf 7 Tr (A) Tj ET Q");
    assert_eq!(missing, Missing::NONE);
    let resources = format!("/Font << /F1 {HELVETICA} >>");
    let data = page(100, b"q BT /F1 10 Tf 7 Tr (A) Tj ET Q", &resources, &[]);
    let (calls_all, _) = record(&data);
    let kinds: Vec<&str> = calls_all
        .iter()
        .map(|c| match c {
            Call::Glyph(_) => "glyph",
            Call::TextClip => "clip",
            Call::Pop => "pop",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["glyph", "clip", "pop"]);
    assert_eq!(calls.len(), 1);
    // A text object left open is closed where the next begins and where
    // its stream ends; every clip is popped.
    for content in [
        "BT /F1 10 Tf 7 Tr (A) Tj BT ET",
        "BT /F1 10 Tf 7 Tr (A) Tj",
        "q BT /F1 10 Tf 4 Tr (A) Tj",
    ] {
        let data = page(100, content.as_bytes(), &resources, &[]);
        let (calls, _) = record(&data);
        assert!(super::content::balanced(&calls), "{content}");
        assert_eq!(
            calls.iter().filter(|c| matches!(c, Call::TextClip)).count(),
            1,
            "{content}"
        );
    }
    // A text object showing nothing in a clipping mode pushes nothing.
    let data = page(100, b"BT /F1 10 Tf 7 Tr () Tj ET", &resources, &[]);
    let (calls, _) = record(&data);
    assert!(!calls.iter().any(|c| matches!(c, Call::TextClip)));
    // The painter: a fill clipped to the glyph's (lower half) em box.
    let (picture, _) = super::content::picture(
        8,
        "BT /F1 8 Tf 7 Tr (A) Tj ET 0 0 8 8 re f",
        &resources,
        &[],
    );
    assert_eq!(
        picture,
        super::content::golden(
            "
            ........
            ........
            ........
            ........
            ####....
            ####....
            ####....
            ####....
            "
        )
    );
}

#[test]
fn budget_work_and_mutation_hold_type3_fonts() {
    const PROC: &str = "600 0 0 0 500 500 d1 0 1 0 rg q 0 0 500 500 re W n BT /F1 1 Tf (A) Tj ET Q";
    let page_of = |proc: &[u8]| {
        let font = type3_font("/Resources << /Font << /F1 5 0 R >> >>");
        doc(
            b"BT /F1 10 Tf 7 Tr (A) Tj 0 Tr (AA) Tj ET",
            "/Font << /F1 5 0 R >>",
            &[(5, &font, None), (6, "", Some(proc))],
        )
    };
    let data = page_of(PROC.as_bytes());
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut bytes = 1;
    loop {
        let Ok(budget) = Budget::new(bytes) else {
            bytes += 1;
            continue;
        };
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(_) => {
                assert!(super::content::balanced(&recorder.calls));
                break;
            }
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        assert!(super::content::balanced(&recorder.calls), "at {bytes}");
        bytes += 7;
    }
    let mut work = 0;
    loop {
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(_) => break,
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        assert!(super::content::balanced(&recorder.calls), "at {work}");
        work += 97;
    }
    let mut seed = 0x2545_f491u64;
    let table = b"[]()<>/ 0123456789qQBTEfdWnTjr";
    for _ in 0..1000 {
        let mut proc = PROC.as_bytes().to_vec();
        for _ in 0..3 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let at = (seed % proc.len() as u64) as usize;
            proc[at] = table[(seed >> 32) as usize % table.len()];
        }
        let data = page_of(&proc);
        let mut doc = open(&data).unwrap();
        let page = doc.page(0).unwrap();
        let mut recorder = super::content::Recorder::default();
        doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut effort(&cancel),
        )
        .unwrap();
        assert!(super::content::balanced(&recorder.calls));
    }
}

#[test]
fn clipping_text_inside_another_streams_text_object_is_reported_unclipped() {
    let resources = format!("/Font << /F1 {HELVETICA} >> /XObject << /X 5 0 R >>");
    let data = page(
        100,
        b"BT /F1 10 Tf 7 Tr (A) Tj /X Do ET",
        &resources,
        &[(5, "stream:/Type /XObject /Subtype /Form /BBox [0 0 9 9]|BT /F1 1 Tf 7 Tr (B) Tj ET 0 0 1 1 re f")],
    );
    let (calls, missing) = record(&data);
    let shown = glyphs(&calls);
    assert_eq!((shown[0].clip, shown[1].clip), (true, false));
    assert!(missing.contains(Missing::TEXT));
    assert_eq!(
        calls.iter().filter(|c| matches!(c, Call::TextClip)).count(),
        1
    );
    assert!(super::content::balanced(&calls));
}

#[test]
fn malformed_text_operators_and_unplaceable_glyphs_push_no_clip() {
    let resources = format!("/Font << /F1 {HELVETICA} >>");
    // `1 ET` is skipped: the clip is pushed at the real ET, after the fill.
    let data = page(
        100,
        b"BT /F1 10 Tf 7 Tr (A) Tj 1 ET 0 0 1 1 re f ET",
        &resources,
        &[],
    );
    let (calls, _) = record(&data);
    let order: Vec<bool> = calls
        .iter()
        .filter(|c| matches!(c, Call::Fill(..) | Call::TextClip))
        .map(|c| matches!(c, Call::TextClip))
        .collect();
    assert_eq!(order, [false, true]);
    // A glyph past binary64 is not handed over, and joins no clip.
    let nines = "9".repeat(320);
    let huge = format!("BT /F1 {nines}.0 Tf {nines}.0 Tz 7 Tr (A) Tj ET");
    let data = page(100, huge.as_bytes(), &resources, &[]);
    let (calls, _) = record(&data);
    assert!(!calls
        .iter()
        .any(|c| matches!(c, Call::TextClip | Call::Glyph(_))));
}

#[test]
fn type3_encodings_name_and_override_each_code() {
    let procs = "/CharProcs << /A 6 0 R /x 7 0 R /g1 8 0 R >>";
    let font = |encoding: &str, more: &str| {
        format!(
            "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] {procs} \
             /Encoding {encoding} /FirstChar 65 /LastChar 66 /Widths [500 500] {more} >>"
        )
    };
    let run = |font: &str, content: &str, resources: &str| {
        let res = format!("/Font << /F1 5 0 R >> {resources}");
        let data = page(
            100,
            content.as_bytes(),
            &res,
            &[
                (5, font),
                (6, "stream:|500 0 d0 0 0 1 1 re f"),
                (7, "stream:|500 0 d0 0 0 2 2 re f"),
                (8, "stream:/Filter /Unknown|x"),
                (9, "stream:|1 beginbfchar <41> <0051> endbfchar"),
            ],
        );
        record(&data)
    };
    let fill_count = |calls: &[Call]| calls.iter().filter(|c| matches!(c, Call::Fill(..))).count();
    // A named encoding.
    let (calls, missing) = run(&font("/StandardEncoding", ""), "BT /F1 10 Tf (A) Tj ET", "");
    assert_eq!((fill_count(&calls), missing), (1, Missing::NONE));
    assert_eq!(texts(&glyphs(&calls)), "A");
    // A base encoding with differences: A by the base, B named x.
    let (calls, _) = run(
        &font(
            "<< /BaseEncoding /WinAnsiEncoding /Differences [66 /x] >>",
            "",
        ),
        "BT /F1 10 Tf (AB) Tj ET",
        "",
    );
    assert_eq!(fill_count(&calls), 2);
    assert_eq!(texts(&glyphs(&calls)), "Ax");
    // A later name replaces text and procedure: g1 has no character, and
    // its procedure does not decode.
    let (calls, missing) = run(
        &font("<< /Differences [65 /A 65 /g1] >>", ""),
        "BT /F1 10 Tf (A) Tj ET",
        "",
    );
    assert_eq!(
        (fill_count(&calls), texts(&glyphs(&calls))),
        (0, String::new())
    );
    assert_eq!(missing, Missing::TEXT);
    // /ToUnicode overrides the name's text.
    let (calls, _) = run(
        &font("<< /Differences [65 /A] >>", "/ToUnicode 9 0 R"),
        "BT /F1 10 Tf (A) Tj ET",
        "",
    );
    assert_eq!(texts(&glyphs(&calls)), "Q");
    // A matrix of seven numbers is no matrix.
    let seven = font("/StandardEncoding", "").replace("0.001 0 0]", "0.001 0 0 0]");
    let (calls, missing) = run(&seven, "BT /F1 10 Tf (A) Tj ET", "");
    assert!(glyphs(&calls).is_empty());
    assert_eq!(missing, Missing::TEXT);
    // Without its own resources, a glyph takes those it is shown with.
    let data = page(
        100,
        b"BT /F1 10 Tf (A) Tj ET",
        "/Font << /F1 5 0 R >> /ExtGState << /G << /ca 0.5 >> >>",
        &[
            (5, &font("/StandardEncoding", "")),
            (6, "stream:|500 0 d0 /G gs 0 0 1 1 re f"),
        ],
    );
    let (calls, missing) = record(&data);
    assert_eq!(missing, Missing::NONE);
    assert!(calls
        .iter()
        .any(|c| matches!(c, Call::Fill(_, _, _, colour) if colour.a == 0.5)));
}

#[test]
fn an_uncoloured_glyph_strokes_and_nests_in_its_fill_colour() {
    let red = Rgba {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    let green = Rgba {
        r: 0.0,
        g: 1.0,
        b: 0.0,
        a: 1.0,
    };
    let paints = |proc: &str, more: &[(u32, &str)]| {
        let font = type3_font("/Resources << /Font << /F1 5 0 R >> >>");
        let stream = format!("stream:|{proc}");
        let mut extra: Vec<(u32, &str)> = vec![(5, &font), (6, &stream)];
        extra.extend_from_slice(more);
        let data = page(
            100,
            b"1 0 0 rg BT /F1 10 Tf (A) Tj ET",
            "/Font << /F1 5 0 R >>",
            &extra,
        );
        let (calls, _) = record(&data);
        calls
            .iter()
            .filter_map(|c| match c {
                Call::Fill(_, _, _, colour) | Call::Stroke(_, _, _, _, colour) => Some(*colour),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // Its strokes in the fill colour.
    assert_eq!(paints("600 0 0 0 500 500 d1 0 0 1 1 re S", &[]), [red]);
    // d1 only as the first operator: not after a colour.
    assert_eq!(
        paints("0 1 0 rg 600 0 0 0 500 500 d1 0 0 1 1 re f", &[]),
        [green]
    );
    // A glyph it shows keeps its colour, whatever that glyph says.
    let nested = "600 0 0 0 500 500 d1 BT /F1 1 Tf 1 Tr (A) Tj ET";
    let colours = paints(nested, &[]);
    assert!(colours.iter().all(|&c| c == red), "{colours:?}");
}

#[test]
fn a_refusing_device_leaves_text_clips_balanced() {
    let font = type3_font("");
    let resources = format!("/Font << /F1 {HELVETICA} /T 5 0 R >>");
    let data = page(
        100,
        b"q BT /F1 10 Tf 7 Tr (AB) Tj ET 0 0 1 1 re f Q q BT /T 10 Tf (A) Tj 4 Tr /F1 10 Tf (C) Tj ET Q",
        &resources,
        &[
            (5, &font),
            (6, "stream:|600 0 d0 q 0 0 9 9 re W n 0 0 1 1 re f Q"),
        ],
    );
    super::content::every_refusal_leaves_clips_balanced(&data);
}

#[test]
fn d1_counts_after_any_operator_and_type3_gaps_are_reported() {
    let green = Rgba {
        r: 0.0,
        g: 1.0,
        b: 0.0,
        a: 1.0,
    };
    // An inline image or a compatibility section before d1: d1 is not
    // first, and the glyph keeps its own colour.
    for proc in [
        "BI /W 1 /H 1 /BPC 1 /IM true ID x EI 600 0 0 0 500 500 d1 0 1 0 rg 0 0 1 1 re f",
        "BX EX 600 0 0 0 500 500 d1 0 1 0 rg 0 0 1 1 re f",
    ] {
        let (calls, _) = type3(proc, "1 0 0 rg BT /F1 10 Tf (A) Tj ET");
        let fills: Vec<Rgba> = calls
            .iter()
            .filter_map(|c| match c {
                Call::Fill(_, _, _, colour) => Some(*colour),
                _ => None,
            })
            .collect();
        assert_eq!(fills, [green], "{proc}");
    }

    // A d1 glyph's own shading is ignored, not reported.
    let (_, missing) = type3("600 0 0 0 500 500 d1 /S sh", "BT /F1 10 Tf (A) Tj ET");
    assert_eq!(missing, Missing::NONE);
    // A base encoding this reader lacks is reported; /MissingWidth places
    // what /Widths does not give.
    let font = "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] \
                /CharProcs << /a 6 0 R >> /Encoding << /BaseEncoding /MacExpertEncoding \
                /Differences [65 /a] >> /FirstChar 65 /LastChar 65 /Widths [600] \
                /FontDescriptor << /MissingWidth 250 >> >>";
    let data = page(
        100,
        b"BT /F1 10 Tf (BA) Tj ET",
        "/Font << /F1 5 0 R >>",
        &[(5, font), (6, "stream:|600 0 d0")],
    );
    let (calls, missing) = record(&data);
    assert_eq!(missing, Missing::TEXT);
    let xs: Vec<f64> = glyphs(&calls).iter().map(|s| s.em.e).collect();
    assert_eq!(xs, [0.0, 2.5]);
    // A visible glyph that cannot be placed is reported.
    let nines = "9".repeat(320);
    let (_, missing) = type3(
        "600 0 d0",
        &format!("BT /F1 {nines}.0 Tf {nines}.0 Tz (A) Tj ET"),
    );
    assert_eq!(missing, Missing::TEXT);
}

#[test]
fn symbol_and_zapf_dingbats_read_their_built_in_encodings() {
    let symbol = "<< /Type /Font /Subtype /Type1 /BaseFont /Symbol >>";
    let (shown, missing) = show(symbol, "BT /F1 10 Tf (abp\\245\\336`) Tj ET");
    assert_eq!(missing, Missing::NONE);
    // radicalex (0x60) is a private-use piece: no character.
    assert_eq!(texts(&shown), "αβπ∞⇒");
    assert_eq!(shown[0].source, Source::Face(Face::Sans, Some('α')));
    assert_eq!(shown[5].text, "");
    // /Differences over the built-in, by Symbol's own names; a base
    // encoding replaces the built-in.
    let differences = "<< /Type /Font /Subtype /Type1 /BaseFont /Symbol /Encoding << /Differences [97 /beta /Omega] >> >>";
    let (shown, _) = show(differences, "BT /F1 10 Tf (abc) Tj ET");
    assert_eq!(texts(&shown), "βΩχ");
    let latin = "<< /Type /Font /Subtype /Type1 /BaseFont /Symbol /Encoding /WinAnsiEncoding >>";
    let (shown, _) = show(latin, "BT /F1 10 Tf (ab) Tj ET");
    assert_eq!(texts(&shown), "ab");
    let dingbats = "<< /Type /Font /Subtype /Type1 /BaseFont /ZapfDingbats >>";
    let (shown, missing) = show(dingbats, "BT /F1 10 Tf <21254875A8ACB6D5F1F0> Tj ET");
    assert_eq!(missing, Missing::NONE);
    let each: Vec<&str> = shown.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(
        each,
        [
            "\u{2701}", "\u{260e}", "\u{2605}", "\u{25c6}", "\u{2663}", "\u{2460}", "\u{2776}",
            "\u{2192}", "\u{27b1}", ""
        ]
    );
    // Symbol's names serve any font's differences.
    let helvetica = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /Differences [65 /alpha /integral] >> >>";
    let (shown, _) = show(helvetica, "BT /F1 10 Tf (AB) Tj ET");
    assert_eq!(texts(&shown), "α∫");
}

#[test]
fn actual_text_replaces_the_text_of_the_glyphs_in_its_span() {
    let each = |content: &str, resources: &str| {
        let res = format!("/Font << /F1 {HELVETICA} >> {resources}");
        let data = page(100, content.as_bytes(), &res, &[]);
        let (calls, missing) = record(&data);
        assert_eq!(missing, Missing::NONE, "{content}");
        glyphs(&calls)
            .iter()
            .map(|s| s.text.clone())
            .collect::<Vec<_>>()
    };
    // Inline: the first glyph takes the span's text, the rest none.
    assert_eq!(
        each(
            "BT /F1 10 Tf /Span << /ActualText (fi) >> BDC (ABC) Tj EMC (D) Tj ET",
            ""
        ),
        ["fi", "", "", "D"]
    );
    // UTF-16BE, UTF-8 with a bad byte, and PDFDocEncoding.
    assert_eq!(
        each(
            "BT /F1 10 Tf /Span << /ActualText <FEFF00E9D83DDE00> >> BDC (A) Tj EMC ET",
            ""
        ),
        ["é😀"]
    );
    assert_eq!(
        each(
            "BT /F1 10 Tf /Span << /ActualText <EFBBBF61FF62> >> BDC (A) Tj EMC ET",
            ""
        ),
        ["a\u{fffd}b"]
    );
    assert_eq!(
        each(
            "BT /F1 10 Tf /Span << /ActualText <93A0> >> BDC (A) Tj EMC ET",
            ""
        ),
        ["ﬁ€"]
    );
    // By a named property list.
    assert_eq!(
        each(
            "BT /F1 10 Tf /Span /P1 BDC (AB) Tj EMC ET",
            "/Properties << /P1 << /ActualText (xy) >> >>"
        ),
        ["xy", ""]
    );
    // A span within a span: the outer's text holds to its own EMC; a
    // span showing nothing gives its text to no glyph.
    assert_eq!(
        each(
            "BT /F1 10 Tf /Span << /ActualText (o) >> BDC /Span << /ActualText (i) >> BDC (A) Tj EMC (B) Tj EMC (C) Tj \
             /Span << /ActualText (lost) >> BDC EMC (D) Tj ET",
            ""
        ),
        ["o", "", "C", "D"]
    );
    // Type 3 glyphs in a span alike.
    let stream = "stream:|600 0 d0";
    let data = page(
        100,
        b"BT /F1 10 Tf /Span << /ActualText (T) >> BDC (AA) Tj EMC ET",
        "/Font << /F1 5 0 R >>",
        &[(5, &type3_font("")), (6, stream)],
    );
    let (calls, _) = record(&data);
    let texts3: Vec<String> = glyphs(&calls).iter().map(|s| s.text.clone()).collect();
    assert_eq!(texts3, ["T", ""]);
}

#[test]
fn marked_content_and_actual_text_keep_to_their_stream() {
    let run = |content: &str, form: &str| {
        let resources = format!("/Font << /F1 {HELVETICA} >> /XObject << /X 5 0 R >>");
        let stream = format!("stream:/Type /XObject /Subtype /Form /BBox [0 0 9 9]|{form}");
        let data = page(100, content.as_bytes(), &resources, &[(5, &stream)]);
        let (calls, _) = record(&data);
        glyphs(&calls)
            .iter()
            .map(|s| s.text.clone())
            .collect::<Vec<_>>()
    };
    // A form's stray EMC closes nothing of its caller's span.
    assert_eq!(
        run(
            "BT /F1 10 Tf /Span << /ActualText (x) >> BDC /X Do (AB) Tj EMC (C) Tj ET",
            "EMC"
        ),
        ["x", "", "C"]
    );
    // A span a form leaves open ends with it.
    assert_eq!(
        run(
            "/X Do BT /F1 10 Tf (A) Tj ET",
            "/Span << /ActualText (leak) >> BDC"
        ),
        ["A"]
    );
}

#[test]
fn actual_text_is_found_among_a_dictionarys_own_entries() {
    let each = |content: &str| {
        let resources = format!("/Font << /F1 {HELVETICA} >>");
        let data = page(100, content.as_bytes(), &resources, &[]);
        let (calls, _) = record(&data);
        glyphs(&calls)
            .iter()
            .map(|s| s.text.clone())
            .collect::<Vec<_>>()
    };
    // A key inside a nested array or dictionary is not the list's; an
    // escaped key is.
    assert_eq!(
        each("BT /F1 10 Tf /Span << /Other [/ActualText (wrong)] /More << /ActualText (no) >> /Actual#54ext (right) >> BDC (A) Tj EMC ET"),
        ["right"]
    );
    // An empty text gives the span's glyphs none; a BMC inside a span
    // does not end it.
    assert_eq!(
        each("BT /F1 10 Tf /Span << /ActualText () >> BDC (AB) Tj EMC (C) Tj ET"),
        ["", "", "C"]
    );
    assert_eq!(
        each("BT /F1 10 Tf /Span << /ActualText (s) >> BDC /P BMC (A) Tj EMC (B) Tj EMC (C) Tj ET"),
        ["s", "", "C"]
    );
    // PDFDocEncoding's undefined controls; UTF-16BE's odd byte and a
    // language escape.
    assert_eq!(
        each("BT /F1 10 Tf /Span << /ActualText <00417F18> >> BDC (A) Tj EMC ET"),
        ["\u{fffd}A\u{fffd}\u{2d8}"]
    );
    assert_eq!(
        each("BT /F1 10 Tf /Span << /ActualText <FEFF004142> >> BDC (A) Tj EMC ET"),
        ["A\u{fffd}"]
    );
    assert_eq!(
        each("BT /F1 10 Tf /Span << /ActualText <FEFF001B656E001B0041> >> BDC (A) Tj EMC ET"),
        ["A"]
    );
    // Over a composite font's glyphs alike.
    let (shown, _) = composite(
        "/Encoding /Identity-H",
        "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /X >>",
        &[],
        "BT /F1 10 Tf /Span << /ActualText (cjk) >> BDC <00010002> Tj EMC ET",
    );
    let texts_c: Vec<&str> = shown.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(texts_c, ["cjk", ""]);
}

#[test]
fn only_the_standard_symbol_fonts_take_their_built_in_encodings() {
    let font = |name: &str, flags: u32| {
        format!("<< /Type /Font /Subtype /Type1 /BaseFont /{name} /FontDescriptor << /Flags {flags} >> >>")
    };
    // The standard names and their aliases.
    for name in ["Symbol", "SymbolMT", "Symbol,Bold", "ABCDEF+Symbol"] {
        let (shown, missing) = show(&font(name, 4), "BT /F1 10 Tf (a) Tj ET");
        assert_eq!(
            (texts(&shown), missing),
            ("α".to_string(), Missing::NONE),
            "{name}"
        );
    }
    let (shown, _) = show(&font("ZapfDingbatsITC", 4), "BT /F1 10 Tf <808D> Tj ET");
    assert_eq!(texts(&shown), "\u{2768}\u{2775}");
    // A font whose name merely holds the word is its own, symbolic and
    // unread: approximate.
    let (shown, missing) = show(&font("NotoSansSymbols", 4), "BT /F1 10 Tf (a) Tj ET");
    assert_eq!((texts(&shown), missing), ("a".to_string(), Missing::TEXT));
    // In a Symbol font, Symbol's names are Greek; a name with no
    // character there is none, not the built-in's.
    let differences = "<< /Type /Font /Subtype /Type1 /BaseFont /Symbol /Encoding << /Differences [97 /Delta /mu /.notdef] >> >>";
    let (shown, _) = show(differences, "BT /F1 10 Tf (abc) Tj ET");
    let each: Vec<&str> = shown.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(each, ["Δ", "μ", ""]);
}

#[test]
fn budget_and_work_hold_actual_text_and_symbol_fonts() {
    let resources = "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Symbol >> >> \
                     /Properties << /P << /ActualText <FEFF0041> >> >>";
    let data = page(
        100,
        b"BT /F1 10 Tf /Span << /ActualText (inline) >> BDC (ab) Tj EMC /Span /P BDC (c) Tj EMC ET",
        resources,
        &[],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut bytes = 1;
    loop {
        let Ok(budget) = Budget::new(bytes) else {
            bytes += 1;
            continue;
        };
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(_) => {
                let each: Vec<String> = glyphs(&recorder.calls)
                    .iter()
                    .map(|s| s.text.clone())
                    .collect();
                assert_eq!(each, ["inline", "", "A"]);
                break;
            }
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        bytes += 7;
    }
    let mut work = 0;
    loop {
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(_) => break,
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        work += 1009;
    }
}

#[test]
fn stray_keys_suffixes_and_unknown_bases_are_read_as_the_store_reads_them() {
    let each = |content: &str| {
        let resources = format!("/Font << /F1 {HELVETICA} >>");
        let data = page(100, content.as_bytes(), &resources, &[]);
        let (calls, _) = record(&data);
        glyphs(&calls)
            .iter()
            .map(|s| s.text.clone())
            .collect::<Vec<_>>()
    };
    // A container or scalar where a key belongs is passed over whole.
    assert_eq!(
        each("BT /F1 10 Tf /Span << [1 /ActualText (spoof)] 2 /ActualText (real) >> BDC (A) Tj EMC ET"),
        ["real"]
    );
    // The first /ActualText decides; one that is not a string gives none.
    assert_eq!(
        each("BT /F1 10 Tf /Span << /ActualText null /ActualText (late) >> BDC (A) Tj EMC ET"),
        ["A"]
    );
    // In a Symbol font a variant of Symbol's name is Greek too.
    let symbol = "<< /Type /Font /Subtype /Type1 /BaseFont /Symbol /Encoding << /Differences [97 /Delta.alt] >> >>";
    let (shown, _) = show(symbol, "BT /F1 10 Tf (a) Tj ET");
    assert_eq!(texts(&shown), "Δ");
    // A base encoding named but unknown is no built-in: approximate, as
    // Standard's.
    let unknown =
        "<< /Type /Font /Subtype /Type1 /BaseFont /Symbol /Encoding /MacExpertEncoding >>";
    let (shown, missing) = show(unknown, "BT /F1 10 Tf (a) Tj ET");
    assert_eq!((texts(&shown), missing), ("a".to_string(), Missing::TEXT));
}

/// Where each TrueType glyph's program was, as a device is handed it.
#[derive(Default)]
struct Programs(Vec<(usize, usize)>);

impl crate::Device for Programs {
    fn fill(
        &mut self,
        _: &[crate::Segment],
        _: crate::FillRule,
        _: &Matrix,
        _: Rgba,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn stroke(
        &mut self,
        _: &[crate::Segment],
        _: &crate::Line<'_>,
        _: &Matrix,
        _: Rgba,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn push_clip(
        &mut self,
        _: &[crate::Segment],
        _: crate::FillRule,
        _: &Matrix,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn pop_clip(&mut self) -> Result<(), Error> {
        Ok(())
    }
    fn image(&mut self, _: &crate::Image<'_>, _: &Matrix) -> Result<(), Error> {
        Ok(())
    }
    fn glyph(&mut self, glyph: &crate::Glyph<'_>) -> Result<(), Error> {
        if let crate::GlyphSource::TrueType { program, .. } = glyph.source {
            self.0.push((program.as_ptr() as usize, program.len()));
        }
        Ok(())
    }
    fn push_text_clip(&mut self) -> Result<(), Error> {
        Ok(())
    }
    fn begin_group(&mut self, _: Option<[f64; 4]>, _: &Matrix, _: f32) -> Result<(), Error> {
        Ok(())
    }
    fn shade(&mut self, _: crate::Area<'_>, _: &crate::Shading<'_>) -> Result<(), Error> {
        Ok(())
    }
    fn end_group(&mut self) -> Result<(), Error> {
        Ok(())
    }
    fn advance(&mut self, face: Face, scalar: char) -> f64 {
        super::content::half_em(face, scalar)
    }
}

/// A device may key what it keeps of a program on where it is
/// (DESIGN.md §6.4): each font read is kept until the page ends, so a
/// program decoded into the page's storage stays where it is, and two
/// decoded apart are at two places.
#[test]
fn a_programs_bytes_stay_where_they_are_for_the_page() {
    let hex = |bytes: &[u8]| -> Vec<u8> {
        let mut out: Vec<u8> = bytes
            .iter()
            .flat_map(|b| format!("{b:02x}").into_bytes())
            .collect();
        out.push(b'>');
        out
    };
    let (one, two) = (program(16, &[]), program(32, &[]));
    let (one_hex, two_hex) = (hex(&one), hex(&two));
    let font = |descriptor: u32| {
        format!(
            "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Arial /FirstChar 65 \
             /LastChar 65 /Widths [500] /FontDescriptor {descriptor} 0 R >>"
        )
    };
    let (f1, f2) = (font(6), font(9));
    let d1 = "<< /Type /FontDescriptor /Flags 32 /FontFile2 7 0 R >>";
    let d2 = "<< /Type /FontDescriptor /Flags 32 /FontFile2 10 0 R >>";
    let s1 = format!("/Length1 {} /Filter /ASCIIHexDecode", one.len());
    let s2 = format!("/Length1 {} /Filter /ASCIIHexDecode", two.len());
    let data = doc(
        b"BT /F1 1 Tf (AA) Tj /F2 1 Tf (A) Tj /F1 1 Tf (A) Tj ET \
          BT /F2 1 Tf (A) Tj ET /Fm Do",
        "/Font << /F1 5 0 R /F2 8 0 R >> /XObject << /Fm 11 0 R >>",
        &[
            (5, &f1, None),
            (6, d1, None),
            (7, &s1, Some(&one_hex)),
            (8, &f2, None),
            (9, d2, None),
            (10, &s2, Some(&two_hex)),
            // A form naming F1 by its own resources: the same font.
            (
                11,
                "/Type /XObject /Subtype /Form /BBox [0 0 8 8] /Resources << /Font << /F1 5 0 R >> >>",
                Some(b"BT /F1 1 Tf (A) Tj ET"),
            ),
        ],
    );
    let mut programs = Programs::default();
    super::content::draw(&data, &mut programs).unwrap();
    let seen = programs.0;
    assert_eq!(seen.len(), 6);
    let (a, b) = (seen[0], seen[2]);
    assert_eq!((a.1, b.1), (one.len(), two.len()));
    assert_ne!(a.0, b.0);
    assert_eq!(seen, [a, a, b, a, b, a]);
}
