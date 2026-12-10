#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! The outline face and the raster's execution of glyphs through it, over
//! fonts `fonts` encodes: the cell from the face's metrics, the face's
//! refusals, atlas reuse and misses, and pixel oracles for the blend over
//! the explicit background (never the buffer), the bitmap fallback
//! centred in the cell, blank glyphs, the cell clip and the bold style;
//! faces covering in one shared scratch, a face made in another's atlas
//! storage, and an outline past the mask's axis covered smaller.

#[path = "../../td-font/tests/fonts/mod.rs"]
mod fonts;

use fonts::{Builder, Glyph, Segment};
use td_ui::atlas::{Slot, Style};
use td_ui::coverage::MAX_MASK_AXIS;
use td_ui::face::{Cell, Face, Scratch, Sizing};
use td_ui::font::pinned;
use td_ui::raster::{Draw, GlyphStyle, Primitive, Raster, Rect, Scale, Surface, Weight};
use td_ui::sfnt::Error;

const GARBAGE: u8 = 0x5a;
const INK: u32 = 0x102030;
const PAPER: u32 = 0xf0e0d0;

fn rectangle(left: i32, bottom: i32, right: i32, top: i32) -> Vec<(i32, i32, bool)> {
    vec![
        (left, bottom, true),
        (left, top, true),
        (right, top, true),
        (right, bottom, true),
    ]
}

/// '0' and 'a' a 500-unit square on the baseline, ' ' blank, 'T' twice
/// the cell wide and 'h' a square half a pixel in at 20 px/em; `small`
/// makes 'a' a quarter of the size, for a bold face that differs.
fn face_bytes(small: bool) -> Vec<u8> {
    let a = if small {
        rectangle(0, 0, 250, 250)
    } else {
        rectangle(0, 0, 500, 500)
    };
    let mut builder = Builder::new(vec![
        Glyph::Empty,
        Glyph::Simple(vec![rectangle(0, 0, 500, 500)]),
        Glyph::Simple(vec![a]),
        Glyph::Empty,
        Glyph::Simple(vec![rectangle(0, -200, 1000, 800)]),
        Glyph::Simple(vec![rectangle(25, 0, 525, 500)]),
    ]);
    let map = |scalar: char, glyph: u16| {
        let code = u32::from(scalar) as u16;
        Segment::Delta(code, code, glyph.wrapping_sub(code))
    };
    builder.format4 = vec![
        map(' ', 3),
        map('0', 1),
        map('T', 4),
        map('a', 2),
        map('h', 5),
    ];
    builder.font()
}

fn surface(width: usize, height: usize, scale: u8) -> Surface {
    Surface::new(width, height, Scale::new(scale).unwrap()).unwrap()
}

fn style(weight: Weight) -> GlyphStyle {
    GlyphStyle {
        weight,
        ..GlyphStyle::medium(INK, PAPER)
    }
}

fn glyph(x: i64, y: i64, scalar: char, weight: Weight) -> Draw {
    Draw {
        clip: Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        },
        primitive: Primitive::Glyph {
            x,
            y,
            scalar,
            style: style(weight),
        },
    }
}

fn paint(face: &mut Face, surface: Surface, draws: &[Draw]) -> Vec<u8> {
    let font = pinned().unwrap();
    let mut pixels = vec![GARBAGE; surface.width * surface.height * 4];
    let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4)
        .unwrap()
        .with_face(face);
    for draw in draws {
        raster.draw(*draw);
    }
    pixels
}

fn pixel(pixels: &[u8], surface: Surface, x: usize, y: usize) -> u32 {
    let at = (y * surface.width + x) * 4;
    u32::from_le_bytes(pixels[at..at + 4].try_into().unwrap())
}

fn untouched(pixels: &[u8], surface: Surface, x: usize, y: usize) -> bool {
    pixel(pixels, surface, x, y) == u32::from_le_bytes([GARBAGE; 4])
}

fn mix(alpha: u32) -> u32 {
    let mut color = 0;
    for shift in [0, 8, 16] {
        let from = (PAPER >> shift) & 255;
        let to = (INK >> shift) & 255;
        color |= ((from * (255 - alpha) + to * alpha + 127) / 255) << shift;
    }
    color | 0xff000000
}

#[test]
fn the_cell_comes_from_the_face_metrics() {
    let face = Face::new(face_bytes(false), None, 20).unwrap();
    // Advance 501 of 1000 units, ascender 800, descender -200, gap 90.
    assert_eq!(
        face.cell(),
        Cell {
            width: 10,
            height: 22,
            baseline: 16,
            pen: 0
        }
    );
    assert_eq!(face.pixels_per_em(), 20);
    let face = Face::new(face_bytes(false), None, 13).unwrap();
    assert_eq!(
        face.cell(),
        Cell {
            width: 7,
            height: 14,
            baseline: 10,
            pen: 0
        }
    );
}

#[test]
fn a_fractional_size_takes_its_rounded_metrics_and_resizes_with_its_styles() {
    let sized = |size: f32| Face::sized(face_bytes(false).into(), None, size);
    // A whole size is `new`'s face.
    assert_eq!(
        sized(20.0).unwrap().cell(),
        Face::new(face_bytes(false), None, 20).unwrap().cell()
    );
    // At 13.5: advance 6.76, ascender 10.8, descender 2.7, gap 1.215.
    let face = sized(13.5).unwrap();
    assert_eq!(
        face.cell(),
        Cell {
            width: 7,
            height: 15,
            baseline: 11,
            pen: 0
        }
    );
    assert_eq!((face.size(), face.pixels_per_em()), (13.5, 14));
    for refused in [5.9, 256.1, f32::NAN, f32::INFINITY, 0.0] {
        assert_eq!(
            sized(refused).unwrap_err(),
            Error::Limit("pixels per em"),
            "{refused}"
        );
    }
    // A sizing names one or the other.
    let cell = Sizing::Cell {
        width: 8,
        height: 16,
    };
    let with = |sizing| Face::with_sizing(face_bytes(false).into(), None, sizing);
    assert_eq!(
        with(cell).unwrap().cell(),
        Face::fit(face_bytes(false).into(), None, 8, 16)
            .unwrap()
            .cell()
    );
    assert_eq!(with(Sizing::PixelsPerEm(13.5)).unwrap().cell(), face.cell());
    // Resizing keeps every style, and empties the atlas.
    let mut styled = Face::new(face_bytes(false), Some(face_bytes(true)), 20)
        .unwrap()
        .with_slant(Some(face_bytes(true).into()), Some(face_bytes(true).into()))
        .unwrap();
    assert!(matches!(styled.glyph(Style::Regular, 'a'), Slot::Placed(_)));
    let resized = styled.resized(Sizing::PixelsPerEm(13.5)).unwrap();
    assert_eq!(resized.cell(), face.cell());
    assert_eq!(resized.style(true, false), Style::Bold);
    assert_eq!(resized.style(false, true), Style::Italic);
    assert_eq!(resized.style(true, true), Style::BoldItalic);
    assert_eq!(resized.atlas().len(), 0);
    let refit = resized.resized(cell).unwrap();
    assert_eq!(refit.cell(), with(cell).unwrap().cell());
    assert_eq!(refit.style(true, false), Style::Bold);
    assert!(styled.resized(Sizing::PixelsPerEm(300.0)).is_err());
}

#[test]
fn faces_are_refused_by_size_metrics_and_bytes() {
    for size in [5, 257] {
        assert_eq!(
            Face::new(face_bytes(false), None, size).unwrap_err(),
            Error::Limit("pixels per em")
        );
    }
    assert!(Face::new(face_bytes(false), None, 6).is_ok());
    assert!(Face::new(face_bytes(false), None, 256).is_ok());
    let mut builder = Builder::new(vec![Glyph::Empty, Glyph::Empty]);
    builder.format4 = vec![Segment::Delta(0x41, 0x41, 1u16.wrapping_sub(0x41))];
    assert_eq!(
        Face::new(builder.font(), None, 20).unwrap_err(),
        Error::Missing("cell advance")
    );
    assert_eq!(
        Face::new(vec![0; 3], None, 20).unwrap_err(),
        Error::Truncated("table directory")
    );
    assert_eq!(
        Face::new(face_bytes(false), Some(b"OTTO\0\0\0\0".to_vec()), 20).unwrap_err(),
        Error::Unsupported("CFF outlines")
    );
}

#[test]
fn glyphs_are_covered_once_and_misses_are_remembered() {
    let mut face = Face::new(face_bytes(false), None, 20).unwrap();
    let Slot::Placed(entry) = face.glyph(Style::Regular, 'a') else {
        panic!("placed");
    };
    assert_eq!(
        (entry.width, entry.height, entry.left, entry.top),
        (10, 10, 0, 10)
    );
    assert!(face.take_dirty().is_some());
    assert_eq!(face.glyph(Style::Regular, 'a'), Slot::Placed(entry));
    assert_eq!(face.take_dirty(), None, "a hit writes nothing");
    assert_eq!(face.glyph(Style::Regular, ' '), Slot::Blank);
    assert_eq!(face.glyph(Style::Regular, 'Z'), Slot::Missing);
    assert_eq!(face.atlas().get(Style::Regular, 'Z'), Some(Slot::Missing));
    assert_eq!((face.atlas().len(), face.atlas().epoch()), (3, 0));
    assert_eq!(face.style(true, false), Style::Regular, "no bold face");
    assert_eq!(face.style(false, false), Style::Regular);
    let face = Face::new(face_bytes(false), Some(face_bytes(true)), 20).unwrap();
    assert_eq!(face.style(true, false), Style::Bold);
}

/// '0' a 500-unit square, then each of `glyphs` a rectangle of that many
/// units wide on the baseline.
fn face_mapping(glyphs: &[(char, i32)]) -> Vec<u8> {
    let mut outlines = vec![Glyph::Empty, Glyph::Simple(vec![rectangle(0, 0, 500, 500)])];
    let map = |scalar: char, glyph: u16| {
        let code = u32::from(scalar) as u16;
        Segment::Delta(code, code, glyph.wrapping_sub(code))
    };
    let mut segments = vec![(0x30, map('0', 1))];
    for &(scalar, width) in glyphs {
        segments.push((u32::from(scalar), map(scalar, outlines.len() as u16)));
        outlines.push(Glyph::Simple(vec![rectangle(0, 0, width, 500)]));
    }
    // Format 4 segments run in increasing code order.
    segments.sort_by_key(|&(code, _)| code);
    let segments = segments.into_iter().map(|(_, segment)| segment).collect();
    let mut builder = Builder::new(outlines);
    builder.format4 = segments;
    builder.font()
}

#[test]
fn a_scalar_the_face_lacks_is_covered_from_its_stand_in_after_every_style() {
    let width = |slot: Slot| match slot {
        Slot::Placed(entry) => entry.width,
        other => panic!("{other:?}"),
    };
    // '▸' (U+25B8) is the stand-in for '⏵' (U+23F5).
    let mut face = Face::new(face_mapping(&[('\u{25b8}', 250)]), None, 20).unwrap();
    let slot = face.glyph(Style::Regular, '\u{23f5}');
    assert_eq!(width(slot), 5);
    assert!(face.take_dirty().is_some());
    assert_eq!(face.atlas().get(Style::Regular, '\u{23f5}'), Some(slot));
    assert_eq!(face.glyph(Style::Regular, '\u{23f5}'), slot);
    assert_eq!(face.take_dirty(), None, "a hit writes nothing");
    assert_eq!(face.glyph(Style::Regular, '\u{23f3}'), Slot::Missing);
    // A face with the scalar draws its own.
    let both = face_mapping(&[('\u{23f5}', 400), ('\u{25b8}', 250)]);
    let mut face = Face::new(both.clone(), None, 20).unwrap();
    assert_eq!(width(face.glyph(Style::Regular, '\u{23f5}')), 8);
    // A bold style with only the stand-in takes the regular style's own
    // glyph first.
    let bold = face_mapping(&[('\u{25b8}', 250)]);
    let mut face = Face::new(both, Some(bold.clone()), 20).unwrap();
    assert_eq!(width(face.glyph(Style::Bold, '\u{23f5}')), 8);
    // With neither in regular, the bold style's stand-in draws.
    let mut face = Face::new(face_mapping(&[]), Some(bold), 20).unwrap();
    assert_eq!(width(face.glyph(Style::Bold, '\u{23f5}')), 5);
    assert_eq!(face.glyph(Style::Regular, '\u{23f5}'), Slot::Missing);
}

#[test]
fn slanted_styles_resolve_to_what_the_face_has_and_have_their_own_scale() {
    let size = |slot: Slot| match slot {
        Slot::Placed(entry) => (entry.width, entry.height),
        other => panic!("{other:?}"),
    };
    // An italic face at 2000 units per em whose 'a' is a 400-unit square,
    // 4 pixels at 20 px/em; it maps no 'h', which the regular outline
    // then supplies.
    let mut builder = Builder::new(vec![
        Glyph::Empty,
        Glyph::Simple(vec![rectangle(0, 0, 400, 400)]),
    ]);
    builder.units_per_em = 2000;
    builder.format4 = vec![
        Segment::Delta(0x30, 0x30, 1u16.wrapping_sub(0x30)),
        Segment::Delta(0x61, 0x61, 1u16.wrapping_sub(0x61)),
    ];
    let italic: std::sync::Arc<[u8]> = builder.font().into();
    let bold = || Some(face_bytes(true));

    let upright = Face::new(face_bytes(false), bold(), 20).unwrap();
    assert_eq!(upright.style(false, true), Style::Regular, "no italic");
    assert_eq!(upright.style(true, true), Style::Bold, "no slant at all");

    let mut face = Face::new(face_bytes(false), bold(), 20)
        .unwrap()
        .with_slant(Some(italic.clone()), None)
        .unwrap();
    assert_eq!(face.style(false, false), Style::Regular);
    assert_eq!(face.style(true, false), Style::Bold);
    assert_eq!(face.style(false, true), Style::Italic);
    assert_eq!(face.style(true, true), Style::Italic, "no bold italic");
    assert_eq!(size(face.glyph(Style::Italic, 'a')), (4, 4));
    // Bold italic the face lacks is the italic slot, not a copy.
    let held = face.atlas().len();
    assert_eq!(size(face.glyph(Style::BoldItalic, 'a')), (4, 4));
    assert_eq!(face.atlas().len(), held);
    assert_eq!(
        size(face.glyph(Style::Italic, 'h')),
        size(face.glyph(Style::Regular, 'h'))
    );

    let mut face = Face::new(face_bytes(false), None, 20)
        .unwrap()
        .with_slant(None, Some(italic.clone()))
        .unwrap();
    assert_eq!(face.style(true, true), Style::BoldItalic);
    assert_eq!(face.style(false, true), Style::Regular, "no italic");
    assert_eq!(face.style(true, false), Style::Regular, "no bold");
    assert_eq!(size(face.glyph(Style::BoldItalic, 'a')), (4, 4));

    // A fitted face covers its slanted styles at the fitted size.
    let mut fitted = Face::fit(face_bytes(false).into(), None, 20, 16)
        .unwrap()
        .with_slant(Some(face_bytes(false).into()), None)
        .unwrap();
    assert_eq!(
        size(fitted.glyph(Style::Italic, 'a')),
        size(fitted.glyph(Style::Regular, 'a'))
    );

    assert!(Face::new(face_bytes(false), None, 20)
        .unwrap()
        .with_slant(Some(b"not a font".to_vec().into()), None)
        .is_err());

    // Replacing the slanted styles empties the atlas: a slot covered, or
    // found missing, from the old bytes does not answer for the new.
    let mut face = Face::new(face_bytes(false), None, 20)
        .unwrap()
        .with_slant(Some(italic.clone()), None)
        .unwrap();
    assert_eq!(size(face.glyph(Style::Italic, 'a')), (4, 4));
    let epoch = face.atlas().epoch();
    let mut face = face
        .with_slant(Some(face_bytes(true).into()), None)
        .unwrap();
    assert_ne!(face.atlas().epoch(), epoch);
    assert_eq!(size(face.glyph(Style::Italic, 'a')), (5, 5));
}

#[test]
fn glyphs_blend_over_the_explicit_background_and_write_nothing_else() {
    let mut face = Face::new(face_bytes(false), None, 20).unwrap();
    let s = surface(40, 30, 1);
    // The cell's top-left at (5, 3): baseline at row 19.
    let pixels = paint(&mut face, s, &[glyph(5, 3, 'a', Weight::Regular)]);
    for y in 0..30 {
        for x in 0..40 {
            if (5..15).contains(&x) && (9..19).contains(&y) {
                assert_eq!(pixel(&pixels, s, x, y), INK | 0xff000000, "({x}, {y})");
            } else {
                assert!(untouched(&pixels, s, x, y), "({x}, {y})");
            }
        }
    }
    // Half a pixel in: the first column half covered, the eleventh beyond
    // the cell and so clipped.
    let pixels = paint(&mut face, s, &[glyph(5, 3, 'h', Weight::Regular)]);
    for y in 9..19 {
        assert_eq!(pixel(&pixels, s, 5, y), mix(128));
        assert_eq!(pixel(&pixels, s, 6, y), mix(255));
        assert_eq!(pixel(&pixels, s, 14, y), mix(255));
        assert!(untouched(&pixels, s, 15, y));
    }
    assert!(mix(128) != INK | 0xff000000 && mix(128) != PAPER | 0xff000000);
}

#[test]
fn glyphs_stay_inside_their_cell_and_the_draw_clip() {
    let mut face = Face::new(face_bytes(false), None, 20).unwrap();
    let s = surface(40, 30, 1);
    // 'T' is 20 px wide from the pen and reaches 4 px below the baseline.
    let pixels = paint(&mut face, s, &[glyph(5, 3, 'T', Weight::Regular)]);
    for y in 0..30 {
        for x in 0..40 {
            let lit = (5..15).contains(&x) && (3..23).contains(&y);
            assert_eq!(!untouched(&pixels, s, x, y), lit, "({x}, {y})");
        }
    }
    let mut clipped = glyph(5, 3, 'T', Weight::Regular);
    clipped.clip = Rect {
        x: 8,
        y: 10,
        width: 3,
        height: 2,
    };
    let pixels = paint(&mut face, s, &[clipped]);
    let lit = (0..30)
        .flat_map(|y| (0..40).map(move |x| (x, y)))
        .filter(|&(x, y)| !untouched(&pixels, s, x, y))
        .count();
    assert_eq!(lit, 6);
    // Off the surface entirely: nothing, and no fault.
    let pixels = paint(&mut face, s, &[glyph(-500, 3, 'T', Weight::Regular)]);
    assert!(pixels.iter().all(|&b| b == GARBAGE));
}

#[test]
fn blank_glyphs_write_nothing_and_missing_ones_fall_back_centred() {
    let mut face = Face::new(face_bytes(false), None, 20).unwrap();
    let s = surface(40, 30, 1);
    let pixels = paint(&mut face, s, &[glyph(5, 3, ' ', Weight::Regular)]);
    assert!(pixels.iter().all(|&b| b == GARBAGE));

    // 'Z' is not in the face: the bitmap face's glyph, its 8x16 centred in
    // the 10x22 cell, exactly as a bitmap raster paints it there.
    for weight in [Weight::Regular, Weight::Medium] {
        let pixels = paint(&mut face, s, &[glyph(5, 3, 'Z', weight)]);
        let font = pinned().unwrap();
        let mut expected = vec![GARBAGE; 40 * 30 * 4];
        Raster::new(&mut expected, &font, s, 160)
            .unwrap()
            .draw(glyph(6, 6, 'Z', weight));
        assert_eq!(pixels, expected);
        assert!(pixels.iter().any(|&b| b != GARBAGE));
    }

    // At scale 2 the bitmap glyph doubles; the cell is the face's own.
    let mut face = Face::new(face_bytes(false), None, 40).unwrap();
    assert_eq!(
        face.cell(),
        Cell {
            width: 20,
            height: 44,
            baseline: 32,
            pen: 0
        }
    );
    let s = surface(40, 50, 2);
    let pixels = paint(&mut face, s, &[glyph(0, 0, 'Z', Weight::Regular)]);
    let font = pinned().unwrap();
    let mut expected = vec![GARBAGE; 40 * 50 * 4];
    Raster::new(&mut expected, &font, s, 160)
        .unwrap()
        .draw(glyph(2, 6, 'Z', Weight::Regular));
    assert_eq!(pixels, expected);
}

#[test]
fn every_weight_draws_the_regular_style() {
    let s = surface(40, 30, 1);
    let lit = |pixels: &[u8]| {
        (0..30)
            .flat_map(|y| (0..40).map(move |x| (x, y)))
            .filter(|&(x, y)| !untouched(pixels, s, x, y))
            .count()
    };
    let mut plain = Face::new(face_bytes(false), None, 20).unwrap();
    assert_eq!(
        lit(&paint(&mut plain, s, &[glyph(5, 3, 'a', Weight::Medium)])),
        100
    );
    // Medium is the bitmap face's body text, so even a face with a bold
    // style draws it, and Regular, in the regular one.
    let mut both = Face::new(face_bytes(false), Some(face_bytes(true)), 20).unwrap();
    assert_eq!(
        lit(&paint(&mut both, s, &[glyph(5, 3, 'a', Weight::Medium)])),
        100
    );
    assert_eq!(
        lit(&paint(&mut both, s, &[glyph(5, 3, 'a', Weight::Regular)])),
        100
    );
    assert_eq!(both.atlas().len(), 1, "the regular slot alone");
}

#[test]
fn a_glyph_draws_in_its_font_style_as_the_face_has_it() {
    let s = surface(40, 30, 1);
    let lit = |pixels: &[u8]| {
        (0..30)
            .flat_map(|y| (0..40).map(move |x| (x, y)))
            .filter(|&(x, y)| !untouched(pixels, s, x, y))
            .count()
    };
    let styled = |style: GlyphStyle| Draw {
        clip: s.bounds(),
        primitive: Primitive::Glyph {
            x: 5,
            y: 3,
            scalar: 'a',
            style,
        },
    };
    let medium = GlyphStyle::medium(INK, PAPER);
    let regular = lit(&paint(
        &mut Face::new(face_bytes(false), None, 20).unwrap(),
        s,
        &[styled(medium)],
    ));
    let mut both = Face::new(face_bytes(false), Some(face_bytes(true)), 20).unwrap();
    // The bold 'a' is a quarter of the regular one.
    let bold = lit(&paint(&mut both, s, &[styled(medium.bold())]));
    assert!(0 < bold && bold < regular, "{bold} of {regular}");
    assert_eq!(both.atlas().len(), 1, "the bold slot alone");
    // A face without italic draws an italic glyph upright, and a bold
    // italic one bold.
    assert_eq!(
        lit(&paint(&mut both, s, &[styled(medium.italic())])),
        regular
    );
    assert_eq!(
        lit(&paint(&mut both, s, &[styled(medium.italic().bold())])),
        bold
    );
    // Without a bold style, a bold glyph draws regular.
    let mut plain = Face::new(face_bytes(false), None, 20).unwrap();
    assert_eq!(
        lit(&paint(&mut plain, s, &[styled(medium.bold())])),
        regular
    );
    // A scalar the face lacks draws from the bitmap face in its style:
    // bold, smeared to more pixels than upright.
    let mut missing = |style: GlyphStyle| {
        let draw = Draw {
            primitive: Primitive::Glyph {
                x: 5,
                y: 3,
                scalar: 'q',
                style,
            },
            ..styled(style)
        };
        lit(&paint(&mut plain, s, &[draw]))
    };
    assert!(missing(medium.bold()) > missing(medium));
    assert_eq!(medium.bold().italic(), medium.italic().bold());
    assert_eq!(medium.bold().font_style, Style::Bold);
    assert_eq!(medium.bold().italic().font_style, Style::BoldItalic);
}

#[test]
fn other_primitives_are_unchanged_by_a_face() {
    let mut face = Face::new(face_bytes(false), None, 20).unwrap();
    let s = surface(40, 30, 1);
    let fill = Draw {
        clip: s.bounds(),
        primitive: Primitive::Fill {
            rect: Rect {
                x: 2,
                y: 2,
                width: 5,
                height: 5,
            },
            color: 0x123456,
        },
    };
    let mark = Draw {
        clip: s.bounds(),
        primitive: Primitive::Mark {
            x: 20,
            y: 20,
            scalar: 'A',
            ink: 0x654321,
        },
    };
    let pixels = paint(&mut face, s, &[fill, mark]);
    let font = pinned().unwrap();
    let mut expected = vec![GARBAGE; 40 * 30 * 4];
    let mut raster = Raster::new(&mut expected, &font, s, 160).unwrap();
    raster.draw(fill);
    raster.draw(mark);
    assert_eq!(pixels, expected);
    assert!(face.atlas().is_empty());
}

#[test]
fn the_bold_style_has_its_own_scale_and_falls_back_to_regular_outlines() {
    let size = |slot: Slot| match slot {
        Slot::Placed(entry) => (entry.width, entry.height),
        other => panic!("{other:?}"),
    };
    // A bold face at 2000 units per em whose 'a' is a 1000-unit square:
    // the same 10 pixels at 20 px/em as the regular 500 of 1000. It maps
    // no 'h', which the regular outline then supplies.
    let mut builder = Builder::new(vec![
        Glyph::Empty,
        Glyph::Simple(vec![rectangle(0, 0, 1000, 1000)]),
    ]);
    builder.units_per_em = 2000;
    builder.format4 = vec![
        Segment::Delta(0x30, 0x30, 1u16.wrapping_sub(0x30)),
        Segment::Delta(0x61, 0x61, 1u16.wrapping_sub(0x61)),
    ];
    let mut face = Face::new(face_bytes(false), Some(builder.font()), 20).unwrap();
    assert_eq!(size(face.glyph(Style::Bold, 'a')), (10, 10));
    assert_eq!(
        size(face.glyph(Style::Bold, 'h')),
        size(face.glyph(Style::Regular, 'h'))
    );
    assert!(matches!(
        face.atlas().get(Style::Bold, 'h'),
        Some(Slot::Placed(_))
    ));

    // Without a bold face a Bold lookup is the regular slot, not a copy.
    let mut plain = Face::new(face_bytes(false), None, 20).unwrap();
    let regular = plain.glyph(Style::Regular, 'a');
    assert_eq!(plain.glyph(Style::Bold, 'a'), regular);
    assert_eq!(plain.atlas().len(), 1);
}

#[test]
fn padded_strides_larger_scales_and_extreme_origins_are_safe() {
    // Scale three with twelve bytes of padding a row: the padding is never
    // written, and neither is anything for an origin far off the surface.
    let s = surface(40, 30, 3);
    let stride = 40 * 4 + 12;
    let mut face = Face::new(face_bytes(false), None, 60).unwrap();
    let font = pinned().unwrap();
    let mut pixels = vec![GARBAGE; stride * 30];
    {
        let mut raster = Raster::new(&mut pixels, &font, s, stride)
            .unwrap()
            .with_face(&mut face);
        for (x, y) in [
            (i64::MIN, i64::MIN),
            (i64::MAX, i64::MAX),
            (i64::MIN, 0),
            (0, i64::MAX),
            (-1_000_000, 5),
        ] {
            raster.draw(glyph(x, y, 'T', Weight::Regular));
            raster.draw(glyph(x, y, 'Z', Weight::Medium));
        }
    }
    assert!(pixels.iter().all(|&b| b == GARBAGE));
    {
        let mut raster = Raster::new(&mut pixels, &font, s, stride)
            .unwrap()
            .with_face(&mut face);
        raster.draw(glyph(0, 0, 'T', Weight::Regular));
        raster.draw(glyph(30, 0, 'Z', Weight::Regular));
    }
    for row in pixels.chunks(stride) {
        assert!(row[160..].iter().all(|&b| b == GARBAGE), "padding");
    }
    assert!(pixels.iter().any(|&b| b != GARBAGE));
}

#[test]
fn a_fitted_face_takes_the_grid_cell_and_centres_its_line_box() {
    let fit = |width, height| {
        Face::fit(face_bytes(false).into(), None, width, height)
            .map(|face| (face.cell(), face.pixels_per_em()))
    };
    // Advance 501 of 1000 units, ascender 800, descender -200: the width
    // allows 8000/501 = 15.97 px/em (reported 16), so the advance fills the
    // 8 px exactly; the line box's middle is 300 units above the baseline,
    // which sits 4.79 px below the cell's middle and rounds to row 13.
    let cell = |width, height, baseline, pen| Cell {
        width,
        height,
        baseline,
        pen,
    };
    assert_eq!(fit(8, 16), Ok((cell(8, 16, 13, 0), 16)));
    assert_eq!(fit(16, 32), Ok((cell(16, 32, 26, 0), 32)));
    assert_eq!(fit(24, 48), Ok((cell(24, 48, 38, 0), 48)));
    assert_eq!(fit(32, 64), Ok((cell(32, 64, 51, 0), 64)));
    // The em bounds a wide cell's size, and the advance is centred.
    assert_eq!(fit(20, 16), Ok((cell(20, 16, 13, 6), 16)));
    assert_eq!(fit(8, 200), Ok((cell(8, 200, 105, 0), 16)));
    assert_eq!(fit(0, 16).unwrap_err(), Error::Malformed("cell metrics"));
    assert_eq!(fit(8, 0).unwrap_err(), Error::Malformed("cell metrics"));
    assert_eq!(fit(2, 16).unwrap_err(), Error::Limit("pixels per em"));
    assert_eq!(fit(8, 5).unwrap_err(), Error::Limit("pixels per em"));
    assert_eq!(fit(600, 16).unwrap_err(), Error::Limit("cell"));
    assert_eq!(
        Face::fit(vec![0; 3].into(), None, 8, 16).unwrap_err(),
        Face::new(vec![0; 3], None, 13).unwrap_err()
    );
}

#[test]
fn a_fitted_face_paints_from_its_pen_and_falls_back_to_the_bitmap_draw() {
    // At 16 px/em the '0' square is exactly 8 px: columns 6..14 from the
    // pen and rows 5..13 up from the baseline, all ink, nothing else.
    let s = surface(20, 16, 1);
    let mut face = Face::fit(face_bytes(false).into(), None, 20, 16).unwrap();
    let pixels = paint(&mut face, s, &[glyph(0, 0, '0', Weight::Regular)]);
    for y in 0..16 {
        for x in 0..20 {
            if (6..14).contains(&x) && (5..13).contains(&y) {
                assert_eq!(pixel(&pixels, s, x, y), mix(255), "({x}, {y})");
            } else {
                assert!(untouched(&pixels, s, x, y), "({x}, {y})");
            }
        }
    }
    // Fitted to the bitmap grid, a scalar the face lacks is the bitmap
    // raster's own draw at every scale.
    let font = pinned().unwrap();
    for scale in [1, 2, 3, 4] {
        let s = surface(40, 64, scale);
        let size = usize::from(scale);
        let mut face = Face::fit(face_bytes(false).into(), None, 8 * size, 16 * size).unwrap();
        let draws = [
            glyph(3, 5, 'q', Weight::Regular),
            glyph(13, 21, 'W', Weight::Medium),
        ];
        let mut bitmap = vec![GARBAGE; s.width * s.height * 4];
        {
            let mut raster = Raster::new(&mut bitmap, &font, s, s.width * 4).unwrap();
            for draw in draws {
                raster.draw(draw);
            }
        }
        assert_eq!(paint(&mut face, s, &draws), bitmap, "scale {scale}");
    }
}

#[test]
fn a_fitted_advance_fills_the_cell_so_full_cells_meet() {
    // A '0' as wide as its 501-unit advance and the whole em tall, fitted
    // to 8 by 16: the fractional size makes it exactly 8 px wide, so every
    // column of the cell, the last included, is full ink.
    let mut builder = Builder::new(vec![
        Glyph::Empty,
        Glyph::Simple(vec![rectangle(0, -100, 501, 700)]),
    ]);
    builder.format4 = vec![Segment::Delta(0x30, 0x30, 1u16.wrapping_sub(0x30))];
    let mut face = Face::fit(builder.font().into(), None, 8, 16).unwrap();
    let s = surface(16, 16, 1);
    let pixels = paint(
        &mut face,
        s,
        &[
            glyph(0, 0, '0', Weight::Medium),
            glyph(8, 0, '0', Weight::Medium),
        ],
    );
    for x in 0..16 {
        assert_eq!(pixel(&pixels, s, x, 8), mix(255), "column {x}");
    }
}

#[test]
fn the_fit_centres_exactly_and_keeps_a_tall_line_box_centred() {
    let font = |advance: u16, ascender: i16, descender: i16| {
        let mut builder = Builder::new(vec![
            Glyph::Empty,
            Glyph::Simple(vec![rectangle(0, 0, 100, 100)]),
        ]);
        builder.format4 = vec![Segment::Delta(0x30, 0x30, 1u16.wrapping_sub(0x30))];
        builder.advance = Some(advance);
        builder.ascender = ascender;
        builder.descender = descender;
        builder.font()
    };
    // A 375-unit advance at the em-bound 16 px/em is exactly 6 px, so the
    // pen is exactly 1.
    let face = Face::fit(font(375, 800, -200).into(), None, 8, 16).unwrap();
    assert_eq!((face.cell().pen, face.pixels_per_em()), (1, 16));
    // A line box of 1.6 em leaning up centres its middle, 700 units above
    // the baseline, on the cell's: the baseline is row 19, below the cell.
    let face = Face::fit(font(500, 1500, -100).into(), None, 8, 16).unwrap();
    assert_eq!(face.cell().baseline, 19);
}

#[test]
fn faces_covering_in_one_scratch_cover_as_each_with_its_own() {
    let bytes = face_bytes(false);
    let mut scratch = Scratch::default();
    for size in [20, 33, 7] {
        let mut own = Face::new(bytes.clone(), None, size).unwrap();
        let mut shared = Face::new(bytes.clone(), None, size).unwrap();
        for scalar in ['a', 'T', 'h', '0', ' ', 'Z'] {
            assert_eq!(
                shared.glyph_with(&mut scratch, Style::Regular, scalar),
                own.glyph(Style::Regular, scalar),
                "{scalar} at {size}"
            );
        }
        assert_eq!(shared.atlas().page(), own.atlas().page(), "{size}");
    }
}

#[test]
fn a_face_made_in_another_face_storage_draws_as_one_made_fresh() {
    let bytes: std::sync::Arc<[u8]> = face_bytes(false).into();
    let mut first = Face::sized(bytes.clone(), None, 20.0).unwrap();
    for scalar in ['a', 'T', 'h'] {
        first.glyph(Style::Regular, scalar);
    }
    let epoch = first.atlas().epoch();
    let mut again = Face::sized_in(first.into_atlas(), bytes.clone(), None, 33.0).unwrap();
    assert!(again.atlas().is_empty());
    assert_eq!(again.atlas().epoch(), epoch + 1);
    let mut fresh = Face::sized(bytes, None, 33.0).unwrap();
    let draws = [
        glyph(0, 0, 'T', Weight::Regular),
        glyph(40, 0, 'h', Weight::Regular),
        glyph(80, 0, 'a', Weight::Regular),
    ];
    let surface = surface(140, 60, 1);
    assert_eq!(
        paint(&mut again, surface, &draws),
        paint(&mut fresh, surface, &draws)
    );
}

#[test]
fn an_outline_past_the_mask_axis_is_covered_at_the_largest_scale_that_fits() {
    // 3000 units by 500: 600 by 100 pixels at 200 px/em, past 512.
    let mut face = Face::new(face_mapping(&[('W', 3000)]), None, 200).unwrap();
    let Slot::Placed(entry) = face.glyph(Style::Regular, 'W') else {
        panic!("covered, not refused");
    };
    // Smaller about the pen, inside the box it would have had.
    assert!((500..=MAX_MASK_AXIS).contains(&entry.width), "{entry:?}");
    assert!(entry.height <= 100 && entry.left >= 0 && entry.top <= 100);
    // Below the axis a glyph is covered at the face's own scale.
    let mut face = Face::new(face_mapping(&[('W', 2500)]), None, 200).unwrap();
    let Slot::Placed(entry) = face.glyph(Style::Regular, 'W') else {
        panic!("covered");
    };
    assert_eq!((entry.width, entry.height), (500, 100));
}
