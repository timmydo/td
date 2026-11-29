//! The `transform` attribute's list (CSS Transforms 1 §6, SVG's
//! attribute syntax) and the viewBox mapping (SVG 2 §8.2).

use crate::model::{Align, AspectRatio, Rect, Transform};
use crate::number::Scanner;

/// A whole transform list, composed left to right; none if any of it is
/// malformed, which makes the attribute the identity.
pub(crate) fn list(text: &str) -> Option<Transform> {
    let mut scan = Scanner::new(text);
    let mut out = Transform::IDENTITY;
    scan.skip_wsp();
    while !scan.done() {
        let names: &[(&str, &[usize])] = &[
            ("matrix", &[6]),
            ("translate", &[1, 2]),
            ("scale", &[1, 2]),
            ("rotate", &[1, 3]),
            ("skewX", &[1]),
            ("skewY", &[1]),
        ];
        let (name, counts) = names.iter().find(|(name, _)| scan.word(name))?;
        scan.skip_wsp();
        if scan.peek() != Some(b'(') {
            return None;
        }
        scan.bump();
        scan.skip_wsp();
        let mut args = [0.0f64; 6];
        let mut count = 0;
        let mut comma = false;
        while scan.peek() != Some(b')') {
            let slot = args.get_mut(count)?;
            *slot = scan.number()?;
            count += 1;
            comma = scan.skip_comma_wsp();
        }
        // A comma separates arguments: none before the `)`.
        if comma {
            return None;
        }
        scan.bump();
        if !counts.contains(&count) {
            return None;
        }
        let [a, b, c, d, e, f] = args.map(|v| v as f32);
        let one = match *name {
            "matrix" => Transform { a, b, c, d, e, f },
            "translate" => Transform::translate(a, if count == 2 { b } else { 0.0 }),
            "scale" => Transform::scale(a, if count == 2 { b } else { a }),
            "rotate" if count == 3 => Transform::translate(b, c)
                .then_inner(Transform::rotate(a))
                .then_inner(Transform::translate(-b, -c)),
            "rotate" => Transform::rotate(a),
            "skewX" => Transform::skew_x(a),
            _ => Transform::skew_y(a),
        };
        out = out.then_inner(one);
        if scan.skip_comma_wsp() && scan.done() {
            return None;
        }
    }
    out.finite().then_some(out)
}

/// `preserveAspectRatio`, none if malformed (the default then holds).
pub(crate) fn aspect(text: &str) -> Option<AspectRatio> {
    let mut words = text.split_ascii_whitespace();
    let mut word = words.next()?;
    if word == "defer" {
        word = words.next()?;
    }
    let align = match word {
        "none" => None,
        _ => {
            let axis = |name: &str| match name {
                "Min" => Some(Align::Min),
                "Mid" => Some(Align::Mid),
                "Max" => Some(Align::Max),
                _ => None,
            };
            let x = word.strip_prefix('x')?;
            let x_part = x.get(..3)?;
            let y = x.get(3..)?.strip_prefix('Y')?;
            Some((axis(x_part)?, axis(y)?))
        }
    };
    let slice = match words.next() {
        None | Some("meet") => false,
        Some("slice") => true,
        Some(_) => return None,
    };
    words
        .next()
        .is_none()
        .then_some(AspectRatio { align, slice })
}

/// What a `viewBox` attribute says (SVG 2 §8.6).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ViewBox {
    /// None, or one in error (a negative size among them): ignored.
    Absent,
    /// A zero width or height: the element is not rendered.
    Disabled,
    Rect(Rect),
}

/// `viewBox`: four numbers.
pub(crate) fn view_box(text: Option<&str>) -> ViewBox {
    let mut values = [0.0; 4];
    let count = text.and_then(|text| crate::number::numbers(text, &mut values));
    let [x, y, width, height] = values.map(|v| v as f32);
    match count {
        Some(4) if width > 0.0 && height > 0.0 => ViewBox::Rect(Rect {
            x,
            y,
            width,
            height,
        }),
        Some(4) if width == 0.0 && height >= 0.0 || height == 0.0 && width >= 0.0 => {
            ViewBox::Disabled
        }
        _ => ViewBox::Absent,
    }
}

/// The map from `view_box` to a viewport `width` by `height` at its
/// origin under `aspect` (SVG 2 §8.2's algorithm).
pub(crate) fn fit(view_box: Rect, aspect: AspectRatio, width: f32, height: f32) -> Transform {
    let mut sx = width / view_box.width;
    let mut sy = height / view_box.height;
    let Some((ax, ay)) = aspect.align else {
        return Transform::scale(sx, sy).then_inner(Transform::translate(-view_box.x, -view_box.y));
    };
    let s = if aspect.slice { sx.max(sy) } else { sx.min(sy) };
    (sx, sy) = (s, s);
    let mut tx = -view_box.x * sx;
    let mut ty = -view_box.y * sy;
    let offset = |align: Align, room: f32| match align {
        Align::Min => 0.0,
        Align::Mid => room / 2.0,
        Align::Max => room,
    };
    tx += offset(ax, width - view_box.width * sx);
    ty += offset(ay, height - view_box.height * sy);
    Transform {
        a: sx,
        b: 0.0,
        c: 0.0,
        d: sy,
        e: tx,
        f: ty,
    }
}
