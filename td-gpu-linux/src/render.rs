//! Independent render-node proof with the client's command encoder.
use super::{desktop, latency, sys, Error, Pass, Result, SAMPLES};
use std::time::Duration;
use td_gpu::{client::Layout, scene::Step, Chip, GlyphGrid, Target};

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

/// A second GPU address space sees the completed pixels, never the grid.
pub(super) struct ImportPlan {
    // The whole read-only binding. Only the shader sees the plane offset.
    pub source: Target,
    pub destination: Target,
    pub code: super::Page,
}

impl ImportPlan {
    pub const IB: u64 = Layout::EXECUTABLE + super::SLOT;

    pub fn new(chip: Chip) -> Result<Self> {
        let image = layout()?.output();
        Self::linear(
            chip,
            image.width,
            image.height,
            image.pitch,
            image.bytes,
            0,
            image.pitch,
        )
    }

    pub(super) fn linear(
        chip: Chip,
        width: u16,
        height: u16,
        pitch: u32,
        bytes: u64,
        offset: u32,
        destination_pitch: u32,
    ) -> Result<Self> {
        let bytes_out =
            (u64::from(destination_pitch) * u64::from(height)).next_multiple_of(Layout::PAGE);
        Self::placed(
            chip,
            super::LinearPlane {
                width,
                height,
                pitch,
                bytes,
                offset,
            },
            super::Placement {
                pitch: destination_pitch,
                offset: 0,
                bytes: bytes_out,
            },
        )
    }

    pub(super) fn placed(
        chip: Chip,
        input: super::LinearPlane,
        output: super::Placement,
    ) -> Result<Self> {
        let super::LinearPlane {
            width,
            height,
            pitch,
            bytes,
            offset,
        } = input;
        if width > 8192
            || height > 8192
            || bytes > Layout::MAX_BYTES
            || !bytes.is_multiple_of(Layout::PAGE)
        {
            return Err(Error::Encoding);
        }
        let source = Target {
            base: Layout::INPUT,
            width,
            height,
            pitch,
            bytes,
        };
        let super::Placement {
            pitch,
            bytes,
            offset: start,
        } = output;
        if bytes > Layout::MAX_BYTES || !bytes.is_multiple_of(Layout::PAGE) {
            return Err(Error::Encoding);
        }
        let destination = Target {
            base: source.base + source.bytes + Layout::PAGE,
            pitch,
            bytes,
            ..source
        };
        let offset = u64::from(offset);
        let pixels = Target {
            base: source.base + offset,
            bytes: source.bytes.checked_sub(offset).ok_or(Error::Encoding)?,
            ..source
        };
        let written = Target {
            base: destination.base + u64::from(start),
            bytes: destination
                .bytes
                .checked_sub(u64::from(start))
                .ok_or(Error::Encoding)?,
            ..destination
        };
        let job = chip
            .snapshot(Layout::EXECUTABLE, pixels, written)
            .map_err(|_| Error::Encoding)?;
        let mut code = [0; 1024];
        let (program, commands) = code
            .split_at_mut_checked(super::SLOT as usize / 4)
            .ok_or(Error::Encoding)?;
        program.fill(0xbf9f_0000);
        program
            .get_mut(..job.program.len())
            .ok_or(Error::Encoding)?
            .copy_from_slice(job.program);
        let ib =
            td_gpu::batch::encode(&[Step::Copy(job)], commands).map_err(|_| Error::Encoding)?;
        if std::mem::size_of_val(ib) != super::SLOT as usize {
            return Err(Error::Encoding);
        }
        Ok(Self {
            source,
            destination,
            code,
        })
    }

    pub fn expected(&self, index: usize, inverted: bool) -> u32 {
        let stride = self.destination.pitch as usize / 4;
        if index % stride >= usize::from(self.destination.width)
            || index / stride >= usize::from(self.destination.height)
        {
            super::CANARY
        } else {
            expected(index, inverted)
        }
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
    let mut copies = [Duration::ZERO; SAMPLES];
    let (chip, image) =
        sys::client_image(path, &mut grid, &mut samples, &mut redraws, &mut copies)?;
    // The exported buffer must outlive the originating DRM file.
    let bytes = image.metadata().map_err(|_| Error::Mapping)?.len();
    if bytes != layout()?.output().bytes {
        return Err(Error::Mapping);
    }
    let stats = latency(&mut samples)?;
    let redraw = latency(&mut redraws)?;
    let copy = latency(&mut copies)?;
    eprintln!("TD-GPU-CLIENT {chip:?} {path} 1919x1079 XRGB8888 pitch=7680 bytes={bytes} pixels=ok export=ok reuse=ok import=ok samples={SAMPLES} submit_to_fence={stats:?} encode_to_fence={redraw:?} copy_to_fence={copy:?}");
    Ok(())
}
