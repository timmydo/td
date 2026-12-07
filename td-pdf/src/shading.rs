//! Axial and radial shadings (DESIGN.md §6.6): a shading dictionary's
//! geometry, its extends and its colour along it, sampled at `STOPS`
//! even steps of its domain through its function and colour space.

use crate::colour::{self, Space};
use crate::device::{Rgba, ShadingKind};
use crate::function::{interpolate, Context};
use crate::store::{Object, Value};
use crate::{Effort, Error};
use td_alloc::BudgetVec;

/// Colours a shading is sampled at.
pub(crate) const STOPS: usize = 256;

/// A shading read: its geometry, extends and colours, alpha 1.
pub(crate) struct Read {
    pub(crate) kind: ShadingKind,
    pub(crate) extend: [bool; 2],
    pub(crate) stops: BudgetVec<Rgba>,
    /// False for a space of `/None` colorants, which marks nothing: no
    /// stops, and no gap.
    pub(crate) visible: bool,
}

/// Reads a shading; none for a type this reader does not paint (1, 4 to
/// 7), or one whose dictionary, space, coordinates or function does not
/// read, which the caller reports.
pub(crate) fn read(
    cx: &mut Context<'_, '_>,
    shading: Value,
    effort: &mut Effort,
) -> Result<Option<Read>, Error> {
    let shading = cx.doc.resolve(shading, effort)?;
    // Types 4 to 7 are streams, whose meshes are not read.
    let Object::Dict(dict) = cx.doc.object(shading) else {
        return Ok(None);
    };
    let kind = cx.doc.get_int(dict, b"ShadingType", effort)?;
    let coords = match kind {
        Some(2) => 4,
        Some(3) => 6,
        _ => return Ok(None),
    };
    let space = cx.doc.get(dict, b"ColorSpace", effort)?;
    let Some((space, _)) = colour::parse_space(cx, space, 0, effort)? else {
        return Ok(None);
    };
    let count = match space {
        Space::Gray => 1,
        Space::Rgb => 3,
        Space::Cmyk => 4,
        Space::Array { n, .. } => n,
        Space::Pattern | Space::Other => return Ok(None),
    };
    let mut c = [0.0f64; 6];
    let given = cx.doc.get(dict, b"Coords", effort)?;
    if !numbers(cx, given, c.get_mut(..coords).unwrap_or(&mut []), effort)? {
        return Ok(None);
    }
    let kind = match coords {
        4 => {
            let [x0, y0, x1, y1, _, _] = c;
            ShadingKind::Axial { x0, y0, x1, y1 }
        }
        _ => {
            let [x0, y0, r0, x1, y1, r1] = c;
            if r0 < 0.0 || r1 < 0.0 {
                return Ok(None);
            }
            ShadingKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            }
        }
    };
    let mut domain = [0.0, 1.0];
    let given = cx.doc.get(dict, b"Domain", effort)?;
    if given != Value::NULL && !numbers(cx, given, &mut domain, effort)? {
        return Ok(None);
    }
    let mut extend = [false; 2];
    let given = cx.doc.get(dict, b"Extend", effort)?;
    if let Object::Array(pair) = cx.doc.object(given) {
        for (i, slot) in extend.iter_mut().enumerate() {
            if let Some(v) = pair.get(i) {
                let v = cx.doc.resolve(v, effort)?;
                *slot = cx.doc.object(v) == Object::Bool(true);
            }
        }
    }
    let function = cx.doc.get(dict, b"Function", effort)?;
    let mut stops = BudgetVec::new(cx.budget)?;
    // A space whose colorants are all `/None` marks nothing.
    if !colour::paints(cx, space, effort)? {
        return Ok(Some(Read {
            kind,
            extend,
            stops,
            visible: false,
        }));
    }
    let [t0, t1] = domain;
    let last = (STOPS - 1) as f64;
    for i in 0..STOPS {
        // Even steps of the domain, its ends exactly its ends, the steps
        // between as §6.2 interpolates, a span past binary64 included.
        let t = match i {
            0 => t0,
            i if i == STOPS - 1 => t1,
            i => interpolate(i as f64, 0.0, last, t0, t1),
        };
        let Some(outputs) = cx.evaluate(function, &[t], 0, effort)? else {
            return Ok(None);
        };
        // The function gives one output a component of the space.
        let components = outputs.as_slice();
        if components.len() != count {
            return Ok(None);
        }
        let Some([r, g, b]) = colour::convert(cx, space, components, 0, effort)? else {
            return Ok(None);
        };
        stops.try_push(Rgba { r, g, b, a: 1.0 })?;
    }
    Ok(Some(Read {
        kind,
        extend,
        stops,
        visible: true,
    }))
}

/// Exactly `out.len()` finite numbers in the array `array`.
fn numbers(
    cx: &mut Context<'_, '_>,
    array: Value,
    out: &mut [f64],
    effort: &mut Effort,
) -> Result<bool, Error> {
    let array = cx.doc.resolve(array, effort)?;
    let Object::Array(array) = cx.doc.object(array) else {
        return Ok(false);
    };
    if array.len() != out.len() {
        return Ok(false);
    }
    for (i, slot) in out.iter_mut().enumerate() {
        let v = match array.get(i) {
            Some(v) => cx.doc.resolve(v, effort)?,
            None => return Ok(false),
        };
        match cx.doc.number(v).filter(|v| v.is_finite()) {
            Some(v) => *slot = v,
            None => return Ok(false),
        }
    }
    Ok(true)
}
