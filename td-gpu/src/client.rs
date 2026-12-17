//! Client-side rendering into a separate linear XRGB8888 image.
//! Only the image may leave the client's GPU address space.
use crate::{batch, scene::Step, span, Chip, Error, GlyphGrid, Target};

const SLOT: usize = 64;
const CODE: usize = 2 * SLOT;
/// Two shader slots followed by the largest padded three-step IB.
pub const WORDS: usize = CODE + 3 * SLOT;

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
    let (w, h) = (u16::from(cell.0), u16::from(cell.1));
    if !(1..=32).contains(&w) || !(1..=32).contains(&h) {
        return Err(Error::Geometry);
    }
    let width = output.width / w * w;
    let height = output.height / h * h;
    if width == 0 || height == 0 {
        return Err(Error::Geometry);
    }
    let cells = u64::from(width / w) * u64::from(height / h);
    let bytes = GlyphGrid::MASK_BYTES + 256 * 4 + cells * 4;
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
    let job = chip.glyph_grid(
        executable,
        source,
        Target {
            width,
            height,
            ..output
        },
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
