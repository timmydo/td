//! Pages written here byte by byte and painted into tiles: each
//! primitive held to the pixels it covers, the page's turn and the tile's
//! place, and every bound refused by name.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::atomic::{AtomicBool, Ordering};

use td_alloc::Budget;
use td_pdf::{Document, Effort, Face};
use td_pdf_paint::{draw_list, draw_tile, extent, Drawn, Error, Faces, List, Request, Tile};

/// A document writer that records where each object starts.
struct Pdf {
    out: Vec<u8>,
    offsets: Vec<(u32, usize)>,
}

impl Pdf {
    fn new() -> Self {
        Self {
            out: b"%PDF-1.7\n".to_vec(),
            offsets: Vec::new(),
        }
    }

    fn obj(&mut self, num: u32, body: &[u8]) -> &mut Self {
        self.offsets.push((num, self.out.len()));
        self.out
            .extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        self.out.extend_from_slice(body);
        self.out.extend_from_slice(b"\nendobj\n");
        self
    }

    fn stream(&mut self, num: u32, dict: &str, data: &[u8]) -> &mut Self {
        let mut body = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(b"\nendstream");
        self.obj(num, &body)
    }

    fn finish(mut self) -> Vec<u8> {
        let at = self.out.len();
        self.offsets.sort();
        let max = self.offsets.last().map_or(0, |e| e.0);
        let mut text = format!("xref\n0 {}\n0000000000 65535 f\r\n", max + 1);
        for num in 1..=max {
            match self.offsets.iter().find(|e| e.0 == num) {
                Some((_, offset)) => text += &format!("{offset:010} 00000 n\r\n"),
                None => text += "0000000000 00000 f\r\n",
            }
        }
        text += &format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n",
            max + 1
        );
        self.out.extend_from_slice(text.as_bytes());
        self.out
    }
}

/// One page, 100 by 100 unless `page` says more, its content `content`,
/// its resources `resources`, and objects from 5 on.
fn doc(
    page: &str,
    content: &[u8],
    resources: &str,
    extra: &[(u32, &str, Option<&[u8]>)],
) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.obj(1, b"<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj(
            3,
            format!(
                "<< /Type /Page /Parent 2 0 R {page} {media} \
                 /Resources << {resources} >> /Contents 4 0 R >>",
                // The default box only where the page names none.
                media = if page.contains("/MediaBox") {
                    ""
                } else {
                    "/MediaBox [0 0 100 100]"
                }
            )
            .as_bytes(),
        )
        .stream(4, "", content);
    for (num, dict, data) in extra {
        match data {
            Some(data) => pdf.stream(*num, dict, data),
            None => pdf.obj(*num, dict.as_bytes()),
        };
    }
    pdf.finish()
}

const BIG: u64 = 1 << 40;

/// The tile `tile` of the document's first page at `scale`, painted with
/// `budget` bytes and `work` units of the painter's own.
fn paint_with(
    data: &[u8],
    scale: f64,
    tile: Tile,
    faces: &Faces<'_>,
    budget: usize,
    work: u64,
    cancel: &AtomicBool,
) -> (Result<Drawn, Error>, Vec<u8>) {
    let document = Budget::new(64 << 20).unwrap();
    let open = AtomicBool::new(false);
    let mut effort = Effort::new(BIG, &open);
    let mut doc = Document::open(data, &document, 16 << 20, &mut effort).unwrap();
    let page = doc.page(0).unwrap();
    let budget = Budget::new(budget).unwrap();
    let request = Request {
        page: &page,
        scale,
        tile,
        faces,
        budget: &budget,
        stream_limit: 16 << 20,
        work,
        cancel,
    };
    let mut out = vec![0u8; tile.width * tile.height * 4];
    let mut effort = Effort::new(BIG, cancel);
    let result = draw_tile(&mut doc, &request, &mut effort, &mut out);
    (result, out)
}

/// A 100 by 100 page at scale 1, whole.
fn paint(data: &[u8]) -> Picture {
    paint_tile(data, 1.0, whole(100, 100))
}

/// The tile painted from the document, held to the same tile painted
/// from the page's display list: every pixel test holds the list too.
fn paint_tile(data: &[u8], scale: f64, tile: Tile) -> Picture {
    let cancel = AtomicBool::new(false);
    let faces = Faces::none();
    let (result, out) = paint_with(data, scale, tile, &faces, 64 << 20, BIG, &cancel);
    let drawn = result.unwrap();
    let (listed, from_list) = paint_listed(data, scale, tile, &faces);
    assert_eq!(listed, drawn, "the list met what the page met");
    assert!(from_list == out, "the list paints the page's pixels");
    Picture {
        width: tile.width,
        out,
        drawn,
    }
}

/// The tile painted from the page's display list, recorded once.
fn paint_listed(data: &[u8], scale: f64, tile: Tile, faces: &Faces<'_>) -> (Drawn, Vec<u8>) {
    let document = Budget::new(64 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = Effort::new(BIG, &cancel);
    let mut doc = Document::open(data, &document, 16 << 20, &mut effort).unwrap();
    let page = doc.page(0).unwrap();
    let lists = Budget::new(64 << 20).unwrap();
    let scratch = Budget::new(64 << 20).unwrap();
    let list = List::record(
        &mut doc,
        &page,
        faces,
        &lists,
        &scratch,
        16 << 20,
        &mut effort,
    )
    .unwrap()
    .expect("the list fits");
    drop(doc);
    let budget = Budget::new(64 << 20).unwrap();
    let request = Request {
        page: &page,
        scale,
        tile,
        faces,
        budget: &budget,
        stream_limit: 16 << 20,
        work: BIG,
        cancel: &cancel,
    };
    let mut out = vec![0u8; tile.width * tile.height * 4];
    let drawn = draw_list(&list, &request, &mut out).unwrap();
    (drawn, out)
}

fn whole(width: usize, height: usize) -> Tile {
    Tile {
        left: 0,
        top: 0,
        width,
        height,
    }
}

struct Picture {
    width: usize,
    out: Vec<u8>,
    drawn: Drawn,
}

impl Picture {
    /// Red, green, blue and alpha at a pixel.
    fn at(&self, x: usize, y: usize) -> [u8; 4] {
        let i = (y * self.width + x) * 4;
        let p = &self.out[i..i + 4];
        [p[2], p[1], p[0], p[3]]
    }
}

const WHITE: [u8; 4] = [255, 255, 255, 255];
const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];

#[test]
fn a_fill_covers_its_rectangle_from_the_top_left() {
    let page = paint(&doc("", b"1 0 0 rg 10 10 30 30 re f", "", &[]));
    // User y 10..40 is pixel rows 60..90.
    assert_eq!(page.at(20, 70), RED);
    assert_eq!(page.at(20, 20), WHITE);
    assert_eq!(page.at(5, 70), WHITE);
    assert_eq!(page.at(10, 60), RED);
    assert_eq!(page.at(39, 89), RED);
    assert_eq!(page.at(40, 70), WHITE);
    assert_eq!(page.drawn, Drawn::default());
}

#[test]
fn an_edge_within_a_pixel_covers_it_in_part() {
    let page = paint(&doc("", b"0 g 10.5 0 20 100 re f", "", &[]));
    let edge = page.at(10, 50);
    assert!(edge[0] > 100 && edge[0] < 155, "{edge:?}");
    assert_eq!(page.at(11, 50), BLACK);
}

#[test]
fn a_page_turns_by_its_rotation() {
    // A square in the page's bottom left corner.
    let content = b"1 0 0 rg 0 0 20 20 re f";
    let at = |rotate: u16| {
        let page = paint(&doc(&format!("/Rotate {rotate}"), content, "", &[]));
        [(5, 95), (95, 95), (95, 5), (5, 5)].map(|(x, y)| page.at(x, y) == RED)
    };
    // Bottom left, then turned clockwise: top left, top right, bottom
    // right.
    assert_eq!(at(0), [true, false, false, false]);
    assert_eq!(at(90), [false, false, false, true]);
    assert_eq!(at(180), [false, false, true, false]);
    assert_eq!(at(270), [false, true, false, false]);
}

#[test]
fn a_tile_is_its_part_of_the_whole_page() {
    let data = doc(
        "/MediaBox [0 0 300 200] /Rotate 90",
        b"1 0 0 rg 10 20 30 40 re f 0 0 1 RG 3 w 0 0 m 300 200 l S",
        "",
        &[],
    );
    let page = paint_with_page(&data);
    let (w, h) = page.0;
    assert_eq!((w, h), (400, 600));
    let whole = paint_tile(&data, 2.0, whole(400, 600));
    let part = paint_tile(
        &data,
        2.0,
        Tile {
            left: 100,
            top: 250,
            width: 64,
            height: 48,
        },
    );
    for y in 0..48 {
        for x in 0..64 {
            assert_eq!(part.at(x, y), whole.at(x + 100, y + 250), "{x} {y}");
        }
    }
}

/// The page's extent at scale 2.
fn paint_with_page(data: &[u8]) -> ((usize, usize),) {
    let budget = Budget::new(64 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = Effort::new(BIG, &cancel);
    let doc = Document::open(data, &budget, 16 << 20, &mut effort).unwrap();
    let (w, h) = extent(&doc.page(0).unwrap(), 2.0);
    ((w as usize, h as usize),)
}

#[test]
fn a_stroke_and_a_hairline_draw_their_lines() {
    let page = paint(&doc(
        "",
        b"0 0 1 RG 4 w 10 50 m 90 50 l S 0 w 50.5 10 m 50.5 30 l S",
        "",
        &[],
    ));
    assert_eq!(page.at(50, 50), BLUE);
    assert_eq!(page.at(50, 52), WHITE);
    assert_eq!(page.at(50, 80), BLUE);
    assert_eq!(page.at(51, 80), WHITE);
}

#[test]
fn a_dashed_stroke_leaves_its_gaps() {
    let page = paint(&doc("", b"4 w [10 10] 0 d 0 50 m 100 50 l S", "", &[]));
    assert_eq!(page.at(5, 50), BLACK);
    assert_eq!(page.at(15, 50), WHITE);
    assert_eq!(page.at(25, 50), BLACK);
}

#[test]
fn clips_nest_and_unwind() {
    let page = paint(&doc(
        "",
        b"q 0 0 50 100 re W n q 0 0 100 50 re W n 1 0 0 rg 0 0 100 100 re f Q \
          0 0 1 rg 0 50 100 50 re f Q 0 g 90 90 10 10 re f",
        "",
        &[],
    ));
    // Red only in the bottom left quarter; blue in the top left; the
    // last fill unclipped.
    assert_eq!(page.at(20, 80), RED);
    assert_eq!(page.at(70, 80), WHITE);
    assert_eq!(page.at(20, 20), BLUE);
    assert_eq!(page.at(70, 20), WHITE);
    assert_eq!(page.at(95, 5), BLACK);
}

#[test]
fn an_even_odd_clip_leaves_a_hole() {
    let page = paint(&doc(
        "",
        b"0 0 100 100 re 25 25 50 50 re W* n 1 0 0 rg 0 0 100 100 re f",
        "",
        &[],
    ));
    assert_eq!(page.at(50, 50), WHITE);
    assert_eq!(page.at(10, 10), RED);
}

#[test]
fn a_group_is_composited_at_its_alpha() {
    let page = paint(&doc(
        "",
        b"/G gs /X Do",
        "/ExtGState << /G << /ca 0.5 >> >> /XObject << /X 5 0 R >>",
        &[(
            5,
            "/Type /XObject /Subtype /Form /BBox [0 0 50 100] /Group << /S /Transparency >>",
            Some(b"1 0 0 rg 0 0 100 100 re f 1 0 0 rg 0 0 100 100 re f"),
        )],
    ));
    // Drawn twice inside the group, at full opacity there; the group at
    // half over white.
    let blended = page.at(20, 50);
    assert_eq!(blended[0], 255);
    assert!((127..=129).contains(&blended[1]), "{blended:?}");
    assert_eq!(page.at(70, 50), WHITE);
}

#[test]
fn a_translucent_fill_blends_over_the_page() {
    let page = paint(&doc(
        "",
        b"/G gs 0 0 1 rg 0 0 100 100 re f",
        "/ExtGState << /G << /ca 0.25 >> >>",
        &[],
    ));
    let [r, _, b, a] = page.at(50, 50);
    assert_eq!((b, a), (255, 255));
    assert!((190..=192).contains(&r), "{r}");
}

#[test]
fn an_image_is_drawn_with_its_top_row_up() {
    let mut content = b"q 100 0 0 100 0 0 cm BI /W 2 /H 2 /CS /RGB /BPC 8 ID\n".to_vec();
    content.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0]);
    content.extend_from_slice(b"\nEI Q");
    let page = paint(&doc("", &content, "", &[]));
    assert_eq!(page.at(25, 25), RED);
    assert_eq!(page.at(75, 25), [0, 255, 0, 255]);
    assert_eq!(page.at(25, 75), BLUE);
    assert_eq!(page.at(75, 75), BLACK);
}

#[test]
fn an_image_under_a_flat_transform_is_skipped() {
    let mut content = b"q 0 0 0 0 0 0 cm BI /W 1 /H 1 /CS /G /BPC 8 ID\n".to_vec();
    content.extend_from_slice(&[0]);
    content.extend_from_slice(b"\nEI Q");
    let page = paint(&doc("", &content, "", &[]));
    assert_eq!(page.drawn.skipped, 1);
    assert_eq!(page.at(0, 99), WHITE);
}

#[test]
fn an_axial_shading_fills_the_clip() {
    let page = paint(&doc(
        "",
        b"q 0 0 100 50 re W n /S sh Q",
        "/Shading << /S << /ShadingType 2 /ColorSpace /DeviceGray /Coords [0 0 100 0] \
         /Function << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >> >> >>",
        &[],
    ));
    let mid = page.at(50, 75);
    assert!((120..=135).contains(&mid[0]), "{mid:?}");
    assert!(page.at(5, 75)[0] < 20);
    assert!(page.at(95, 75)[0] > 235);
    assert_eq!(page.at(50, 25), WHITE);
}

fn u16be(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// A TrueType program of 1000 units to the em and four glyphs: 1 a
/// square from (100, 0) to (900, 700) of on-curve points; 2 a lozenge of
/// four off-curve points, (500, 0), (900, 350), (500, 700) and
/// (100, 350), its curves through their midpoints; 3 a triangle on
/// (100, 0) and (900, 0) whose apex, (500, 700), is off the curve, so it
/// rises to 350. Codes 0x41 to 0x43 map to them by a (1,0) cmap; as a
/// `face`, by a (3,1) one too, with `hhea` and `hmtx` advancing each 600.
fn square_program() -> Vec<u8> {
    program(false)
}

fn program(face: bool) -> Vec<u8> {
    // A contour's points as on-curve flags and long deltas.
    let simple = |points: &[(i16, i16, bool)]| {
        let mut glyph = Vec::new();
        for v in [1i16, 0, 0, 1000, 1000] {
            u16be(&mut glyph, v as u16);
        }
        u16be(&mut glyph, points.len() as u16 - 1);
        u16be(&mut glyph, 0);
        for &(_, _, on) in points {
            glyph.push(u8::from(on));
        }
        let (mut x, mut y) = (0i16, 0i16);
        for &(px, _, _) in points {
            u16be(&mut glyph, (px - x) as u16);
            x = px;
        }
        for &(_, py, _) in points {
            u16be(&mut glyph, (py - y) as u16);
            y = py;
        }
        glyph
    };
    let mut glyf = Vec::new();
    let mut loca = vec![0u16, 0];
    for glyph in [
        simple(&[
            (100, 0, true),
            (900, 0, true),
            (900, 700, true),
            (100, 700, true),
        ]),
        simple(&[
            (500, 0, false),
            (900, 350, false),
            (500, 700, false),
            (100, 350, false),
        ]),
        simple(&[(100, 0, true), (900, 0, true), (500, 700, false)]),
    ] {
        glyf.extend_from_slice(&glyph);
        while glyf.len() % 4 != 0 {
            glyf.push(0);
        }
        loca.push((glyf.len() / 2) as u16);
    }
    let mut location = Vec::new();
    for v in loca {
        u16be(&mut location, v);
    }
    let mut head = vec![0u8; 54];
    head[12..16].copy_from_slice(&0x5f0f_3cf5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut maxp = vec![0, 0, 0x50, 0];
    u16be(&mut maxp, 4);
    let mut cmap = Vec::new();
    let subtables: u16 = if face { 2 } else { 1 };
    for v in [0u16, subtables, 1, 0, 0, 4 + 8 * subtables] {
        u16be(&mut cmap, v);
    }
    if face {
        cmap.extend_from_slice(&[0, 3, 0, 1]);
        u16be(&mut cmap, 0);
        u16be(&mut cmap, 4 + 8 * subtables + 262);
    }
    for v in [0u16, 262, 0] {
        u16be(&mut cmap, v);
    }
    let mut ids = [0u8; 256];
    ids[0x41] = 1;
    ids[0x42] = 2;
    ids[0x43] = 3;
    cmap.extend_from_slice(&ids);
    if face {
        // Format 4: 0x41 to 0x43 onto glyphs 1 to 3, and the last segment.
        let delta = (1i32 - 0x41) as i16 as u16;
        for v in [
            4u16, 32, 0, 4, 4, 1, 0, 0x43, 0xffff, 0, 0x41, 0xffff, delta, 1, 0, 0,
        ] {
            u16be(&mut cmap, v);
        }
    }
    let mut tables: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"cmap", cmap),
        (b"glyf", glyf),
        (b"head", head),
        (b"loca", location),
        (b"maxp", maxp),
    ];
    if face {
        let mut hhea = vec![0, 1, 0, 0];
        for v in [800i16, -200, 0] {
            u16be(&mut hhea, v as u16);
        }
        hhea.resize(34, 0);
        u16be(&mut hhea, 4);
        let mut hmtx = Vec::new();
        for _ in 0..4 {
            u16be(&mut hmtx, 600);
            u16be(&mut hmtx, 0);
        }
        tables.push((b"hhea", hhea));
        tables.push((b"hmtx", hmtx));
    }
    tables.sort_by_key(|(tag, _)| **tag);
    let mut out = vec![0, 1, 0, 0];
    u16be(&mut out, tables.len() as u16);
    out.extend_from_slice(&[0; 6]);
    let mut body = Vec::new();
    for (tag, table) in &tables {
        out.extend_from_slice(*tag);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&((12 + 16 * tables.len() + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(&(table.len() as u32).to_be_bytes());
        body.extend_from_slice(table);
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }
    out.extend_from_slice(&body);
    out
}

fn text(content: &[u8], program: &[u8]) -> Vec<u8> {
    doc(
        "",
        content,
        "/Font << /F1 5 0 R >>",
        &[
            (
                5,
                "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Square /FirstChar 65 \
                 /LastChar 65 /Widths [1000] /FontDescriptor 6 0 R >>",
                None,
            ),
            (
                6,
                "<< /Type /FontDescriptor /Flags 4 /FontFile2 7 0 R >>",
                None,
            ),
            (7, "", Some(program)),
        ],
    )
}

#[test]
fn an_embedded_glyph_is_filled_by_its_outline() {
    let page = paint(&text(b"BT /F1 100 Tf 0 0 Td (A) Tj ET", &square_program()));
    // The square's 100..900 by 0..700 units at 100 to the em: pixels
    // 10..90 across, rows 30..100.
    assert_eq!(page.at(50, 60), BLACK);
    assert_eq!(page.at(50, 20), WHITE);
    assert_eq!(page.at(5, 60), WHITE);
    assert_eq!(page.at(95, 60), WHITE);
    assert_eq!(page.drawn.skipped, 0);
}

#[test]
fn clipping_text_clips_what_follows_to_its_glyphs() {
    let page = paint(&text(
        b"BT 7 Tr /F1 100 Tf 0 0 Td (A) Tj ET 1 0 0 rg 0 0 100 100 re f",
        &square_program(),
    ));
    assert_eq!(page.at(50, 60), RED);
    assert_eq!(page.at(50, 20), WHITE);
    assert_eq!(page.at(5, 60), WHITE);
}

#[test]
fn a_glyph_whose_program_does_not_read_is_skipped() {
    let page = paint(&text(b"BT /F1 100 Tf 0 0 Td (A) Tj ET", b"not a font"));
    assert_eq!(page.at(50, 60), WHITE);
    assert!(page.drawn.skipped >= 1);
}

#[test]
fn a_substitute_face_draws_by_the_face_and_advances_by_it() {
    let face = program(true);
    let faces = Faces::new(Some(&face), None, None);
    // Serif and Mono stand in by Sans, which is all there is.
    assert_eq!(faces.advance(Face::Sans, 'A'), 0.6);
    assert_eq!(faces.advance(Face::Serif, 'A'), 0.6);
    assert_eq!(faces.advance(Face::Mono, 'Z'), 0.5);
    let cancel = AtomicBool::new(false);
    let tile = whole(100, 100);
    for font in ["Helvetica", "Times-Roman"] {
        let data = doc(
            "",
            b"BT /F1 50 Tf 10 10 Td (AA) Tj ET",
            &format!("/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /{font} >> >>"),
            &[],
        );
        let (result, out) = paint_with(&data, 1.0, tile, &faces, 64 << 20, BIG, &cancel);
        let page = Picture {
            width: 100,
            out,
            drawn: result.unwrap(),
        };
        assert_eq!(page.drawn.skipped, 0, "{font}");
        // Recorded, its advances are the faces' too.
        let (listed, from_list) = paint_listed(&data, 1.0, tile, &faces);
        assert_eq!(listed, page.drawn, "{font}");
        assert!(from_list == page.out, "{font}");
        // The square, 5 to 45 across at 50 to the em from 10, rows 55
        // to 90; the second 30 further, by the face's advance.
        assert_eq!(page.at(35, 72), BLACK, "{font}");
        assert_eq!(page.at(65, 72), BLACK, "{font}");
        assert_eq!(page.at(12, 72), WHITE, "{font}");
        assert_eq!(page.at(35, 50), WHITE, "{font}");
    }
    // A face that does not read draws nothing, each glyph skipped.
    let program = square_program();
    let unread = Faces::new(Some(&program), None, None);
    assert_eq!(unread.advance(Face::Sans, 'A'), 0.5);
    let data = doc(
        "",
        b"BT /F1 50 Tf 10 10 Td (A) Tj ET",
        "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>",
        &[],
    );
    let (result, _) = paint_with(&data, 1.0, tile, &unread, 64 << 20, BIG, &cancel);
    assert_eq!(result.unwrap().skipped, 1);
}

#[test]
fn quadratic_contours_curve_through_their_midpoints() {
    // The lozenge: its middle covered, a corner of its box not.
    let page = paint(&text(b"BT /F1 100 Tf 0 0 Td (B) Tj ET", &square_program()));
    assert_eq!(page.at(50, 65), BLACK);
    assert_eq!(page.at(12, 97), WHITE);
    assert_eq!(page.at(88, 67), WHITE);
    // The triangle's apex off the curve: it rises to half its height.
    let page = paint(&text(b"BT /F1 100 Tf 0 0 Td (C) Tj ET", &square_program()));
    assert_eq!(page.at(50, 70), BLACK);
    assert_eq!(page.at(50, 60), WHITE);
}

#[test]
fn a_stroked_glyph_draws_its_outline() {
    let page = paint(&text(
        b"BT 1 Tr 2 w /F1 100 Tf 0 0 Td (A) Tj ET",
        &square_program(),
    ));
    // The square's left side at 10 and its top at row 30, inside empty.
    assert_eq!(page.at(10, 60), BLACK);
    assert_eq!(page.at(50, 30), BLACK);
    assert_eq!(page.at(50, 60), WHITE);
}

#[test]
fn a_shading_pattern_fills_and_strokes() {
    let page = paint(&doc(
        "",
        b"/Pattern cs /P scn 0 0 100 50 re f /Pattern CS /P SCN 10 w 0 75 m 100 75 l S",
        "/Pattern << /P << /PatternType 2 /Shading << /ShadingType 2 /ColorSpace \
         /DeviceGray /Coords [0 0 100 0] /Function << /FunctionType 2 /Domain [0 1] \
         /C0 [0] /C1 [1] /N 1 >> >> >> >>",
        &[],
    ));
    for row in [75, 25] {
        let mid = page.at(50, row);
        assert!((120..=135).contains(&mid[0]), "{row}: {mid:?}");
        assert!(page.at(5, row)[0] < 20, "{row}");
    }
    assert_eq!(page.at(50, 40), WHITE);
}

#[test]
fn a_group_within_a_clip_is_clipped_once() {
    // Two opaque fills inside the group, the group within a clip whose
    // edge halves column 50: that column is half the group's red, as the
    // group composited through the clip, not the clip's coverage twice.
    let page = paint(&doc(
        "",
        b"q 0 0 50.5 100 re W n /X Do Q",
        "/XObject << /X 5 0 R >>",
        &[(
            5,
            "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Group << /S /Transparency >>",
            Some(b"1 0 0 rg 0 0 100 100 re f 0 0 100 100 re f"),
        )],
    ));
    let edge = page.at(50, 50);
    assert_eq!(edge[0], 255);
    assert!((120..=136).contains(&edge[1]), "{edge:?}");
    assert_eq!(page.at(49, 50), RED);
    assert_eq!(page.at(51, 50), WHITE);
}

#[test]
fn a_tile_outside_the_bounds_is_refused() {
    let data = doc("", b"", "", &[]);
    let cancel = AtomicBool::new(false);
    let faces = Faces::none();
    for (scale, tile) in [
        (1.0, whole(0, 10)),
        (1.0, whole(4096, 1)),
        (0.0, whole(10, 10)),
        (f64::NAN, whole(10, 10)),
        (100.0, whole(10, 10)),
    ] {
        let (result, _) = paint_with(&data, scale, tile, &faces, 1 << 20, BIG, &cancel);
        assert_eq!(result.unwrap_err(), Error::Tile);
    }
}

/// A page of every primitive: fills, strokes, clips, a group, an image,
/// a shading and clipping text.
fn busy() -> Vec<u8> {
    let mut content = b"q 0 0 60 100 re W n 1 0 0 rg 0 0 100 100 re f Q \
        2 w [3 2] 0 d 0 0 1 RG 0 0 m 100 100 l S [] 0 d \
        /G gs /X Do q 0 0 100 30 re W n /S sh Q \
        q 50 0 0 50 25 25 cm BI /W 2 /H 1 /CS /G /BPC 8 ID\n"
        .to_vec();
    content.extend_from_slice(&[0, 200]);
    content.extend_from_slice(b"\nEI Q BT 7 Tr /F1 60 Tf 0 0 Td (A) Tj ET 0 g 0 0 100 100 re f");
    doc(
        "",
        &content,
        "/ExtGState << /G << /ca 0.5 >> >> /XObject << /X 5 0 R >> /Font << /F1 8 0 R >> \
         /Shading << /S << /ShadingType 3 /ColorSpace /DeviceRGB /Coords [50 50 0 50 50 40] \
         /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >> >>",
        &[
            (
                5,
                "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Group << /S /Transparency >>",
                Some(b"q 0 0 1 rg 10 10 80 80 re f Q"),
            ),
            (
                8,
                "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Square /FirstChar 65 \
                 /LastChar 65 /Widths [1000] /FontDescriptor 9 0 R >>",
                None,
            ),
            (
                9,
                "<< /Type /FontDescriptor /Flags 4 /FontFile2 10 0 R >>",
                None,
            ),
            (10, "", Some(&square_program())),
        ],
    )
}

#[test]
fn every_budget_short_of_a_busy_page_is_refused_by_name() {
    let data = busy();
    let cancel = AtomicBool::new(false);
    let faces = Faces::none();
    let tile = whole(100, 100);
    // Below the rasterizer's scratch, which is charged first, coarsely;
    // past it, every 64 bytes, through the page's own charges.
    let scratch = td_coverage::coverage::Rasterizer::new()
        .with_edge_limit(td_pdf_paint::MAX_EDGES)
        .scratch_bound(100);
    let mut budget = 256usize;
    let mut fine = 0;
    loop {
        let (result, _) = paint_with(&data, 1.0, tile, &faces, budget, BIG, &cancel);
        match result {
            Ok(_) => break,
            Err(Error::Pdf(td_pdf::Error::Resources)) => {}
            Err(other) => panic!("{budget}: {other:?}"),
        }
        budget = if budget < scratch {
            (budget + 1 + budget / 64).min(scratch)
        } else {
            fine += 1;
            budget + 64
        };
        assert!(budget < 64 << 20);
    }
    assert!(
        fine > 100,
        "the page's own charges were stepped through: {fine}"
    );
}

#[test]
fn the_painters_work_running_out_is_refused_by_name() {
    let data = busy();
    let cancel = AtomicBool::new(false);
    let faces = Faces::none();
    let tile = whole(100, 100);
    let mut work = 0u64;
    loop {
        let (result, _) = paint_with(&data, 1.0, tile, &faces, 64 << 20, work, &cancel);
        match result {
            Ok(drawn) => {
                assert_eq!(drawn.skipped, 0);
                break;
            }
            Err(Error::Pdf(td_pdf::Error::Work)) => {}
            Err(other) => panic!("{work}: {other:?}"),
        }
        work += 1 + work / 16;
        assert!(work < 1 << 32);
    }
}

#[test]
fn cancel_stops_the_tile() {
    let cancel = AtomicBool::new(true);
    let (result, _) = paint_with(
        &busy(),
        1.0,
        whole(10, 10),
        &Faces::none(),
        64 << 20,
        BIG,
        &cancel,
    );
    assert_eq!(result.unwrap_err(), Error::Pdf(td_pdf::Error::Cancelled));
    cancel.store(false, Ordering::Relaxed);
}

#[test]
fn mutated_pages_paint_or_refuse_without_panicking() {
    let data = busy();
    let cancel = AtomicBool::new(false);
    let faces = Faces::none();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..300 {
        let mut copy = data.clone();
        for _ in 0..4 {
            let at = (next() as usize) % copy.len();
            copy[at] = next() as u8;
        }
        let document = Budget::new(16 << 20).unwrap();
        let mut effort = Effort::new(1 << 24, &cancel);
        let Ok(mut doc) = Document::open(&copy, &document, 1 << 20, &mut effort) else {
            continue;
        };
        let Some(page) = doc.page(0) else {
            continue;
        };
        let budget = Budget::new(16 << 20).unwrap();
        let request = Request {
            page: &page,
            scale: 1.0,
            tile: whole(64, 64),
            faces: &faces,
            budget: &budget,
            stream_limit: 1 << 20,
            work: 1 << 24,
            cancel: &cancel,
        };
        let mut out = vec![0u8; 64 * 64 * 4];
        let _ = draw_tile(&mut doc, &request, &mut effort, &mut out);
    }
}

#[test]
fn every_cell_painted_is_paid_for() {
    // One shading over the whole 100 by 100 tile: four units a cell, so
    // less than 40 000 cannot pay for it, whatever td-coverage charged.
    let data = doc(
        "",
        b"/S sh",
        "/Shading << /S << /ShadingType 2 /ColorSpace /DeviceGray /Coords [0 0 100 0] \
         /Function << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >> >> >>",
        &[],
    );
    let cancel = AtomicBool::new(false);
    let faces = Faces::none();
    let tile = whole(100, 100);
    let (result, _) = paint_with(&data, 1.0, tile, &faces, 64 << 20, 39_000, &cancel);
    assert_eq!(result.unwrap_err(), Error::Pdf(td_pdf::Error::Work));
    let (result, _) = paint_with(&data, 1.0, tile, &faces, 64 << 20, 60_000, &cancel);
    assert!(result.is_ok());
    // A clip and a group each pay for the tile's pixels they clear.
    for content in [&b"0 0 1 1 re W n"[..], b"/X Do"] {
        let data = doc(
            "",
            content,
            "/XObject << /X 5 0 R >>",
            &[(
                5,
                "/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Group << /S /Transparency >>",
                Some(b""),
            )],
        );
        let (result, _) = paint_with(&data, 1.0, tile, &faces, 64 << 20, 9_000, &cancel);
        assert_eq!(result.unwrap_err(), Error::Pdf(td_pdf::Error::Work));
    }
}

#[test]
fn a_crop_box_off_the_origin_and_a_user_unit_place_the_page() {
    // A crop box from (50, 50) to (150, 100) at two points a unit, red
    // over its lower half: the tile shows it from its own corner, at
    // twice the size, under each turn.
    let content = b"1 0 0 rg 50 50 100 25 re f";
    for (rotate, at) in [
        (0, (100, 75)),
        (90, (25, 100)),
        (180, (100, 25)),
        (270, (75, 100)),
    ] {
        let page = format!(
            "/MediaBox [0 0 200 200] /CropBox [50 50 150 100] /UserUnit 2 /Rotate {rotate}"
        );
        let data = doc(&page, content, "", &[]);
        let (w, h) = if rotate % 180 == 0 {
            (200, 100)
        } else {
            (100, 200)
        };
        let picture = paint_tile(&data, 1.0, whole(w, h));
        assert_eq!(picture.at(at.0, at.1), RED, "{rotate}");
        // The other half, across the page's middle, is paper.
        let other = if rotate % 180 == 0 {
            (at.0, h - 1 - at.1)
        } else {
            (w - 1 - at.0, at.1)
        };
        assert_eq!(picture.at(other.0, other.1), WHITE, "{rotate}");
    }
}

#[test]
fn a_clip_refused_keeps_the_clip_it_is_within() {
    // A clip through a point past f32, so past td-coverage's range, is refused
    // and skipped,
    // its push the clip below it: outside the first clip stays clipped,
    // inside it the fill paints.
    let page = paint(&doc(
        "",
        b"q 0 0 50 100 re W n q 0 0 m 4000000000000000000000000000000000000000.0 0 l 0 10 l h W n \
          1 0 0 rg 0 0 100 100 re f Q Q q 0 0 m 4000000000000000000000000000000000000000.0 0 l 0 10 l h W n \
          0 0 1 rg 0 0 100 10 re f Q",
        "",
        &[],
    ));
    assert_eq!(page.drawn.skipped, 2);
    assert_eq!(page.at(20, 50), RED);
    assert_eq!(page.at(70, 50), WHITE);
    // Refused at the base, the clip is the whole tile.
    assert_eq!(page.at(70, 95), BLUE);
}

#[test]
fn a_radial_shading_paints_its_rings() {
    let page = paint(&doc(
        "",
        b"/S sh",
        "/Shading << /S << /ShadingType 3 /ColorSpace /DeviceGray \
         /Coords [50 50 0 50 50 40] /Function << /FunctionType 2 /Domain [0 1] \
         /C0 [0] /C1 [1] /N 1 >> >> >>",
        &[],
    ));
    // Its centre black, half way out mid grey, past its end paper.
    assert!(page.at(50, 50)[0] < 10);
    let mid = page.at(70, 50)[0];
    assert!((115..=140).contains(&mid), "{mid}");
    assert_eq!(page.at(2, 2), WHITE);
}

#[test]
fn a_buffer_not_the_tiles_size_is_refused() {
    let data = doc("", b"", "", &[]);
    let document = Budget::new(16 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = Effort::new(BIG, &cancel);
    let mut doc = Document::open(&data, &document, 1 << 20, &mut effort).unwrap();
    let page = doc.page(0).unwrap();
    let budget = Budget::new(16 << 20).unwrap();
    let faces = Faces::none();
    let request = Request {
        page: &page,
        scale: 1.0,
        tile: whole(10, 10),
        faces: &faces,
        budget: &budget,
        stream_limit: 1 << 20,
        work: BIG,
        cancel: &cancel,
    };
    for len in [0, 399, 401] {
        let mut out = vec![0u8; len];
        assert_eq!(
            draw_tile(&mut doc, &request, &mut effort, &mut out),
            Err(Error::Tile)
        );
    }
}

#[test]
fn clipping_text_whose_glyphs_were_skipped_clips_nothing_away() {
    // No faces: the substitute glyph is skipped, and the clip it would
    // have made is the one it is within, not nothing.
    let page = paint(&doc(
        "",
        b"q 0 0 50 100 re W n BT 7 Tr /F1 50 Tf 10 10 Td (A) Tj ET \
          1 0 0 rg 0 0 100 100 re f Q",
        "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>",
        &[],
    ));
    assert_eq!(page.drawn.skipped, 1);
    assert_eq!(page.at(20, 50), RED);
    assert_eq!(page.at(70, 50), WHITE);
}

#[test]
fn every_glyph_read_is_paid_for() {
    // A hundred glyphs of a program that does not read: each costs its
    // reading, painted or not.
    let mut content = b"BT /F1 10 Tf 0 0 Td (".to_vec();
    content.extend_from_slice(&[b'A'; 100]);
    content.extend_from_slice(b") Tj ET");
    let data = text(&content, b"not a font");
    let cancel = AtomicBool::new(false);
    let faces = Faces::none();
    let tile = whole(100, 100);
    let (result, _) = paint_with(&data, 1.0, tile, &faces, 64 << 20, 5_000, &cancel);
    assert_eq!(result.unwrap_err(), Error::Pdf(td_pdf::Error::Work));
}

/// The first page of `data`, recorded into `lists`.
fn record(data: &[u8], lists: &Budget, cancel: &AtomicBool) -> Result<Option<List>, Error> {
    let document = Budget::new(64 << 20).unwrap();
    let open = AtomicBool::new(false);
    let mut effort = Effort::new(BIG, &open);
    let mut doc = Document::open(data, &document, 16 << 20, &mut effort).unwrap();
    let page = doc.page(0).unwrap();
    let scratch = Budget::new(64 << 20).unwrap();
    let mut effort = Effort::new(BIG, cancel);
    List::record(
        &mut doc,
        &page,
        &Faces::none(),
        lists,
        &scratch,
        16 << 20,
        &mut effort,
    )
}

#[test]
fn a_program_shown_by_many_glyphs_is_kept_once() {
    // A program padded to 64 KiB, which a copy a glyph would pass
    // many times over.
    let mut padded = square_program();
    padded.resize(64 << 10, 0);
    let data = text(
        &[b"BT /F1 10 Tf 0 0 Td (".as_slice(), &[b'A'; 64], b") Tj ET"].concat(),
        &padded,
    );
    let lists = Budget::new(16 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let list = record(&data, &lists, &cancel).unwrap().expect("it fits");
    assert!(lists.used() < (64 << 10) * 2, "{}", lists.used());
    // And the glyphs it draws are the page's.
    let painted = paint(&data);
    assert!(painted.drawn.skipped == 0);
    drop(list);
}

#[test]
fn a_list_its_budget_refuses_is_none_and_lets_its_storage_go() {
    // A 64 by 64 image: 16 KiB of pixels to copy.
    let mut content = b"q 100 0 0 100 0 0 cm BI /W 64 /H 64 /CS /RGB /BPC 8 ID\n".to_vec();
    content.extend_from_slice(&[128; 64 * 64 * 3]);
    content.extend_from_slice(b"\nEI Q");
    let data = doc("", &content, "", &[]);
    let lists = Budget::new(8 << 10).unwrap();
    let before = lists.used();
    let cancel = AtomicBool::new(false);
    assert!(record(&data, &lists, &cancel).unwrap().is_none());
    assert_eq!(lists.used(), before);
    // With room, it is kept.
    let roomy = Budget::new(1 << 20).unwrap();
    assert!(record(&data, &roomy, &cancel).unwrap().is_some());
}

#[test]
fn a_recording_cancelled_stops() {
    let data = doc("", b"0 0 1 rg 0 0 50 50 re f", "", &[]);
    let lists = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(true);
    assert!(matches!(
        record(&data, &lists, &cancel),
        Err(Error::Pdf(td_pdf::Error::Cancelled))
    ));
}

/// A CFF INDEX, its offsets four bytes each.
fn cff_index(items: &[Vec<u8>]) -> Vec<u8> {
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

/// A DICT integer, five bytes.
fn cff_int(v: usize) -> Vec<u8> {
    let mut out = vec![29];
    out.extend_from_slice(&(v as i32).to_be_bytes());
    out
}

/// A name-keyed CFF program whose glyph 1, "A", is a square a thousand
/// units to the side from the origin, under `matrix` (a DICT
/// `FontMatrix`'s operands) or the default.
fn cff_square(matrix: Option<&[u8]>) -> Vec<u8> {
    let mut square = Vec::new();
    for v in [0i16, 0] {
        square.push(28);
        square.extend_from_slice(&v.to_be_bytes());
    }
    square.push(21);
    for (dx, dy) in [(1000i16, 0i16), (0, 1000), (-1000, 0)] {
        for v in [dx, dy] {
            square.push(28);
            square.extend_from_slice(&v.to_be_bytes());
        }
        square.push(5);
    }
    square.push(14);
    let mut at = [0usize; 3];
    let mut out = Vec::new();
    for _ in 0..2 {
        let mut top = matrix.map(|m| [m, &[12, 7]].concat()).unwrap_or_default();
        top.extend(cff_int(at[0]));
        top.push(17);
        top.extend(cff_int(0));
        top.extend(cff_int(at[1]));
        top.push(18);
        top.extend(cff_int(at[2]));
        top.push(15);
        out = vec![1, 0, 4, 4];
        out.extend(cff_index(&[b"F".to_vec()]));
        out.extend(cff_index(&[top]));
        out.extend(cff_index(&[]));
        out.extend(cff_index(&[]));
        at[0] = out.len();
        out.extend(cff_index(&[vec![14], square.clone()]));
        at[2] = out.len();
        out.extend_from_slice(&[0, 0, 34]);
        at[1] = out.len();
    }
    out
}

/// `content` in a simple font of `program`, a `FontFile3` `/Type1C`.
fn cff_text(content: &[u8], program: &[u8]) -> Vec<u8> {
    doc(
        "",
        content,
        "/Font << /F1 5 0 R >>",
        &[
            (
                5,
                "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Square /FirstChar 65 \
                 /LastChar 65 /Widths [1000] /Encoding /WinAnsiEncoding \
                 /FontDescriptor 6 0 R >>",
                None,
            ),
            (
                6,
                "<< /Type /FontDescriptor /Flags 32 /FontFile3 7 0 R >>",
                None,
            ),
            (7, "/Subtype /Type1C", Some(program)),
        ],
    )
}

#[test]
fn a_cff_glyph_is_filled_by_its_cubic_outline_through_its_matrix() {
    // The square at 50 to the em from (10, 10): pixels 10..60 across,
    // rows 40..90 down.
    let default = paint(&cff_text(
        b"BT /F1 50 Tf 10 10 Td (A) Tj ET",
        &cff_square(None),
    ));
    assert_eq!(default.at(35, 65), BLACK);
    assert_eq!(default.at(65, 65), WHITE);
    assert_eq!(default.at(35, 35), WHITE);
    assert_eq!(default.at(5, 65), WHITE);
    assert_eq!(default.drawn.skipped, 0);
    // A FontMatrix of 0.0005 makes the thousand units half an em: at 100
    // to the em, the same square.
    let half = [vec![30, 0x0a, 0x00, 0x05, 0xff], cff_int(0), cff_int(0)].concat();
    let half = [
        half,
        vec![30, 0x0a, 0x00, 0x05, 0xff],
        cff_int(0),
        cff_int(0),
    ]
    .concat();
    let scaled = paint(&cff_text(
        b"BT /F1 100 Tf 10 10 Td (A) Tj ET",
        &cff_square(Some(&half)),
    ));
    assert!(scaled.out == default.out, "the same pixels");
    // A program that does not read is skipped.
    let broken = paint(&cff_text(b"BT /F1 50 Tf 10 10 Td (A) Tj ET", b"not a font"));
    assert_eq!(broken.at(35, 65), WHITE);
}
