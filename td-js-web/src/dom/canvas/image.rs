//! Canvas-to-canvas nearest-neighbour sampling in device space.
use super::path::Input;
use super::*;

pub(super) struct Surface {
    pub id: NodeId,
    pub width: usize,
    pub height: usize,
}

impl Surface {
    fn pixel(&self, x: usize, y: usize) -> core::ops::Range<usize> {
        let start = (y * self.width + x) * 4;
        start..start + 4
    }
}

fn rect(input: &mut Input<'_>) -> Result<[f64; 4], BindingError> {
    let mut x = input.number()?;
    let mut y = input.number()?;
    let w = input.number()?;
    let h = input.number()?;
    // Negative extent moves the origin, without mirroring pixels.
    if w < 0. {
        x += w;
    }
    if h < 0. {
        y += h;
    }
    Ok([x, y, w.abs(), h.abs()])
}

fn span(start: f64, dx: f64, dy: f64, limit: usize) -> core::ops::Range<usize> {
    let lo = start + dx.min(0.) + dy.min(0.);
    let hi = start + dx.max(0.) + dy.max(0.);
    if hi <= 0.0 || lo >= limit as f64 {
        return 0..0;
    }
    (lo as usize).min(limit)..(hi as usize).saturating_add(1).min(limit)
}

const TIE: f64 = 1.0 / 4294967296.0;

// A centre on a texel edge takes the higher index, even when an
// inexact scale places it a few rounding errors below that edge.
fn sample(at: f64) -> f64 {
    let boundary = f64::from((at + 0.5) as u32);
    if (at - boundary).abs() <= TIE {
        boundary
    } else {
        at
    }
}

// Apply the same half-open convention to either orientation.
fn inside(value: f64, span: f64) -> bool {
    let tolerance = span * TIE;
    value >= -tolerance && value < span - tolerance
}

pub(super) fn draw(
    host: &mut dyn Host,
    call: &mut Binding<'_>,
    maps: &mut Bitmaps,
    src: Surface,
    dst: Surface,
) -> Result<bool, BindingError> {
    let mut input = Input(call.buffer_source(4)?.ok_or(LIMIT)?);
    let [sx, sy, sw, sh] = rect(&mut input)?;
    let [x, y, w, h] = rect(&mut input)?;
    let (a, b, c, d, e, f) = (
        input.number()?,
        input.number()?,
        input.number()?,
        input.number()?,
        input.number()?,
        input.number()?,
    );
    let alpha = input.number()?;
    if !input.0.is_empty()
        || !(0.0..=1.0).contains(&alpha)
        || src.width == 0
        || src.height == 0
        || src.width > AXIS
        || src.height > AXIS
        || src.width * src.height > PIXELS
        || dst.width > AXIS
        || dst.height > AXIS
        || dst.width * dst.height > PIXELS
    {
        return Err(LIMIT);
    }
    let det = a * d - b * c;
    if sx >= src.width as f64 || sy >= src.height as f64 || sx + sw <= 0.0 || sy + sh <= 0.0 {
        return Ok(false);
    }
    if det == 0. || alpha == 0. || w == 0. || h == 0. || sw == 0. || sh == 0. {
        return Ok(false);
    }
    let left = a * x + c * y + e;
    let top = b * x + d * y + f;
    let xs = span(left, a * w, c * h, dst.width);
    let ys = span(top, b * w, d * h, dst.height);
    if xs.is_empty() || ys.is_empty() {
        return Ok(false);
    }
    let Some(source) = maps.items.iter().position(|item| item.id == src.id) else {
        // A canvas without a context is transparent.
        return Ok(false);
    };
    let target = maps
        .items
        .iter()
        .position(|item| item.id == dst.id)
        .ok_or(LIMIT)?;
    let mut snapshot: Option<BudgetVec<u8>> = None;
    let (from, to): (Option<&[u8]>, &mut [u8]) = if source == target {
        (None, &mut maps.items.get_mut(target).ok_or(BAD)?.pixels)
    } else {
        let (left, right) = maps
            .items
            .split_at_mut_checked(source.max(target))
            .ok_or(BAD)?;
        let first = &mut left.get_mut(source.min(target)).ok_or(BAD)?.pixels;
        let last = &mut right.first_mut().ok_or(BAD)?.pixels;
        if source < target {
            (Some(first), last)
        } else {
            (Some(last), first)
        }
    };
    call.charge((xs.len() * ys.len()) as u32);
    // Keep the inverse in determinant units until sampling. Two
    // divisions can round an exact source boundary to the wrong side.
    let sign = det.signum();
    let (du, dv) = (w * det.abs(), h * det.abs());
    let mut changed = false;
    for row in ys {
        check(host)?;
        let p = row as f64 + 0.5 - top;
        for col in xs.start..xs.end {
            let q = col as f64 + 0.5 - left;
            let u = (d * q - c * p) * sign;
            let v = (a * p - b * q) * sign;
            if !inside(u, du) || !inside(v, dv) {
                continue;
            }
            let i = sample((sx * du + sw * u.max(0.0)) / du).max(sx);
            let j = sample((sy * dv + sh * v.max(0.0)) / dv).max(sy);
            if i >= sx + sw
                || j >= sy + sh
                || !(0.0..src.width as f64).contains(&i)
                || !(0.0..src.height as f64).contains(&j)
            {
                continue;
            }
            let pixels = from
                .or_else(|| snapshot.as_ref().map(|s| s.as_slice()))
                .unwrap_or(to);
            let [r, g, b, a] = pixels.get(src.pixel(i as usize, j as usize)).ok_or(BAD)? else {
                return Err(BAD.into());
            };
            let opacity = (f64::from(*a) * alpha + 0.5) as u8;
            if opacity != 0 {
                let color = [*r, *g, *b, opacity];
                // A clipping or transparency no-op needs no self-copy.
                if from.is_none() && snapshot.is_none() {
                    call.charge((to.len() / 4) as u32);
                    let mut copy = call.byte_storage(to.len())?;
                    for part in to.chunks(4096) {
                        check(host)?;
                        copy.try_extend_from_slice(part)
                            .map_err(Termination::from)?;
                    }
                    snapshot = Some(copy);
                }
                blend(to.get_mut(dst.pixel(col, row)).ok_or(BAD)?, color)?;
                changed = true;
            }
        }
    }
    Ok(changed)
}
