//! Independent render-node proof with the client's command encoder.
use super::{
    desktop, latency, sys, Chip, Error, Pass, Result, Target, BASE, OUTPUT, PAGE, SAMPLES,
};
use std::time::Duration;
use td_gpu::{client, GlyphGrid};

const GRID_BYTES: usize = GlyphGrid::MASK_BYTES as usize + 4 * (256 + 191 * 51);
pub(super) type Grid = [u8; GRID_BYTES];
const fn pages(bytes: usize) -> usize {
    bytes.div_ceil(PAGE as usize) * PAGE as usize
}

pub(super) const INPUT_BYTES: usize = pages(GRID_BYTES);
pub(super) const OUTPUT_BYTES: usize = pages(1920 * 1079 * 4);
// Use the instruction model's input and screen addresses, with unmapped gaps.
pub(super) const INPUT: u64 = OUTPUT + PAGE;
pub(super) const TARGET: Target = Target {
    base: INPUT + 4 * desktop::INPUT_WORDS as u64,
    bytes: OUTPUT_BYTES as u64,
    pitch: 1920 * 4,
    width: 1919,
    height: 1079,
};
const _: () = assert!(BASE + PAGE <= INPUT && INPUT + INPUT_BYTES as u64 <= TARGET.base);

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

pub(super) fn encode<'a>(
    chip: Chip,
    grid: &Grid,
    words: &'a mut [u32; client::WORDS],
) -> Result<client::Submission<'a>> {
    client::glyph_frame(chip, BASE, INPUT, (10, 21), grid, TARGET, words)
        .map_err(|_| Error::Encoding)
}

pub(super) fn input_words(grid: &Grid) -> impl Iterator<Item = u32> + '_ {
    grid.as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
        .chain(std::iter::repeat(0))
        .take(INPUT_BYTES / 4)
}

pub(super) fn expected(i: usize) -> u32 {
    let (x, y) = (i % 1920, i / 1920);
    if x >= 1919 || y >= 1079 {
        0
    } else if x >= 1910 || y >= 1071 {
        desktop::initial(GlyphGrid::MASK_BYTES as usize / 4) & 0xffffff
    } else {
        desktop::expected(desktop::INPUT_WORDS + i, Pass::Glyphs)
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

pub(super) fn run(path: &str) -> Result<()> {
    let mut grid = [0; GRID_BYTES];
    prepare(&mut grid);
    let mut samples = [Duration::ZERO; SAMPLES];
    let (chip, image) = sys::client_image(path, &grid, &mut samples)?;
    // The exported buffer must outlive the originating DRM file.
    let bytes = image.metadata().map_err(|_| Error::Mapping)?.len();
    if bytes != TARGET.bytes {
        return Err(Error::Mapping);
    }
    let stats = latency(&mut samples)?;
    eprintln!("TD-GPU-CLIENT {chip:?} {path} 1919x1079 XRGB8888 pitch=7680 bytes={bytes} pixels=ok export=ok samples={SAMPLES} submit_to_fence={stats:?}");
    Ok(())
}
