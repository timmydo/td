#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! Outlines over storage the caller supplies (`Grow`): decoded alike, and
//! a refusal to grow named `Error::Refused`: a glyph's outline left
//! empty, a contour pushed by hand taken back whole.

use td_font::sfnt::{Error, Font, Grow, Outline, Point};

fn u16be(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn u32be(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// A simple glyph of one contour of three on-curve points, (0, 0),
/// (100, 0) and (50, 80): its flags written one each, or as one flag
/// repeated twice.
fn triangle_glyph(repeat: bool) -> Vec<u8> {
    let mut glyph = Vec::new();
    u16be(&mut glyph, 1); // one contour
    glyph.extend_from_slice(&[0; 8]); // its box, unread
    u16be(&mut glyph, 2); // its last point
    u16be(&mut glyph, 0); // no instructions
    if repeat {
        glyph.extend_from_slice(&[1 | 8, 2]); // on curve, repeated twice
    } else {
        glyph.extend_from_slice(&[1, 1, 1]); // on curve, long coordinates
    }
    for x in [0i16, 100, -50] {
        glyph.extend_from_slice(&x.to_be_bytes());
    }
    for y in [0i16, 0, 80] {
        glyph.extend_from_slice(&y.to_be_bytes());
    }
    glyph
}

/// A program of five glyphs: 0 empty, 1 the triangle with a flag each,
/// 2 the triangle with its flags repeated, 3 a composite of glyph 1
/// moved (10, 20), and 4 glyph 1 twice, the second moved (200, 0).
fn triangle() -> Vec<u8> {
    // Components of glyph 1, each at its offset.
    let composite = |offsets: &[(i16, i16)]| {
        let mut composite = Vec::new();
        u16be(&mut composite, 0xffff); // a composite
        composite.extend_from_slice(&[0; 8]);
        for (i, (dx, dy)) in offsets.iter().enumerate() {
            // Word arguments, offsets, and more after all but the last.
            let more = if i + 1 < offsets.len() { 0x0020 } else { 0 };
            u16be(&mut composite, 0x0001 | 0x0002 | more);
            u16be(&mut composite, 1);
            u16be(&mut composite, *dx as u16);
            u16be(&mut composite, *dy as u16);
        }
        composite
    };
    let mut glyf = Vec::new();
    // Short offsets count words: each glyph padded to an even length.
    let mut loca = vec![0u16, 0];
    for glyph in [
        triangle_glyph(false),
        triangle_glyph(true),
        composite(&[(10, 20)]),
        composite(&[(0, 0), (200, 0)]),
    ] {
        glyf.extend_from_slice(&glyph);
        if glyf.len() % 2 == 1 {
            glyf.push(0);
        }
        loca.push((glyf.len() / 2) as u16);
    }
    let mut head = vec![0u8; 54];
    head[12..16].copy_from_slice(&0x5f0f_3cf5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut maxp = Vec::new();
    u32be(&mut maxp, 0x0000_5000);
    u16be(&mut maxp, 5);
    let mut location = Vec::new();
    for offset in loca {
        u16be(&mut location, offset);
    }
    let tables: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"glyf", glyf),
        (b"head", head),
        (b"loca", location),
        (b"maxp", maxp),
    ];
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

/// Storage holding at most `room` items, refusing past it.
#[derive(Debug)]
struct Capped<T> {
    items: Vec<T>,
    room: usize,
}

impl<T: Copy> Grow<T> for Capped<T> {
    fn as_slice(&self) -> &[T] {
        &self.items
    }
    fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.items
    }
    fn clear(&mut self) {
        self.items.clear();
    }
    fn put(&mut self, value: T) -> bool {
        if self.items.len() >= self.room {
            return false;
        }
        self.items.push(value);
        true
    }
    fn put_slice(&mut self, values: &[T]) -> bool {
        if self.items.len() + values.len() > self.room {
            return false;
        }
        self.items.extend_from_slice(values);
        true
    }
    fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
    }
}

fn capped<T>(room: usize) -> Capped<T> {
    Capped {
        items: Vec::new(),
        room,
    }
}

fn on(x: f32, y: f32) -> Point {
    Point { x, y, on: true }
}

const TRIANGLE: [Point; 3] = [
    Point {
        x: 0.0,
        y: 0.0,
        on: true,
    },
    Point {
        x: 100.0,
        y: 0.0,
        on: true,
    },
    Point {
        x: 50.0,
        y: 80.0,
        on: true,
    },
];

type Held = Outline<Capped<Point>, Capped<usize>, Capped<u8>>;

/// Empty in every way an outline can say: no points, no contours, no
/// overlap, and all three stores cleared.
fn empty(outline: &Held) -> bool {
    // The contour ends and decoding flags as they are held, which only
    // `Debug` shows: a stale end past no points makes no contour.
    let held = format!("{outline:?}");
    let cleared = ["points", "ends", "flags"]
        .iter()
        .all(|store| held.contains(&format!("{store}: Capped {{ items: [],")));
    outline.is_empty() && outline.contours().count() == 0 && !outline.overlap() && cleared
}

#[test]
fn a_callers_storage_holds_the_same_outline() {
    let data = triangle();
    let font = Font::parse_program(&data).unwrap();
    let mut plain = Outline::new();
    font.outline(1, &mut plain).unwrap();
    let mut held = Outline::with_storage(capped(16), capped(16), capped(16));
    font.outline(1, &mut held).unwrap();
    assert_eq!(plain.points(), TRIANGLE);
    assert_eq!(held.points(), TRIANGLE);
    assert_eq!(held.contours().count(), 1);
    // Repeated flags and a composite decode alike.
    font.outline(2, &mut held).unwrap();
    assert_eq!(held.points(), TRIANGLE);
    font.outline(3, &mut held).unwrap();
    let moved = TRIANGLE.map(|p| on(p.x + 10.0, p.y + 20.0));
    assert_eq!(held.points(), moved);
    // An empty glyph leaves it empty.
    font.outline(0, &mut held).unwrap();
    assert!(empty(&held));
}

#[test]
fn storage_given_full_is_cleared() {
    let full = |n: usize| Capped {
        items: vec![0usize; n],
        room: 16,
    };
    let points = Capped {
        items: vec![on(1.0, 1.0); 4],
        room: 16,
    };
    let flags = Capped {
        items: vec![1u8; 4],
        room: 16,
    };
    let mut held = Outline::with_storage(points, full(2), flags);
    assert!(empty(&held));
    let data = triangle();
    let font = Font::parse_program(&data).unwrap();
    font.outline(1, &mut held).unwrap();
    assert_eq!(held.points(), TRIANGLE);
    held.clear();
    assert!(empty(&held));
}

#[test]
fn storage_that_refuses_is_named_and_leaves_the_outline_empty() {
    let data = triangle();
    let font = Font::parse_program(&data).unwrap();
    for (glyph, points, ends, flags, item) in [
        (1, 2, 16, 16, "points"),
        (1, 16, 0, 16, "contours"),
        (1, 16, 16, 2, "flags"),
        // A flag repeated past the room, and a composite's component.
        (2, 16, 16, 2, "flags"),
        (3, 2, 16, 16, "points"),
        (3, 16, 0, 16, "contours"),
        // Refused at the second component, the first decoded.
        (4, 4, 16, 16, "points"),
        (4, 16, 1, 16, "contours"),
    ] {
        // Refused over an outline already holding an overlapping glyph,
        // and over an empty one.
        let mut outline = Outline::with_storage(capped(points), capped(ends), capped(flags));
        outline.push_contour(&[on(0.0, 0.0)]).ok();
        outline.set_overlap();
        for _ in 0..2 {
            let refused = font.outline(glyph, &mut outline);
            assert_eq!(refused, Err(Error::Refused(item)), "{glyph} {item}");
            assert!(empty(&outline), "{glyph} {item}");
        }
    }
    assert_eq!(
        Error::Refused("contours").to_string(),
        "sfnt: refused contours"
    );
}

#[test]
fn a_contour_refused_by_hand_is_taken_back_whole() {
    let triangle = [on(0.0, 0.0), on(1.0, 0.0), on(1.0, 1.0)];
    let mut partial = Outline::with_storage(capped(3), capped(1), capped(1));
    assert_eq!(
        partial.extend_contour(&triangle),
        Err(Error::Missing("open contour"))
    );
    partial.push_contour(&triangle[..1]).unwrap();
    assert_eq!(
        partial.extend_contour(&triangle),
        Err(Error::Refused("points"))
    );
    assert_eq!(partial.contours().collect::<Vec<_>>(), [&triangle[..1]]);
    partial.extend_contour(&triangle[1..]).unwrap();
    assert_eq!(partial.contours().collect::<Vec<_>>(), [&triangle[..]]);
    // Its points refused, on an empty outline.
    let mut outline = Outline::with_storage(capped(2), capped(4), capped(4));
    assert_eq!(
        outline.push_contour(&triangle),
        Err(Error::Refused("points"))
    );
    assert!(empty(&outline));
    // Its end refused, on an empty outline and after a contour kept.
    let mut outline = Outline::with_storage(capped(16), capped(1), capped(4));
    outline.push_contour(&triangle).unwrap();
    assert_eq!(
        outline.push_contour(&triangle),
        Err(Error::Refused("contours"))
    );
    assert_eq!(outline.points(), triangle);
    assert_eq!(outline.contours().collect::<Vec<_>>(), [&triangle[..]]);
    let mut outline = Outline::with_storage(capped(16), capped(0), capped(4));
    assert_eq!(
        outline.push_contour(&triangle),
        Err(Error::Refused("contours"))
    );
    assert!(empty(&outline));
    // Its points refused after a contour kept.
    let mut outline = Outline::with_storage(capped(4), capped(4), capped(4));
    outline.push_contour(&triangle).unwrap();
    assert_eq!(
        outline.push_contour(&triangle),
        Err(Error::Refused("points"))
    );
    assert_eq!(outline.contours().count(), 1);
    assert_eq!(outline.points(), triangle);
}
