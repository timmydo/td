//! Independent render-node proof with the client's command encoder.
use super::{desktop, latency, sys, Error, Pass, Result, SAMPLES};
use std::time::Duration;
use td_gpu::{client::Layout, GlyphGrid};

const GRID_BYTES: usize = GlyphGrid::MASK_BYTES as usize + 4 * (256 + 191 * 51);
pub(super) type Grid = [u8; GRID_BYTES];

pub(super) fn layout() -> Result<Layout> {
    Layout::new(1919, 1079, (10, 21)).map_err(|_| Error::Encoding)
}

pub(super) fn minor(path: &str) -> Option<u8> {
    let digits = path.strip_prefix("/dev/dri/renderD")?;
    if digits.len() != 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| (128..192).contains(n))
}

pub(super) fn prepare(grid: &mut Grid) {
    for (i, word) in grid.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *word = desktop::initial(i).to_le_bytes();
    }
}

// Change every visible pixel, including the two margin fills in the IB.
pub(super) fn invert(grid: &mut Grid) {
    for color in grid
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .skip(GlyphGrid::MASK_BYTES as usize / 4)
        .take(256)
    {
        *color = (u32::from_le_bytes(*color) ^ 0xffffff).to_le_bytes();
    }
}

pub(super) fn expected(i: usize, inverted: bool) -> u32 {
    let (x, y) = (i % 1920, i / 1920);
    if x >= 1919 || y >= 1079 {
        return 0;
    }
    let rgb = if x >= 1910 || y >= 1071 {
        desktop::initial(GlyphGrid::MASK_BYTES as usize / 4) & 0xffffff
    } else {
        desktop::expected(desktop::INPUT_WORDS + i, Pass::Glyphs)
    };
    if inverted {
        rgb ^ 0xffffff
    } else {
        rgb
    }
}

pub(super) fn measure(
    samples: &mut [Duration; SAMPLES],
    mut submit: impl FnMut() -> Result<(u64, Duration)>,
    mut verify: impl FnMut() -> Result<()>,
) -> Result<()> {
    submit()?;
    verify()?;
    for time in samples {
        (_, *time) = submit()?;
    }
    verify()
}

pub(super) fn repaint(
    grid: &mut Grid,
    samples: &mut [Duration; SAMPLES],
    mut draw: impl FnMut(&Grid) -> Result<Duration>,
    mut verify: impl FnMut(&Grid, bool) -> Result<()>,
) -> Result<()> {
    const _: () = assert!(SAMPLES > 0 && SAMPLES.is_multiple_of(2));
    for (i, time) in samples.iter_mut().enumerate() {
        invert(grid);
        *time = draw(grid)?;
        if i == 0 || i + 1 == SAMPLES {
            verify(grid, i == 0)?;
        }
    }
    Ok(())
}

pub(super) fn run(path: &str) -> Result<()> {
    let mut grid = [0; GRID_BYTES];
    prepare(&mut grid);
    let mut samples = [Duration::ZERO; SAMPLES];
    let mut redraws = [Duration::ZERO; SAMPLES];
    let (chip, image) = sys::client_image(path, &mut grid, &mut samples, &mut redraws)?;
    // The exported buffer must outlive the originating DRM file.
    let bytes = image.metadata().map_err(|_| Error::Mapping)?.len();
    if bytes != layout()?.output().bytes {
        return Err(Error::Mapping);
    }
    let stats = latency(&mut samples)?;
    let redraw = latency(&mut redraws)?;
    eprintln!("TD-GPU-CLIENT {chip:?} {path} 1919x1079 XRGB8888 pitch=7680 bytes={bytes} pixels=ok export=ok reuse=ok samples={SAMPLES} submit_to_fence={stats:?} encode_to_fence={redraw:?}");
    Ok(())
}
