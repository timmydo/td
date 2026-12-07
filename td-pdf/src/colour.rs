//! Colour spaces to sRGB (DESIGN.md §6.2): the device spaces, CalGray
//! and CalRGB as their device spaces, ICCBased by its alternate, Lab by
//! CIE's formula, Indexed, Separation and DeviceN through their tint
//! transforms; within `MAX_COLOR_DEPTH`.

use crate::function::{interpolate, Context, MAX_COMPONENTS};
use crate::store::{Array, Object, Value};
use crate::{Effort, Error, MAX_COLOR_DEPTH};
use td_math::f64 as math;

/// A colour space as the graphics state holds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Space {
    Gray,
    Rgb,
    Cmyk,
    /// A pattern: a shading or coloured tiling pattern painted (DESIGN.md
    /// §6.6), an uncoloured one a gap.
    Pattern,
    /// One of the spaces an array names, with its component count.
    Array {
        value: Value,
        n: usize,
    },
    /// One this reader does not convert.
    Other,
}

impl Space {
    /// The space's components; none for a pattern or one not converted.
    pub(crate) fn components(self) -> Option<usize> {
        match self {
            Space::Gray => Some(1),
            Space::Rgb => Some(3),
            Space::Cmyk => Some(4),
            Space::Array { n, .. } => Some(n),
            Space::Pattern | Space::Other => None,
        }
    }
}

/// A colour's components.
pub(crate) type Components = [f64; MAX_COMPONENTS];

/// The colour space a name or array names, and its initial colour (ISO
/// 32000-2 §8.6: zero, but black in CMYK, the first index in Indexed
/// and full tint in Separation and DeviceN); none if it is not a space
/// this reader reads.
pub(crate) fn parse_space(
    cx: &mut Context<'_, '_>,
    value: Value,
    depth: usize,
    effort: &mut Effort,
) -> Result<Option<(Space, Components)>, Error> {
    if depth >= MAX_COLOR_DEPTH {
        return Ok(None);
    }
    let value = cx.doc.resolve(value, effort)?;
    let mut initial = [0.0; MAX_COMPONENTS];
    let device = |name: &[u8]| match name {
        b"DeviceGray" | b"CalGray" => Some(Space::Gray),
        b"DeviceRGB" | b"CalRGB" => Some(Space::Rgb),
        b"DeviceCMYK" => Some(Space::Cmyk),
        b"Pattern" => Some(Space::Pattern),
        _ => None,
    };
    let array = match cx.doc.object(value) {
        Object::Name(name) => {
            let space = device(name).filter(|_| !matches!(name, b"CalGray" | b"CalRGB"));
            if space == Some(Space::Cmyk) {
                initial[3] = 1.0;
            }
            return Ok(space.map(|s| (s, initial)));
        }
        Object::Array(array) => array,
        _ => return Ok(None),
    };
    let Some(family) = array.get(0) else {
        return Ok(None);
    };
    let family = cx.doc.resolve(family, effort)?;
    let Object::Name(family) = cx.doc.object(family) else {
        return Ok(None);
    };
    let n = match family {
        // In an array, the device families are as their names; CalGray
        // and CalRGB are drawn as the device spaces they stand for.
        b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK" | b"Pattern" | b"CalGray" | b"CalRGB" => {
            let space = device(family);
            if space == Some(Space::Cmyk) {
                initial[3] = 1.0;
            }
            return Ok(space.map(|s| (s, initial)));
        }
        b"Lab" => {
            // The initial colour, L* 0 and a* and b* 0 held to the range.
            let ranges = lab_ranges(cx, array, effort)?;
            initial[1] = 0.0f64.clamp(ranges[0], ranges[1]);
            initial[2] = 0.0f64.clamp(ranges[2], ranges[3]);
            3
        }
        b"ICCBased" => {
            let Some(n) = icc_components(cx, array, effort)? else {
                return Ok(None);
            };
            n
        }
        b"Indexed" => 1,
        b"Separation" => {
            initial[0] = 1.0;
            1
        }
        b"DeviceN" => {
            let Some(names) = array.get(1) else {
                return Ok(None);
            };
            let names = cx.doc.resolve(names, effort)?;
            let Object::Array(names) = cx.doc.object(names) else {
                return Ok(None);
            };
            let n = names.len();
            if n == 0 || n > MAX_COMPONENTS {
                return Ok(None);
            }
            for slot in initial.iter_mut().take(n) {
                *slot = 1.0;
            }
            n
        }
        _ => return Ok(None),
    };
    Ok(Some((Space::Array { value, n }, initial)))
}

/// `components` in `space` to sRGB, each held to 0..1; none if the space
/// does not hold together or its function cannot be evaluated.
pub(crate) fn convert(
    cx: &mut Context<'_, '_>,
    space: Space,
    components: &[f64],
    depth: usize,
    effort: &mut Effort,
) -> Result<Option<[f32; 3]>, Error> {
    // Whatever a space computes, the device is given finite colours.
    Ok(convert_any(cx, space, components, depth, effort)?
        .filter(|rgb| rgb.iter().all(|v| v.is_finite())))
}

fn convert_any(
    cx: &mut Context<'_, '_>,
    space: Space,
    components: &[f64],
    depth: usize,
    effort: &mut Effort,
) -> Result<Option<[f32; 3]>, Error> {
    // A component that is not finite is no colour, rather than a range's
    // end that clamping would make of it.
    if components.iter().any(|v| !v.is_finite()) {
        return Ok(None);
    }
    let c = |i: usize| components.get(i).copied().unwrap_or(0.0).clamp(0.0, 1.0);
    let (value, n) = match space {
        Space::Gray => return Ok(Some([c(0) as f32; 3])),
        Space::Rgb => return Ok(Some([c(0) as f32, c(1) as f32, c(2) as f32])),
        Space::Cmyk => {
            let k = c(3);
            let ink = |v: f64| (1.0 - (v + k)).clamp(0.0, 1.0) as f32;
            return Ok(Some([ink(c(0)), ink(c(1)), ink(c(2))]));
        }
        Space::Pattern | Space::Other => return Ok(None),
        Space::Array { value, n } => (value, n),
    };
    if depth >= MAX_COLOR_DEPTH || components.len() != n {
        return Ok(None);
    }
    let Object::Array(array) = cx.doc.object(value) else {
        return Ok(None);
    };
    let Some(family) = array.get(0) else {
        return Ok(None);
    };
    let family = cx.doc.resolve(family, effort)?;
    let Object::Name(family) = cx.doc.object(family) else {
        return Ok(None);
    };
    match family {
        b"Lab" => {
            let ranges = lab_ranges(cx, array, effort)?;
            let a = components
                .get(1)
                .copied()
                .unwrap_or(0.0)
                .clamp(ranges[0], ranges[1]);
            let b = components
                .get(2)
                .copied()
                .unwrap_or(0.0)
                .clamp(ranges[2], ranges[3]);
            let l = components.first().copied().unwrap_or(0.0).clamp(0.0, 100.0);
            Ok(lab_to_srgb(l, a, b))
        }
        b"ICCBased" => {
            // Its alternate where it names one, else the device space of
            // its component count.
            let Some(stream) = array.get(1) else {
                return Ok(None);
            };
            let Some(dict) = cx.doc.dict(stream, effort)? else {
                return Ok(None);
            };
            let alternate = cx.doc.get(dict, b"Alternate", effort)?;
            if alternate != Value::NULL {
                if let Some((alt, _)) = parse_space(cx, alternate, depth + 1, effort)? {
                    if alt.components() == Some(n) {
                        return convert(cx, alt, components, depth + 1, effort);
                    }
                }
            }
            let device = match n {
                1 => Space::Gray,
                3 => Space::Rgb,
                4 => Space::Cmyk,
                _ => return Ok(None),
            };
            convert(cx, device, components, depth + 1, effort)
        }
        b"Indexed" => indexed(cx, array, components, depth, effort),
        b"Separation" | b"DeviceN" => {
            let (Some(alternate), Some(tint)) = (array.get(2), array.get(3)) else {
                return Ok(None);
            };
            let Some((alt, _)) = parse_space(cx, alternate, depth + 1, effort)? else {
                return Ok(None);
            };
            // The alternate is a device or CIE-based space, never a
            // special one (ISO 32000-2 §8.6.6.4, §8.6.6.5).
            if matches!(alt, Space::Pattern | Space::Other) || special(cx, alt, effort)? {
                return Ok(None);
            }
            let Some(outputs) = cx.evaluate(tint, components, 0, effort)? else {
                return Ok(None);
            };
            if alt.components() != Some(outputs.len) {
                return Ok(None);
            }
            convert(cx, alt, outputs.as_slice(), depth + 1, effort)
        }
        _ => Ok(None),
    }
}

/// An Indexed space's colour: the base space's components at the index,
/// each byte of the lookup table onto its range.
fn indexed(
    cx: &mut Context<'_, '_>,
    array: Array,
    components: &[f64],
    depth: usize,
    effort: &mut Effort,
) -> Result<Option<[f32; 3]>, Error> {
    let (Some(base), Some(hival), Some(lookup)) = (array.get(1), array.get(2), array.get(3)) else {
        return Ok(None);
    };
    let Some((base_space, _)) = parse_space(cx, base, depth + 1, effort)? else {
        return Ok(None);
    };
    let Some(m) = base_space.components() else {
        return Ok(None);
    };
    let hival = cx.doc.resolve(hival, effort)?;
    let Object::Int(hival) = cx.doc.object(hival) else {
        return Ok(None);
    };
    if !(0..=255).contains(&hival) {
        return Ok(None);
    }
    let index =
        math::round(components.first().copied().unwrap_or(0.0)).clamp(0.0, hival as f64) as usize;
    // The base is any space but Indexed and Pattern (ISO 32000-2
    // §8.6.6.3); each byte goes onto its component's range.
    if matches!(family(cx, base_space, effort)?, Some(Family::Indexed)) {
        return Ok(None);
    }
    let ranges = component_ranges(cx, base_space, m, effort)?;
    let lookup = cx.doc.resolve(lookup, effort)?;
    let stream = matches!(cx.doc.object(lookup), Object::Stream(_));
    let entry = if stream {
        match crate::function::lenient(cx.doc.stream(lookup, cx.limit, cx.budget, effort))? {
            Some(decoded) if decoded.image.is_none() => {
                entry_at(decoded.bytes(), index, m, &ranges)
            }
            _ => None,
        }
    } else {
        match cx.doc.object(lookup) {
            Object::String(bytes) => entry_at(bytes, index, m, &ranges),
            _ => None,
        }
    };
    let Some(entry) = entry else {
        return Ok(None);
    };
    convert(
        cx,
        base_space,
        entry.get(..m).unwrap_or(&[]),
        depth + 1,
        effort,
    )
}

/// The lookup table's entry at `index`, `m` bytes onto their ranges.
fn entry_at(bytes: &[u8], index: usize, m: usize, ranges: &Ranges) -> Option<Components> {
    let start = index.checked_mul(m)?;
    let slice = bytes.get(start..start.checked_add(m)?)?;
    let mut entry = [0.0; MAX_COMPONENTS];
    for (i, (slot, &byte)) in entry.iter_mut().zip(slice).enumerate() {
        let (lo, hi) = (ranges.get(2 * i).copied()?, ranges.get(2 * i + 1).copied()?);
        *slot = interpolate(f64::from(byte), 0.0, 255.0, lo, hi);
    }
    Some(entry)
}

/// Each component's range, in pairs.
pub(crate) type Ranges = [f64; 2 * MAX_COMPONENTS];

/// The families whose components or nesting this reader tells apart.
#[derive(Clone, Copy, PartialEq)]
enum Family {
    Lab,
    IccBased,
    Indexed,
    Separation,
    DeviceN,
}

/// The family of an array space; none for a device space or another.
fn family(
    cx: &mut Context<'_, '_>,
    space: Space,
    effort: &mut Effort,
) -> Result<Option<Family>, Error> {
    let Space::Array { value, .. } = space else {
        return Ok(None);
    };
    let Object::Array(array) = cx.doc.object(value) else {
        return Ok(None);
    };
    let Some(name) = array.get(0) else {
        return Ok(None);
    };
    let name = cx.doc.resolve(name, effort)?;
    Ok(match cx.doc.object(name) {
        Object::Name(b"Lab") => Some(Family::Lab),
        Object::Name(b"ICCBased") => Some(Family::IccBased),
        Object::Name(b"Indexed") => Some(Family::Indexed),
        Object::Name(b"Separation") => Some(Family::Separation),
        Object::Name(b"DeviceN") => Some(Family::DeviceN),
        _ => None,
    })
}

/// Whether a space is special: Indexed, Separation or DeviceN (a
/// pattern is told apart by its own variant).
fn special(cx: &mut Context<'_, '_>, space: Space, effort: &mut Effort) -> Result<bool, Error> {
    Ok(matches!(
        family(cx, space, effort)?,
        Some(Family::Indexed | Family::Separation | Family::DeviceN)
    ))
}

/// A space's `m` component ranges: Lab's L* 0..100 and its a* and b*
/// ranges, an ICCBased space's `/Range` (0..1 each where it has none
/// that holds together), and 0..1 for any other.
pub(crate) fn component_ranges(
    cx: &mut Context<'_, '_>,
    space: Space,
    m: usize,
    effort: &mut Effort,
) -> Result<Ranges, Error> {
    let mut ranges = [0.0; 2 * MAX_COMPONENTS];
    for [_, hi] in ranges.as_chunks_mut::<2>().0 {
        *hi = 1.0;
    }
    let Space::Array { value, .. } = space else {
        return Ok(ranges);
    };
    let Object::Array(array) = cx.doc.object(value) else {
        return Ok(ranges);
    };
    match family(cx, space, effort)? {
        Some(Family::Lab) => {
            let ab = lab_ranges(cx, array, effort)?;
            if let Some(first) = ranges.get_mut(..6) {
                first.copy_from_slice(&[0.0, 100.0, ab[0], ab[1], ab[2], ab[3]]);
            }
        }
        Some(Family::IccBased) => {
            if let Some(stream) = array.get(1) {
                if let Some(dict) = cx.doc.dict(stream, effort)? {
                    let mut read = [0.0; 2 * MAX_COMPONENTS];
                    let pairs = cx.numbers(dict, b"Range", &mut read, effort)?;
                    let ordered = read
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .take(m)
                        .all(|[lo, hi]| lo <= hi);
                    if pairs == Some(2 * m) && ordered {
                        ranges = read;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(ranges)
}

/// Whether a space paints: a Separation of the colorant `/None`, or a
/// DeviceN all of whose colorants are, leaves no mark (ISO 32000-2
/// §8.6.6.4, §8.6.6.5); so does an Indexed space over one, or an
/// ICCBased space whose alternate is one.
pub(crate) fn paints(
    cx: &mut Context<'_, '_>,
    space: Space,
    effort: &mut Effort,
) -> Result<bool, Error> {
    paints_at(cx, space, 0, effort)
}

pub(crate) fn paints_at(
    cx: &mut Context<'_, '_>,
    space: Space,
    depth: usize,
    effort: &mut Effort,
) -> Result<bool, Error> {
    if depth >= MAX_COLOR_DEPTH {
        return Ok(true);
    }
    let Space::Array { value, n } = space else {
        return Ok(true);
    };
    let Object::Array(array) = cx.doc.object(value) else {
        return Ok(true);
    };
    let Some(second) = array.get(1) else {
        return Ok(true);
    };
    match family(cx, space, effort)? {
        Some(Family::Separation) => {
            let name = cx.doc.resolve(second, effort)?;
            Ok(cx.doc.object(name) != Object::Name(b"None"))
        }
        Some(Family::DeviceN) => {
            let names = cx.doc.resolve(second, effort)?;
            let Object::Array(names) = cx.doc.object(names) else {
                return Ok(true);
            };
            effort.charge_len(names.len())?;
            for name in names.iter() {
                let name = cx.doc.resolve(name, effort)?;
                if cx.doc.object(name) != Object::Name(b"None") {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        // An Indexed base must itself not be Indexed, as `indexed` holds:
        // that space is no colour, painted black, not unpainted.
        Some(Family::Indexed) => match parse_space(cx, second, depth + 1, effort)? {
            Some((base, _)) if family(cx, base, effort)? == Some(Family::Indexed) => Ok(true),
            Some((base, _)) => paints_at(cx, base, depth + 1, effort),
            None => Ok(true),
        },
        Some(Family::IccBased) => {
            let Some(dict) = cx.doc.dict(second, effort)? else {
                return Ok(true);
            };
            let alternate = cx.doc.get(dict, b"Alternate", effort)?;
            if alternate == Value::NULL {
                return Ok(true);
            }
            match parse_space(cx, alternate, depth + 1, effort)? {
                Some((alt, _)) if alt.components() == Some(n) => {
                    paints_at(cx, alt, depth + 1, effort)
                }
                _ => Ok(true),
            }
        }
        _ => Ok(true),
    }
}

/// An ICCBased space's component count: its `/N`, 1, 3 or 4.
fn icc_components(
    cx: &mut Context<'_, '_>,
    array: Array,
    effort: &mut Effort,
) -> Result<Option<usize>, Error> {
    let Some(stream) = array.get(1) else {
        return Ok(None);
    };
    let Some(dict) = cx.doc.dict(stream, effort)? else {
        return Ok(None);
    };
    Ok(match cx.doc.get_int(dict, b"N", effort)? {
        Some(n @ (1 | 3 | 4)) => Some(n as usize),
        _ => None,
    })
}

/// A Lab space's a* and b* range, -100..100 each where it gives none.
fn lab_ranges(
    cx: &mut Context<'_, '_>,
    array: Array,
    effort: &mut Effort,
) -> Result<[f64; 4], Error> {
    let mut ranges = [-100.0, 100.0, -100.0, 100.0];
    if let Some(dict) = array.get(1) {
        if let Some(dict) = cx.doc.dict(dict, effort)? {
            let mut r = [0.0; 4];
            if cx.numbers(dict, b"Range", &mut r, effort)? == Some(4)
                && r[0] <= r[1]
                && r[2] <= r[3]
            {
                ranges = r;
            }
        }
    }
    Ok(ranges)
}

/// CIE L*a*b* to sRGB: to XYZ relative to the space's white point by
/// CIE's formula, onto D65's white by scaling, then the sRGB matrix and
/// transfer curve. The white point itself drops out.
fn lab_to_srgb(l: f64, a: f64, b: f64) -> Option<[f32; 3]> {
    let g = |t: f64| {
        if t > 6.0 / 29.0 {
            t * t * t
        } else {
            3.0 * (6.0 / 29.0) * (6.0 / 29.0) * (t - 4.0 / 29.0)
        }
    };
    let fy = (l + 16.0) / 116.0;
    let (fx, fz) = (fy + a / 500.0, fy - b / 200.0);
    // Relative to the white point, then onto D65's.
    let (x, y, z) = (g(fx) * 0.950_47, g(fy), g(fz) * 1.088_83);
    let linear = [
        3.240_6 * x - 1.537_2 * y - 0.498_6 * z,
        -0.968_9 * x + 1.875_8 * y + 0.041_5 * z,
        0.055_7 * x - 0.204_0 * y + 1.057_0 * z,
    ];
    // A range past what binary64 holds overflows here: no colour.
    if linear.iter().any(|v| !v.is_finite()) {
        return None;
    }
    Some(linear.map(|v| {
        let v = v.clamp(0.0, 1.0);
        let encoded = if v <= 0.003_130_8 {
            12.92 * v
        } else {
            1.055 * math::pow(v, 1.0 / 2.4) - 0.055
        };
        encoded.clamp(0.0, 1.0) as f32
    }))
}

/// Whether a space is Indexed, whose image samples decode to indices.
pub(crate) fn is_indexed(
    cx: &mut Context<'_, '_>,
    space: Space,
    effort: &mut Effort,
) -> Result<bool, Error> {
    Ok(family(cx, space, effort)? == Some(Family::Indexed))
}
