//! Fixed-cell glyph and hint mark streams.
use crate::{hint, Draw, GlyphStyle, Primitive, Rect};
use td_font::prose::{Scale, CELL_WIDTH};

/// A run of scalars painted left to right from `origin` inside `bounds`,
/// one cell each at the surface's scale, clipped to `damage`; a control
/// scalar draws as the replacement character.
pub fn text_run(
    scale: Scale,
    chars: impl Iterator<Item = char>,
    (x, y): (i64, i64),
    bounds: Rect,
    style: GlyphStyle,
    damage: Rect,
    sink: &mut dyn FnMut(Draw),
) {
    let Some(clip) = bounds.intersection(damage) else {
        return;
    };
    let cw = (CELL_WIDTH * scale.value()) as i64;
    let slots = (bounds
        .x
        .saturating_add(i64::from(bounds.width))
        .saturating_sub(x)
        / cw)
        .max(0) as usize;
    for (index, scalar) in chars.take(slots).enumerate() {
        let scalar = if scalar.is_control() {
            '\u{fffd}'
        } else {
            scalar
        };
        sink(Draw {
            clip,
            primitive: Primitive::Glyph {
                x: x.saturating_add(index as i64 * cw),
                y,
                scalar,
                style,
            },
        });
    }
}

/// A run of scalars in the hint face painted left to right from
/// `origin` inside `bounds`, `hint::ADVANCE` apart at the surface's
/// scale, as many as fit whole (the last needs no space after it),
/// clipped to `damage`; a scalar the face lacks draws as its box.
pub fn hint_run(
    scale: Scale,
    chars: impl Iterator<Item = char>,
    (x, y): (i64, i64),
    bounds: Rect,
    ink: u32,
    damage: Rect,
    sink: &mut dyn FnMut(Draw),
) {
    let Some(clip) = bounds.intersection(damage) else {
        return;
    };
    let advance = (hint::ADVANCE * scale.value()) as i64;
    let space = ((hint::ADVANCE - hint::WIDTH) * scale.value()) as i64;
    let slots = (bounds
        .x
        .saturating_add(i64::from(bounds.width))
        .saturating_sub(x)
        .saturating_add(space)
        / advance)
        .max(0) as usize;
    for (index, scalar) in chars.take(slots).enumerate() {
        sink(Draw {
            clip,
            primitive: Primitive::Mark {
                x: x.saturating_add(index as i64 * advance),
                y,
                scalar,
                ink,
            },
        });
    }
}
