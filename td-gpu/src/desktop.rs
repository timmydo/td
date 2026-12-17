//! Full-size offscreen scene. Generate and verify the large regions
//! word by word so the helper needs only its four small host pages.
use super::{over, Error, Image, Pass, Result, CANARY, COLOR, OUTPUT, PAGE};
use td_gpu::{
    batch,
    scene::{Layer, Rect, Scene, Step},
    Blit, Chip, Target,
};

const VIDEO: usize = 1280 * 720;
pub(super) const INPUT_WORDS: usize = VIDEO + 640 * 480;
pub(super) const OUTPUT_WORDS: usize = 1920 * 1080;
pub(super) const WORDS: usize = INPUT_WORDS + OUTPUT_WORDS;
const INPUT: u64 = OUTPUT + PAGE;
const SCREEN: u64 = INPUT + 4 * INPUT_WORDS as u64;

pub(super) fn encode(chip: Chip, image: &mut Image, pass: Pass) -> Result<()> {
    let output = Target {
        base: SCREEN,
        bytes: 4 * OUTPUT_WORDS as u64,
        pitch: 1920 * 4,
        width: 1920,
        height: 1080,
    };
    let video = Target {
        base: INPUT,
        bytes: 4 * VIDEO as u64,
        pitch: 1280 * 4,
        width: 1280,
        height: 720,
    };
    let popup = Target {
        base: INPUT + 4 * VIDEO as u64,
        bytes: 640 * 480 * 4,
        pitch: 640 * 4,
        width: 640,
        height: 480,
    };
    let layers = [
        Layer {
            source: video,
            x: 160,
            y: 96,
            mode: Blit::Copy,
        },
        Layer {
            source: video,
            x: -481,
            y: 640,
            mode: Blit::Copy,
        },
        Layer {
            source: popup,
            x: if pass == Pass::Move { 769 } else { 1103 },
            y: 631,
            mode: Blit::Over,
        },
    ];
    let scene = Scene {
        chip,
        programs: super::BASE,
        output,
        background: COLOR,
    };
    let rect = if pass == Pass::Move {
        // Repaint the union of the old and new popup bounds.
        Rect {
            x: 769,
            y: 631,
            width: 974,
            height: 449,
        }
    } else {
        Rect {
            x: 0,
            y: 0,
            width: output.width,
            height: output.height,
        }
    };
    let mut steps = [const { Step::Unused }; 4];
    let plan = scene
        .plan(rect, &layers, &mut steps)
        .map_err(|_| Error::Encoding)?;
    let [_, commands, ..] = image;
    let start = pass.offset() as usize / 4;
    let space = commands.get_mut(start..).ok_or(Error::Encoding)?;
    let ib = batch::encode(plan, space).map_err(|_| Error::Encoding)?;
    if ib.len() != pass.bytes() as usize / 4 {
        return Err(Error::Encoding);
    }
    Ok(())
}

// Reinterpret the existing read-only video pattern as masks, ramp and
// indices. The desktop and grid can share an upload and the same mappings.
pub(super) fn glyphs(
    chip: Chip,
    program: u64,
) -> core::result::Result<td_gpu::Dispatch<35>, td_gpu::Error> {
    chip.glyph_grid(
        program,
        td_gpu::GlyphGrid {
            base: INPUT,
            bytes: 4 * VIDEO as u64,
            cell_width: 10,
            cell_height: 21,
        },
        Target {
            base: SCREEN,
            bytes: 4 * OUTPUT_WORDS as u64,
            pitch: 1920 * 4,
            width: 1910,
            height: 1071,
        },
    )
}

fn video(i: usize) -> u32 {
    let x = (i % 1280) as u8;
    let y = (i / 1280) as u8;
    u32::from_le_bytes([x, y, x ^ y, 0x5a])
}
fn popup(i: usize) -> u32 {
    let a = (i as u8).wrapping_mul(37);
    u32::from_le_bytes([a / 2, a / 3, a, a])
}

pub(super) fn initial(i: usize) -> u32 {
    if i < VIDEO {
        video(i)
    } else if i < INPUT_WORDS {
        popup(i - VIDEO)
    } else {
        CANARY
    }
}

/// Destination coordinates, independent of the planner's intersections.
pub(super) fn expected(i: usize, pass: Pass) -> u32 {
    if i < INPUT_WORDS || !matches!(pass, Pass::Desktop | Pass::Move | Pass::Glyphs) {
        return initial(i);
    }
    let p = i - INPUT_WORDS;
    let (x, y) = (p % 1920, p / 1920);
    if pass == Pass::Glyphs && x < 1910 && y < 1071 {
        let palette = 256 * 32 * 32 / 4;
        let cell = (y / 21) * 191 + x / 10;
        let id = (video(palette + 256 + cell) & 255) as usize;
        let byte = (id * 32 + y % 21) * 32 + x % 10;
        let coverage = (video(byte / 4) >> (8 * (byte % 4))) & 255;
        return video(palette + coverage as usize) & 0xffffff;
    }
    let mut rgb = if y >= 640 && x < 799 {
        video((y - 640) * 1280 + x + 481) & 0x00ffffff
    } else if (160..1440).contains(&x) && (96..816).contains(&y) {
        video((y - 96) * 1280 + x - 160) & 0x00ffffff
    } else {
        0x006723e1
    };
    let left = if pass == Pass::Move { 769 } else { 1103 };
    if (left..left + 640).contains(&x) && y >= 631 {
        rgb = over(rgb, popup((y - 631) * 640 + x - left));
    }
    rgb
}
