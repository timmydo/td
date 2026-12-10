#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Glyph coverage pinned byte for byte: hashes of seeded outlines' masks
//! and of the glyphs the suites encode with td-font's `tests/fonts` at
//! every size, captured from
//! the rasterizer before it was banded and given paths. A change to any
//! glyph's coverage, placement or refusal fails here.

use td_ui::coverage::{Mask, Rasterizer};
use td_ui::sfnt::{Font, Outline, Point};

#[path = "../../td-font/tests/fonts/mod.rs"]
mod fonts;

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a over a cover's result: refused or not, the placement and every
/// alpha byte.
fn pin(hash: &mut u64, covered: bool, mask: &Mask) {
    let mut feed = |bytes: &[u8]| {
        for &byte in bytes {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    feed(&[u8::from(covered)]);
    if covered {
        feed(&(mask.width as u64).to_le_bytes());
        feed(&(mask.height as u64).to_le_bytes());
        feed(&mask.left.to_le_bytes());
        feed(&mask.top.to_le_bytes());
        feed(&mask.alpha);
    }
}

/// xorshift64*: the pins' outlines are this sequence's, not a fixture's.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// One to four contours of one to 24 points, on or off the curve, inside
/// a box from a pixel to past the mask axis at one of several scales,
/// placed anywhere about the origin, integral or not, flagged as
/// overlapping a third of the time.
fn random_outline(seed: &mut Seeded) -> (Outline, f32) {
    const SCALES: &[f32] = &[0.01, 0.0137, 1.0 / 64.0, 0.05, 0.3, 1.0, 2.5];
    const AXES: &[f32] = &[
        1.0, 2.0, 5.0, 12.0, 16.0, 17.0, 31.0, 48.0, 100.0, 127.0, 200.0, 511.0, 600.0,
    ];
    let scale = SCALES[seed.below(SCALES.len())];
    let axis = AXES[seed.below(AXES.len())] * (0.25 + 0.75 * seed.unit());
    let extent = axis / scale;
    let origin = (
        (seed.unit() - 0.5) * 4.0 * extent,
        (seed.unit() - 0.5) * 4.0 * extent,
    );
    let integral = seed.below(4) != 0;
    let mut outline = Outline::new();
    for _ in 0..=seed.below(4) {
        let count = 1 + seed.below(24);
        let points: Vec<Point> = (0..count)
            .map(|_| {
                let (mut x, mut y) = (
                    origin.0 + seed.unit() * extent,
                    origin.1 + seed.unit() * extent,
                );
                if integral {
                    (x, y) = (x.round(), y.round());
                }
                Point {
                    x,
                    y,
                    on: seed.below(5) < 3,
                }
            })
            .collect();
        outline.push_contour(&points).unwrap();
    }
    if seed.below(3) == 0 {
        outline.set_overlap();
    }
    (outline, scale)
}

/// Each group's hash over 256 seeded outlines in turn, covered by one
/// reused rasterizer into one reused mask.
fn random_pins(groups: usize) -> Vec<u64> {
    let mut seed = Seeded(0x9e37_79b9_7f4a_7c15);
    let mut rasterizer = Rasterizer::new();
    let mut mask = Mask::default();
    (0..groups)
        .map(|_| {
            let mut hash = FNV_START;
            for _ in 0..256 {
                let (outline, scale) = random_outline(&mut seed);
                let covered = rasterizer
                    .rasterize(&UNLIMITED, &outline, scale, &mut mask)
                    .is_ok();
                pin(&mut hash, covered, &mask);
            }
            hash
        })
        .collect()
}

/// The glyphs the suites build with td-font's `tests/fonts`, and curves beside
/// them: a disc of off-curve points, a ring with its hole, a bowl of
/// quadratic arches, and a composite of two squares flagged as
/// overlapping.
fn font_glyphs() -> Vec<fonts::Glyph> {
    use fonts::{rectangle, square, Component, Glyph};
    let disc: Vec<(i32, i32, bool)> = (0..12)
        .map(|i| {
            let angle = f64::from(i) * std::f64::consts::TAU / 12.0;
            let radius = if i % 2 == 0 { 400.0 } else { 431.0 };
            (
                500 + (radius * angle.cos()).round() as i32,
                300 + (radius * angle.sin()).round() as i32,
                false,
            )
        })
        .collect();
    let mut hole: Vec<(i32, i32, bool)> = disc
        .iter()
        .map(|&(x, y, on)| (500 + (x - 500) / 2, 300 + (y - 300) / 2, on))
        .collect();
    hole.reverse();
    let bowl = vec![
        (100, 0, true),
        (100, 700, false),
        (500, 700, true),
        (900, 700, false),
        (900, 0, true),
        (700, 0, true),
        (700, 500, false),
        (500, 500, true),
        (300, 500, false),
        (300, 0, true),
    ];
    let mut glyphs = vec![
        Glyph::Simple(vec![rectangle(0, 0, 500, 500)]),
        Glyph::Simple(vec![rectangle(0, 0, 250, 250)]),
        Glyph::Simple(vec![rectangle(0, -200, 1000, 800)]),
        Glyph::Simple(vec![rectangle(25, 0, 525, 500)]),
        Glyph::Simple(vec![rectangle(0, -100, 501, 700)]),
        Glyph::Simple(vec![rectangle(0, 200, 600, 300)]),
        Glyph::Simple(vec![rectangle(-300, 0, 100, 500)]),
        Glyph::Simple(vec![rectangle(0, -600, 500, 500)]),
        Glyph::Simple(vec![rectangle(0, 0, 40, 500)]),
        Glyph::Simple(vec![square(100, -100, 300), square(-400, 1000, 20)]),
        Glyph::Simple(vec![disc.clone()]),
        Glyph::Simple(vec![disc, hole]),
        Glyph::Simple(vec![bowl]),
    ];
    let first = glyphs.len() as u16;
    glyphs.push(Glyph::Simple(vec![square(0, 0, 600)]));
    glyphs.push(Glyph::Composite(vec![
        Component {
            glyph: first,
            flags: 0x0001 | 0x0002 | 0x0400,
            args: (0, 0),
            transform: vec![],
        },
        fonts::offset(first, 300, 250),
    ]));
    glyphs
}

/// Each glyph's hash over its covers at every size from 6 through 256
/// pixels per em.
fn font_pins() -> Vec<u64> {
    let glyphs = font_glyphs();
    let count = glyphs.len() as u16;
    let bytes = fonts::Builder::new(glyphs).font();
    let font = Font::parse(&bytes).unwrap();
    let mut rasterizer = Rasterizer::new();
    let (mut outline, mut mask) = (Outline::new(), Mask::default());
    (0..count)
        .map(|glyph| {
            font.outline(glyph, &mut outline).unwrap();
            let mut hash = FNV_START;
            for size in 6..=256u16 {
                let scale = f32::from(size) / f32::from(font.units_per_em());
                let covered = rasterizer
                    .rasterize(&UNLIMITED, &outline, scale, &mut mask)
                    .is_ok();
                pin(&mut hash, covered, &mask);
            }
            hash
        })
        .collect()
}

const RANDOM_PINS: &[u64] = &[
    0x55a892fb8656ddd5,
    0x71f51ca83e1833de,
    0x44a67c6ee057b652,
    0x472adcc0ca6a9a9c,
    0x5b825064de823bc0,
    0x65d2ebbfc727eed5,
    0x31d2a4c21a1eef13,
    0xdfaab736e5d059c1,
    0xdfaff30207be1394,
    0xf14ca0d095d7f578,
    0x2d1a1f36f8a1d8be,
    0x0bc195d94954d5b1,
    0x2ba95c35bc736dc5,
    0xbf7d65e19a0bf33b,
    0xeb2e0a6b3bc9eabf,
    0x5deefc6a05239b1e,
];

const FONT_PINS: &[u64] = &[
    0x3a851a82935d4e18,
    0xc2bf13acfe56ac41,
    0x31c7461e851d24e6,
    0x515ca487ceb98320,
    0xef1df93434c5c4b9,
    0x0fd6be783f3aa4b3,
    0xc8bbc35888dbc9f4,
    0x354298a24a13ce2b,
    0xfe3c1eba5999865b,
    0xdf5ae1bd0c792dcb,
    0x77655c6f0c04cd0a,
    0x6a07335859d4b98b,
    0x93b00cd0b02c7b51,
    0x467da29cbe673f7d,
    0x96e49e7a0ffe7944,
];

#[test]
fn seeded_outlines_cover_as_pinned() {
    let pins = random_pins(16);
    assert_eq!(pins, RANDOM_PINS, "{pins:#018x?}");
}

#[test]
fn the_suites_glyphs_cover_as_pinned() {
    let pins = font_pins();
    assert_eq!(pins, FONT_PINS, "{pins:#018x?}");
}

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
