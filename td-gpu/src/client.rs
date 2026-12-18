//! Client-side rendering into a separate linear XRGB8888 image.
//! Only the image may leave the client's GPU address space.
use crate::{batch, scene::Step, span, Chip, Error, GlyphGrid, Target};

const SLOT: usize = 64;
const CODE: usize = 2 * SLOT;
/// Two shader slots followed by the largest padded three-step IB.
pub const WORDS: usize = CODE + 3 * SLOT;

/// Layout of one client image in a fresh GPU address space. Leave a
/// guard page between each allocation. No address comes from the grid.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    input_bytes: u64,
    output: Target,
    cell: Option<(u8, u8)>,
}

impl Layout {
    pub const PAGE: u64 = 4096;
    pub const EXECUTABLE: u64 = 1 << 32;
    pub const INPUT: u64 = Self::EXECUTABLE + 2 * Self::PAGE;
    pub const MAX_BYTES: u64 = 32 * 1024 * 1024;

    pub fn new(width: u16, height: u16, cell: (u8, u8)) -> Result<Self, Error> {
        let (_, _, grid) = dimensions(width, height, cell)?;
        Self::layout(width, height, Some(cell), grid)
    }

    /// Sixteen 256-entry XRGB ramps followed by tight coverage or literal words.
    pub fn text(width: u16, height: u16) -> Result<Self, Error> {
        Self::layout(
            width,
            height,
            None,
            16384 + 4 * u64::from(width) * u64::from(height),
        )
    }

    fn layout(width: u16, height: u16, cell: Option<(u8, u8)>, grid: u64) -> Result<Self, Error> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(Error::Geometry);
        }
        let pitch = (u32::from(width) * 4).next_multiple_of(256);
        let bytes = (u64::from(pitch) * u64::from(height)).next_multiple_of(Self::PAGE);
        let input_bytes = grid.next_multiple_of(Self::PAGE);
        if bytes > Self::MAX_BYTES || input_bytes > Self::MAX_BYTES {
            return Err(Error::Length);
        }
        Ok(Self {
            input_bytes,
            output: Target {
                base: Self::INPUT + input_bytes + Self::PAGE,
                bytes,
                pitch,
                width,
                height,
            },
            cell,
        })
    }

    pub fn input_bytes(self) -> u64 {
        self.input_bytes
    }

    pub fn output(self) -> Target {
        self.output
    }

    /// Repaint all cells intersecting a nonempty pixel band. Supply the
    /// full grid. Margins and all other rows must already be correct.
    pub fn encode_rows<'a>(
        self,
        chip: Chip,
        grid: &[u8],
        pixels: core::ops::Range<usize>,
        storage: &'a mut [u32; WORDS],
    ) -> Result<Submission<'a>, Error> {
        encode(
            chip,
            Self::EXECUTABLE,
            Self::INPUT,
            Grid {
                cell: self.cell.ok_or(Error::Geometry)?,
                bytes: grid,
                pixels: Some(pixels),
            },
            self.output,
            storage,
        )
    }

    pub fn encode<'a>(
        self,
        chip: Chip,
        grid: &[u8],
        storage: &'a mut [u32; WORDS],
    ) -> Result<Submission<'a>, Error> {
        let Some(cell) = self.cell else {
            return self.encode_text(chip, grid, storage);
        };
        glyph_frame(
            chip,
            Self::EXECUTABLE,
            Self::INPUT,
            cell,
            grid,
            self.output,
            storage,
        )
    }

    fn encode_text<'a>(
        self,
        chip: Chip,
        data: &[u8],
        storage: &'a mut [u32; WORDS],
    ) -> Result<Submission<'a>, Error> {
        let pitch = u32::from(self.output.width) * 4;
        if data.len() as u64 != 16384 + u64::from(pitch) * u64::from(self.output.height) {
            return Err(Error::Length);
        }
        let input = Target {
            base: Self::INPUT,
            bytes: self.input_bytes,
            pitch,
            ..self.output
        };
        let job = chip.transfer(Self::EXECUTABLE, input, self.output, crate::wave32::TEXT)?;
        let (code, commands) = storage.split_at_mut_checked(CODE).ok_or(Error::Length)?;
        code.fill(0xbf9f_0000);
        code.get_mut(..job.program.len())
            .ok_or(Error::Length)?
            .copy_from_slice(job.program);
        let words = batch::encode(&[Step::Copy(job)], commands)
            .map_err(|_| Error::Length)?
            .len();
        Ok(Submission {
            upload: storage.get(..CODE + words).ok_or(Error::Length)?,
            ib: Self::EXECUTABLE + CODE as u64 * 4,
            ib_bytes: (words * 4) as u32,
        })
    }
}

fn dimensions(
    surface_width: u16,
    surface_height: u16,
    cell: (u8, u8),
) -> Result<(u16, u16, u64), Error> {
    let (w, h) = (u16::from(cell.0), u16::from(cell.1));
    if !(1..=32).contains(&w) || !(1..=32).contains(&h) {
        return Err(Error::Geometry);
    }
    let cols = surface_width / w;
    let rows = surface_height / h;
    if cols == 0 || rows == 0 {
        return Err(Error::Geometry);
    }
    let cells = u64::from(cols) * u64::from(rows);
    Ok((
        cols * w,
        rows * h,
        GlyphGrid::MASK_BYTES + 256 * 4 + cells * 4,
    ))
}

/// Upload the entire prefix at the supplied executable address. Submit
/// only the indicated indirect buffer after both uploads are visible.
#[derive(Debug)]
pub struct Submission<'a> {
    pub upload: &'a [u32],
    pub ib: u64,
    pub ib_bytes: u32,
}

/// Encode the complete grid and both margins. The caller owns distinct
/// mappings for executable storage, the exact grid bytes at `input` and
/// a dedicated output object. Keep all three pinned through retirement.
/// The output must already have zeroed padding and allocation slack.
pub fn glyph_frame<'a>(
    chip: Chip,
    executable: u64,
    input: u64,
    cell: (u8, u8),
    grid: &[u8],
    output: Target,
    storage: &'a mut [u32; WORDS],
) -> Result<Submission<'a>, Error> {
    encode(
        chip,
        executable,
        input,
        Grid {
            cell,
            bytes: grid,
            pixels: None,
        },
        output,
        storage,
    )
}

struct Grid<'a> {
    cell: (u8, u8),
    bytes: &'a [u8],
    pixels: Option<core::ops::Range<usize>>,
}

fn encode<'a>(
    chip: Chip,
    executable: u64,
    input: u64,
    Grid {
        cell,
        bytes: grid,
        pixels,
    }: Grid<'_>,
    output: Target,
    storage: &'a mut [u32; WORDS],
) -> Result<Submission<'a>, Error> {
    let (width, height, bytes) = dimensions(output.width, output.height, cell)?;
    if grid.len() as u64 != bytes {
        return Err(Error::Length);
    }
    let code = span(executable, WORDS as u64 * 4, 256)?;
    let src = span(input, bytes, 4)?;
    let dst = output.check(executable)?;
    for (a, b) in [(&src, &code), (&src, &dst), (&dst, &code)] {
        if a.start < b.end && b.start < a.end {
            return Err(Error::Overlap);
        }
    }

    let source = GlyphGrid {
        base: input,
        bytes,
        cell_width: cell.0,
        cell_height: cell.1,
    };
    let (first, output) = if let Some(pixels) = pixels {
        if pixels.is_empty() || pixels.end > usize::from(height) {
            return Err(Error::Geometry);
        }
        let h = u16::from(cell.1);
        let first = pixels.start as u16 / h;
        let last = (pixels.end as u16).div_ceil(h);
        let offset = u64::from(first * h) * u64::from(output.pitch);
        (
            first,
            Target {
                base: output.base.checked_add(offset).ok_or(Error::Address)?,
                bytes: output.bytes.checked_sub(offset).ok_or(Error::Length)?,
                width,
                height: (last - first) * h,
                ..output
            },
        )
    } else {
        (0, output)
    };
    let height = height.min(output.height);
    let job = chip.glyph_rows(
        executable,
        source,
        Target {
            width,
            height,
            ..output
        },
        first,
    )?;
    let (programs, commands) = storage.split_at_mut_checked(CODE).ok_or(Error::Length)?;
    programs.fill(0xbf9f_0000); // S_CODE_END
    let (glyph_code, fill_code) = programs.split_at_mut_checked(SLOT).ok_or(Error::Length)?;
    glyph_code
        .get_mut(..job.program.len())
        .ok_or(Error::Length)?
        .copy_from_slice(job.program);
    let mut steps = [Step::Glyphs(job), Step::Unused, Step::Unused];
    let mut count = 1;
    // Each margin owns a disjoint rectangle. Never clear the grid twice.
    let &[b, g, r, _] = grid
        .get(GlyphGrid::MASK_BYTES as usize..)
        .and_then(|tail| tail.first_chunk::<4>())
        .ok_or(Error::Length)?;
    for (offset, width, height) in [
        (u64::from(width) * 4, output.width - width, height),
        (
            u64::from(height) * u64::from(output.pitch),
            output.width,
            output.height - height,
        ),
    ] {
        if width == 0 || height == 0 {
            continue;
        }
        let margin = Target {
            base: output.base.checked_add(offset).ok_or(Error::Address)?,
            bytes: output.bytes.checked_sub(offset).ok_or(Error::Length)?,
            width,
            height,
            ..output
        };
        let fill = chip.fill(executable + SLOT as u64 * 4, margin, [r, g, b])?;
        fill_code
            .get_mut(..fill.program.len())
            .ok_or(Error::Length)?
            .copy_from_slice(fill.program);
        *steps.get_mut(count).ok_or(Error::Length)? = Step::Fill(fill);
        count += 1;
    }
    let plan = steps.get(..count).ok_or(Error::Length)?;
    let words = batch::encode(plan, commands)
        .map_err(|_| Error::Length)?
        .len();
    Ok(Submission {
        upload: storage.get(..CODE + words).ok_or(Error::Length)?,
        ib: executable + CODE as u64 * 4,
        ib_bytes: (words * 4) as u32,
    })
}
