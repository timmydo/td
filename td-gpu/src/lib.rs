//! Offline GFX11 compute encoding. No submission or device access.
#![no_std]
#![forbid(unsafe_code)]

pub mod batch;
pub mod client;
pub mod frames;
pub mod scene;
mod wave32;

/// GC IP version from the device, distinct from the compiler's gfx number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chip {
    Gfx1103,
    Gfx1151,
}

// The program determines the user register count and thus the group ID registers.
macro_rules! dispatch {
    ($shader:expr, $va:expr, $dst:ident, $($arg:expr),+ ) => {
        dispatch!(@grid $shader, $va, 0,
            u32::from($dst.width).div_ceil(32), u32::from($dst.height), 1, $($arg),+)
    };
    (@grid $shader:expr, $va:expr, $extra:expr, $nx:expr, $ny:expr, $nz:expr, $($arg:expr),+ ) => {{
        let users = [$(stringify!($arg)),+].len() as u32;
        Dispatch {
            program: $shader,
            commands: [
                set_sh(2), PGM_LO, ($va >> 8) as u32, ($va >> 40) as u32,
                set_sh(2), PGM_RSRC1, WGP_MODE | MEM_ORDERED, (users << 1) | TGID_X | TGID_Y | $extra,
                set_sh(1), PGM_RSRC3, 0,
                set_sh(3), NUM_THREAD_X, 32, 1, 1,
                set_sh(users), USER_DATA_0, $($arg),+,
                DISPATCH_DIRECT, $nx, $ny, $nz,
                CS_ENABLE | START_AT_ZERO | WAVE32,
            ],
        }
    }};
}

impl Chip {
    pub const fn from_gc(major: u32, minor: u32, revision: u32) -> Option<Self> {
        match (major, minor, revision) {
            (11, 0, 1) => Some(Self::Gfx1103),
            (11, 5, 1) => Some(Self::Gfx1151),
            _ => None,
        }
    }

    /// One linear XRGB8888 fill. Both chips share these instructions and registers.
    pub fn fill(
        self,
        program_va: u64,
        target: Target,
        rgb: [u8; 3],
    ) -> Result<Dispatch<28>, Error> {
        target.check(program_va)?;
        let [r, g, b] = rgb;
        let color = u32::from_le_bytes([b, g, r, 0]);
        Ok(dispatch!(
            wave32::FILL,
            program_va,
            target,
            target.base as u32,
            (target.base >> 32) as u32,
            color,
            target.pitch,
            u32::from(target.width)
        ))
    }

    /// Transfer equally sized, pre-clipped rectangles with independent pitches.
    pub fn blit(
        self,
        program_va: u64,
        source: Target,
        target: Target,
        mode: Blit,
    ) -> Result<Dispatch<30>, Error> {
        let shader = match mode {
            Blit::Copy => wave32::COPY,
            Blit::Over => wave32::OVER,
        };
        self.transfer(program_va, source, target, shader)
    }

    /// Copy a snapshot without interpreting the high byte as padding.
    pub fn snapshot(
        self,
        program_va: u64,
        source: Target,
        target: Target,
    ) -> Result<Dispatch<30>, Error> {
        self.transfer(program_va, source, target, wave32::SNAPSHOT)
    }

    fn transfer(
        self,
        program_va: u64,
        source: Target,
        target: Target,
        shader: &'static [u32],
    ) -> Result<Dispatch<30>, Error> {
        if (source.width, source.height) != (target.width, target.height) {
            return Err(Error::Geometry);
        }
        let input = source.check(program_va)?;
        let output = target.check(program_va)?;
        if input.start < output.end && output.start < input.end {
            return Err(Error::Overlap);
        }
        Ok(dispatch!(
            shader,
            program_va,
            target,
            target.base as u32,
            (target.base >> 32) as u32,
            source.base as u32,
            (source.base >> 32) as u32,
            target.pitch,
            source.pitch,
            u32::from(target.width)
        ))
    }
    /// One opaque grid. Each wave covers one scanline of one cell.
    /// Both spans must be private and stable through fence retirement.
    pub fn glyph_grid(
        self,
        program_va: u64,
        source: GlyphGrid,
        target: Target,
    ) -> Result<Dispatch<35>, Error> {
        self.glyph_rows(program_va, source, target, 0)
    }

    fn glyph_rows(
        self,
        program_va: u64,
        source: GlyphGrid,
        target: Target,
        first: u16,
    ) -> Result<Dispatch<35>, Error> {
        let dst = target.check(program_va)?;
        let w = u32::from(source.cell_width);
        let h = u32::from(source.cell_height);
        let width = u32::from(target.width);
        let height = u32::from(target.height);
        if !(1..=32).contains(&w)
            || !(1..=32).contains(&h)
            || !width.is_multiple_of(w)
            || !height.is_multiple_of(h)
        {
            return Err(Error::Geometry);
        }
        let (cols, rows) = (width / w, height / h);
        let colors = source
            .base
            .checked_add(GlyphGrid::MASK_BYTES)
            .ok_or(Error::Address)?;
        let skip = 4 * u64::from(cols) * u64::from(first);
        let cells = colors.checked_add(256 * 4 + skip).ok_or(Error::Address)?;
        let required = cells - source.base + 4 * u64::from(cols) * u64::from(rows);
        if required > source.bytes {
            return Err(Error::Length);
        }
        let input = span(source.base, source.bytes, 4)?;
        for other in [dst, span(program_va, 256, 256)?] {
            if input.start < other.end && other.start < input.end {
                return Err(Error::Overlap);
            }
        }
        Ok(
            dispatch!(@grid wave32::GLYPH_GRID, program_va, TGID_Z, cols, rows, h,
                target.base as u32, (target.base >> 32) as u32,
                source.base as u32, (source.base >> 32) as u32,
                colors as u32, (colors >> 32) as u32,
                cells as u32, (cells >> 32) as u32,
                target.pitch, w, cols, h
            ),
        )
    }
}

/// 256 packed 32 × 32 A8 masks, then a 256-entry XRGB8888 coverage
/// table, then one little-endian u32 per cell in row order. Only the
/// low byte selects a mask. Cells sample its top left corner.
#[derive(Clone, Copy, Debug)]
pub struct GlyphGrid {
    pub base: u64,
    pub bytes: u64,
    pub cell_width: u8,
    pub cell_height: u8,
}

impl GlyphGrid {
    pub const MASK_BYTES: u64 = 256 * 32 * 32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blit {
    /// Copy XRGB8888 and clear the unused high byte.
    Copy,
    /// Premultiplied ARGB8888 over opaque XRGB8888.
    Over,
}

impl Target {
    fn check(self, program_va: u64) -> Result<core::ops::Range<u64>, Error> {
        let Target {
            base,
            bytes,
            pitch,
            width,
            height,
        } = self;
        let width = u32::from(width);
        let height = u32::from(height);
        let row = width * 4;
        if width == 0 || height == 0 || pitch < row || !pitch.is_multiple_of(4) {
            return Err(Error::Geometry);
        }
        // Each global access adds one unsigned 32-bit byte offset to the base.
        let last = (height - 1)
            .checked_mul(pitch)
            .and_then(|y| y.checked_add(row - 1))
            .ok_or(Error::Offset)?;
        if u64::from(last) >= bytes {
            return Err(Error::Length);
        }
        let program = span(program_va, 256, 256)?;
        let output = span(base, bytes, 4)?;
        if program.start < output.end && output.start < program.end {
            return Err(Error::Overlap);
        }

        Ok(output)
    }
}

/// A caller-owned linear span, starting at its top left. Pitch and length are bytes.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub base: u64,
    pub bytes: u64,
    pub pitch: u32,
    pub width: u16,
    pub height: u16,
}

/// Little-endian dwords. The PM4 fragment omits queue and cache management.
#[derive(Debug)]
pub struct Dispatch<const N: usize> {
    pub program: &'static [u32],
    pub commands: [u32; N],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Geometry,
    Offset,
    Length,
    Address,
    Overlap,
}

fn span(address: u64, bytes: u64, alignment: u64) -> Result<core::ops::Range<u64>, Error> {
    let end = address.checked_add(bytes).ok_or(Error::Address)?;
    if address == 0 || !address.is_multiple_of(alignment) || end > 1 << 47 {
        return Err(Error::Address);
    }
    Ok(address..end)
}

// Type 3 compute packets count dwords after the first two. Register
// offsets are in dwords relative to the SH register base (0x2c00).
const fn set_sh(values: u32) -> u32 {
    0xc000_7602 | (values << 16)
}
const NUM_THREAD_X: u32 = 0x207;
const PGM_LO: u32 = 0x20c;
const PGM_RSRC1: u32 = 0x212;
const PGM_RSRC3: u32 = 0x228;
/// Restore scheduling state at the start of every compute IB.
pub const COMPUTE_PREAMBLE: &[u32] = &[
    // RESOURCE_LIMITS, STATIC_THREAD_MGMT_SE0/1, TMPRING_SIZE, SE2/3.
    set_sh(6),
    0x215,
    0,
    u32::MAX,
    u32::MAX,
    0,
    u32::MAX,
    u32::MAX,
    // STATIC_THREAD_MGMT_SE4..7 and DISPATCH_INTERLEAVE.
    set_sh(5),
    0x22b,
    u32::MAX,
    u32::MAX,
    u32::MAX,
    u32::MAX,
    64,
    // USER_ACCUM_0..3.
    set_sh(4),
    0x224,
    0,
    0,
    0,
    0,
];
const USER_DATA_0: u32 = 0x240;
const WGP_MODE: u32 = 1 << 29;
const MEM_ORDERED: u32 = 1 << 30;
const TGID_X: u32 = 1 << 7;
const TGID_Y: u32 = 1 << 8;
const TGID_Z: u32 = 1 << 9;
const DISPATCH_DIRECT: u32 = 0xc003_1502;
const CS_ENABLE: u32 = 1;
const START_AT_ZERO: u32 = 1 << 2;
const WAVE32: u32 = 1 << 15;

#[cfg(test)]
mod tests;
