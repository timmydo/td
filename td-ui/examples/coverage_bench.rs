//! Times glyph coverage cold, as an atlas miss covers it, without a face
//! or atlas in the way:
//!
//! ```text
//! TD_UI_FACE=DIR cargo run --release --manifest-path td-ui/Cargo.toml \
//!     --example coverage_bench [PASSES]
//! ```
//!
//! `DIR` holds the pinned outline face's four styles. Every glyph of each
//! is read once, then covered at each size `PASSES` times after one
//! untimed pass; a size's time is the median and the fastest pass, in
//! nanoseconds per glyph. Without `DIR` it covers seeded quadratic
//! outlines of the same sizes instead.

use std::path::Path;
use std::time::{Duration, Instant};

use td_ui::coverage::{Mask, Rasterizer};
use td_ui::face_file::{BOLD, BOLD_ITALIC, ITALIC, REGULAR};
use td_ui::sfnt::{Font, Outline, Point};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SIZES: &[u16] = &[12, 16, 24, 48, 96, 192];

fn main() -> Result<()> {
    let passes = match std::env::args().nth(1) {
        Some(passes) => passes.parse()?,
        None => 9,
    };
    let (outlines, units) = match std::env::var_os("TD_UI_FACE") {
        Some(dir) => face(Path::new(&dir))?,
        None => (seeded(4096)?, 1000),
    };
    println!("{} outlines, {passes} passes", outlines.len());
    let mut rasterizer = Rasterizer::new();
    let mut mask = Mask::default();
    let mut total = 0.0;
    for &size in SIZES {
        let scale = f32::from(size) / f32::from(units);
        let mut pass = || {
            let start = Instant::now();
            for outline in &outlines {
                // A refusal is timed as the work it did.
                let _ = rasterizer.rasterize(&UNLIMITED, outline, scale, &mut mask);
                std::hint::black_box(&mask);
            }
            start.elapsed()
        };
        pass();
        let mut times: Vec<Duration> = (0..passes).map(|_| pass()).collect();
        times.sort();
        let per = |at: Option<&Duration>| {
            at.map_or(0.0, |time| time.as_secs_f64() * 1e9 / outlines.len() as f64)
        };
        let median = per(times.get(times.len() / 2));
        total += median;
        println!(
            "{size:4} px: {median:9.1} ns / {:9.1} ns per glyph (median / fastest)",
            per(times.first())
        );
    }
    println!(" sum: {total:9.1} ns per glyph over the sizes' medians");
    Ok(())
}

fn face(dir: &Path) -> Result<(Vec<Outline>, u16)> {
    let mut outlines = Vec::new();
    let mut units = 0;
    for name in [REGULAR, BOLD, ITALIC, BOLD_ITALIC] {
        let bytes = std::fs::read(dir.join(name))?;
        let font = Font::parse(&bytes)?;
        units = font.units_per_em();
        for glyph in 0..font.glyph_count() {
            let mut outline = Outline::new();
            if font.outline(glyph, &mut outline).is_ok() && !outline.is_empty() {
                outlines.push(outline);
            }
        }
    }
    Ok((outlines, units))
}

/// Glyph-like outlines: two to four contours of 8 to 40 points in a
/// 1000-unit em, three in five on the curve.
fn seeded(count: usize) -> Result<Vec<Outline>> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_f491_4f6c_dd1d)
    };
    let mut outlines = Vec::with_capacity(count);
    for _ in 0..count {
        let mut outline = Outline::new();
        for _ in 0..2 + next() % 3 {
            let points: Vec<Point> = (0..8 + next() % 33)
                .map(|_| Point {
                    x: (next() % 1000) as f32,
                    y: (next() % 1000) as f32 - 200.0,
                    on: next() % 5 < 3,
                })
                .collect();
            outline.push_contour(&points)?;
        }
        outlines.push(outline);
    }
    Ok(outlines)
}

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
