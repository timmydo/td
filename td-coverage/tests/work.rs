//! What a cover or a lookup spends of a `Work`, and what one refused
//! leaves behind (DESIGN.md, "A glyph's cost").
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use td_alloc::Alloc;
use td_coverage::atlas::Slot;
use td_coverage::coverage::{Mask, Rasterizer, Work};
use td_coverage::face::{Face, Scratch};
use td_font::sfnt::{Error, Font, Outline, MAX_POINTS};
use td_font::style::Style;

#[path = "../../td-font/tests/fonts/mod.rs"]
mod fonts;
use fonts::{encoded, rectangle, Glyph};

static UNLIMITED: Alloc = Alloc::UNLIMITED;
/// A lookup's own cost, past what its cover takes.
const MISS: u64 = 2048;
const SPENT: Error = Error::Limit("coverage work");

/// `glyphs`, and the `0` a face takes its cell from.
fn font(glyphs: &[(char, Glyph)]) -> Vec<u8> {
    let glyphs: Vec<_> = glyphs
        .iter()
        .chain([&('0', boxes())])
        .map(|(c, g)| (*c, g.clone(), 500))
        .collect();
    encoded(&glyphs, 800, -200)
}

fn boxes() -> Glyph {
    Glyph::Simple(vec![
        rectangle(0, 0, 200, 700),
        rectangle(300, 0, 500, 500),
        rectangle(600, 100, 900, 600),
    ])
}

fn outline(bytes: &[u8], scalar: char) -> Outline {
    let font = Font::parse(bytes).unwrap();
    let mut outline = Outline::default();
    font.outline(font.glyph(scalar).unwrap(), &mut outline)
        .unwrap();
    outline
}

/// What covering `outline` takes, and its mask.
fn cover(outline: &Outline) -> (u64, Mask) {
    let (mut work, mut mask) = (Work::new(u64::MAX), Mask::default());
    Rasterizer::new()
        .rasterize_within(&UNLIMITED, outline, 0.02, &mut work, &mut mask)
        .unwrap();
    (u64::MAX - work.left(), mask)
}

/// `regular`, with `bold` where it is given, at 20 pixels an em.
fn face(regular: &[u8], bold: Option<&[u8]>) -> Face {
    Face::new(regular.to_vec(), bold.map(<[u8]>::to_vec), 20).unwrap()
}

fn look(face: &mut Face, units: u64, style: Style, scalar: char) -> (Option<Slot>, u64) {
    let mut work = Work::new(units);
    let slot = face.glyph_within(&mut Scratch::default(), &mut work, style, scalar);
    (slot, work.left())
}

/// What a lookup with no bound takes, and its slot.
fn cost(regular: &[u8], bold: Option<&[u8]>, style: Style, scalar: char) -> (u64, Slot) {
    let (slot, left) = look(&mut face(regular, bold), u64::MAX, style, scalar);
    (u64::MAX - left, slot.unwrap())
}

#[test]
fn a_cff_page_charges_character_programs_and_keeps_no_partial_mask() {
    let new_face = || {
        Face::page_in(
            td_coverage::atlas::Atlas::new(&UNLIMITED).unwrap(),
            std::sync::Arc::<[u8]>::from(fonts::cff_face(fonts::ARCH)).into(),
            20.0,
        )
        .unwrap()
    };
    let (slot, left) = look(&mut new_face(), u64::MAX, Style::Regular, 'A');
    assert!(matches!(slot, Some(Slot::Placed(_))));
    let cost = u64::MAX - left;
    assert!(cost > MISS + u64::from(td_font::cff::READ_WORK));
    let mut face = new_face();
    for allowed in [MISS, cost - 1] {
        assert_eq!(look(&mut face, allowed, Style::Regular, 'A'), (None, 0));
        assert!(face.atlas().is_empty());
    }
    assert_eq!(look(&mut face, cost, Style::Regular, 'A'), (slot, 0));
    assert_eq!(look(&mut face, 0, Style::Regular, 'A'), (slot, 0));
}

#[test]
fn work_is_taken_to_the_last_unit_and_spent_whole_past_it() {
    let mut work = Work::new(10);
    assert_eq!(work.take(4), Ok(()));
    assert_eq!(work.left(), 6);
    assert_eq!(work.take(6), Ok(()));
    assert_eq!(work.left(), 0);
    assert_eq!(work.take(0), Ok(()));
    assert_eq!(work.take(1), Err(SPENT));
    let mut work = Work::new(10);
    assert_eq!(work.take(11), Err(SPENT));
    assert_eq!(work.left(), 0);
}

#[test]
fn a_cover_refused_anywhere_leaves_the_next_as_a_fresh_one() {
    let outline = outline(&font(&[('a', boxes())]), 'a');
    let (cost, whole) = cover(&outline);
    assert!(whole.alpha.contains(&255));
    let mut rasterizer = Rasterizer::new();
    let mut mask = Mask::default();
    // Refused at every charge there is, the last edge's among them.
    for units in (0..cost).step_by(7).chain([cost - 1]) {
        let mut work = Work::new(units);
        let refused = rasterizer.rasterize_within(&UNLIMITED, &outline, 0.02, &mut work, &mut mask);
        assert_eq!(refused, Err(SPENT), "{units}");
        assert_eq!(work.left(), 0, "{units}");
        let mut work = Work::new(cost);
        rasterizer
            .rasterize_within(&UNLIMITED, &outline, 0.02, &mut work, &mut mask)
            .unwrap();
        assert_eq!(work.left(), 0, "{units}");
        assert_eq!(mask, whole, "{units}");
    }
}

#[test]
fn a_lookup_with_just_its_cost_places_its_glyph() {
    let bytes = font(&[('a', boxes())]);
    let (cost, slot) = cost(&bytes, None, Style::Regular, 'a');
    assert!(matches!(slot, Slot::Placed(_)));
    assert_eq!(cost, MISS + cover(&outline(&bytes, 'a')).0);
    let mut face = face(&bytes, None);
    // One unit short nothing is recorded; then it is placed, and a hit
    // costs nothing.
    assert_eq!(look(&mut face, cost - 1, Style::Regular, 'a'), (None, 0));
    assert_eq!(look(&mut face, MISS - 1, Style::Regular, 'a'), (None, 0));
    assert!(face.atlas().is_empty());
    assert_eq!(look(&mut face, cost, Style::Regular, 'a'), (Some(slot), 0));
    assert_eq!(look(&mut face, 0, Style::Regular, 'a'), (Some(slot), 0));
    assert_eq!(look(&mut face, 5, Style::Regular, 'a'), (Some(slot), 5));
}

#[test]
fn a_scalar_not_there_or_refused_is_missing_at_its_cost() {
    // A contour count with none of its points.
    let broken = Glyph::Raw(vec![0, 1, 0, 0, 0, 0, 0, 9, 0, 9]);
    let bytes = font(&[('a', boxes()), ('b', broken)]);
    for (scalar, cost) in [('z', MISS), ('b', MISS + MAX_POINTS as u64)] {
        let mut face = face(&bytes, None);
        assert_eq!(
            look(&mut face, cost - 1, Style::Regular, scalar),
            (None, 0),
            "{scalar}"
        );
        assert!(face.atlas().is_empty(), "{scalar}");
        assert_eq!(
            look(&mut face, cost, Style::Regular, scalar),
            (Some(Slot::Missing), 0),
            "{scalar}"
        );
        assert_eq!(
            look(&mut face, 0, Style::Regular, scalar),
            (Some(Slot::Missing), 0),
            "{scalar}"
        );
    }
}

#[test]
fn no_other_glyph_is_tried_once_the_work_is_spent() {
    // The regular face's glyph, blank, costs nothing to cover.
    let (bold, regular) = (font(&[('a', boxes())]), font(&[('a', Glyph::Empty)]));
    let (cost, slot) = cost(&regular, Some(&bold), Style::Bold, 'a');
    assert!(matches!(slot, Slot::Placed(_)));
    let mut face = face(&regular, Some(&bold));
    for units in [MISS, MISS + 1, cost - 1] {
        assert_eq!(look(&mut face, units, Style::Bold, 'a'), (None, 0));
        assert!(face.atlas().is_empty());
    }
    assert_eq!(look(&mut face, cost, Style::Bold, 'a'), (Some(slot), 0));
}

#[test]
fn a_glyph_refused_for_its_place_is_missing_though_it_takes_the_last_unit() {
    // Nested offsets put a small box past the reach a cover takes.
    let far = |glyph| Glyph::Composite(vec![fonts::offset(glyph, 32767, 0)]);
    let small = Glyph::Simple(vec![rectangle(0, 0, 4, 4)]);
    let glyphs = [('0', small), ('a', far(1)), ('b', far(2)), ('c', far(3))];
    let glyphs: Vec<_> = glyphs.map(|(c, g)| (c, g, 8)).into();
    let mut bytes = fonts::encoded_per_em(&glyphs, 16, 0, 16);
    // The builder's line gap, 90 units, passes the cell's bound here.
    let record = bytes.windows(4).position(|tag| tag == b"hhea").unwrap();
    let hhea = u32::from_be_bytes(bytes[record + 8..record + 12].try_into().unwrap()) as usize;
    bytes[hhea + 8..hhea + 10].fill(0);
    let outline = outline(&bytes, 'c');
    let mut work = Work::new(u64::MAX);
    let refused = Rasterizer::new().rasterize_within(
        &UNLIMITED,
        &outline,
        16.0,
        &mut work,
        &mut Mask::default(),
    );
    assert_eq!(refused, Err(Error::Limit("coverage")));
    let cost = MISS + (u64::MAX - work.left());
    let mut face = Face::new(bytes, None, 256).unwrap();
    assert_eq!(look(&mut face, cost - 1, Style::Regular, 'c'), (None, 0));
    let missing = (Some(Slot::Missing), 0);
    assert_eq!(look(&mut face, cost, Style::Regular, 'c'), missing);
}
