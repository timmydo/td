//! The decoration longhands td-page paints: a corner's radii (Backgrounds
//! 3 §5.1) and the `border-radius` shorthand, and `box-shadow` (§7.1).
use super::*;
use Property::*;

/// The corners in `border-radius`' order: top left, top right, bottom
/// right, bottom left.
pub(super) const CORNERS: &[Property] = &[
    BorderTopLeftRadius,
    BorderTopRightRadius,
    BorderBottomRightRadius,
    BorderBottomLeftRadius,
];

/// A `border-*-radius` longhand: a horizontal radius and an optional
/// vertical one, each a nonnegative length, percentage or calc(); the
/// vertical is the horizontal when omitted.
pub(super) fn corner(
    p: Property,
    v: &[Component],
    memory: &Budget,
) -> Result<Option<Specified>, Error> {
    let mut axes = v.iter().filter(|c| !c.whitespace());
    let Some(horizontal) = axes.next() else {
        return Ok(None);
    };
    let Some(horizontal) = parse_axis(p, horizontal)? else {
        return Ok(None);
    };
    let vertical = match axes.next() {
        Some(c) => match parse_axis(p, c)? {
            Some(axis) => axis,
            None => return Ok(None),
        },
        None => horizontal,
    };
    if axes.next().is_some() {
        return Ok(None);
    }
    Ok(Some(Specified::Spacing(BudgetShared::new(
        memory,
        (horizontal, vertical),
    )?)))
}

/// `border-radius`: one to four horizontal radii, then optionally `/`
/// and one to four vertical ones, each list filling the corners as
/// `margin`'s sides are filled (top left, top right, bottom right,
/// bottom left); the vertical radii are the horizontal when omitted.
pub(super) fn radius(
    v: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(Property, Specified)>>, Error> {
    let mut lists: [[Option<Axis>; 4]; 2] = [[None; 4]; 2];
    let mut counts = [0usize; 2];
    let mut list = 0usize;
    for c in v.iter().filter(|c| !c.whitespace()) {
        if c.delim('/') {
            if list == 1 || counts == [0, 0] {
                return Ok(None);
            }
            list = 1;
            continue;
        }
        let (Some(slots), Some(count)) = (lists.get_mut(list), counts.get_mut(list)) else {
            return Ok(None);
        };
        let Some(slot) = slots.get_mut(*count) else {
            return Ok(None);
        };
        let Some(axis) = parse_axis(BorderTopLeftRadius, c)? else {
            return Ok(None);
        };
        *slot = Some(axis);
        *count += 1;
    }
    let ([first, second], [given, given_after]) = (lists, counts);
    if given == 0 || (list == 1 && given_after == 0) {
        return Ok(None);
    }
    let horizontal = fill(first, given);
    let vertical = if list == 1 {
        fill(second, given_after)
    } else {
        horizontal
    };
    let mut out = td_alloc::BudgetVec::with_capacity(memory, CORNERS.len())?;
    for ((property, h), v) in CORNERS.iter().zip(horizontal).zip(vertical) {
        let (Some(h), Some(v)) = (h, v) else {
            return Ok(None);
        };
        out.try_push((
            *property,
            Specified::Spacing(BudgetShared::new(memory, (h, v))?),
        ))?;
    }
    Ok(Some(out))
}

/// The most shadows one `box-shadow` lists; a longer list is invalid.
pub const MAX_SHADOWS: usize = 32;

/// One shadow as written: its offsets, blur and spread, its colour if
/// given (`currentcolor` otherwise), and whether it is inset.
#[derive(Debug)]
pub(crate) struct WrittenShadow {
    lengths: [Axis; 4],
    color: Option<ShadowColor>,
    inset: bool,
}

#[derive(Debug)]
enum ShadowColor {
    Color(super::Color),
    Current,
    Mix(BudgetShared<color::Mix>),
}

impl WrittenShadow {
    pub(super) fn color_work(&self) -> usize {
        match &self.color {
            Some(ShadowColor::Mix(m)) => m.weight(),
            _ => 0,
        }
    }
}

/// `box-shadow` (Backgrounds 3 §7.1): `none`, or one to `MAX_SHADOWS`
/// shadows apart by commas, each two offsets, an optional nonnegative
/// blur and an optional spread, all lengths, with a colour and `inset`
/// each at most once before or after them.
pub(super) fn shadows(v: &[Component], memory: &Budget) -> Result<Option<Specified>, Error> {
    if let Some(none) = keyword(v, &["none"]) {
        return Ok(Some(none));
    }
    let mut list = td_alloc::BudgetVec::new(memory)?;
    for one in v.split(|c| c.delim(',')) {
        if list.len() == MAX_SHADOWS {
            return Ok(None);
        }
        let Some(shadow) = shadow(one)? else {
            return Ok(None);
        };
        list.try_push(shadow)?;
    }
    // One that needs no element computes once, as parsed.
    let fixed = |axis: &Axis| match axis {
        Axis::Length(_, unit) => !matches!(
            unit,
            Unit::Em | Unit::Rem | Unit::Vw | Unit::Vh | Unit::Vmin | Unit::Vmax
        ),
        Axis::Calculated(value) => !value.relative(),
    };
    let absolute = list.iter().all(|shadow| {
        matches!(shadow.color, Some(ShadowColor::Color(_))) && shadow.lengths.iter().all(fixed)
    });
    if absolute {
        let root = Root {
            font_size: 0.0,
            viewport: Viewport::NONE,
        };
        let computed = compute_shadows(&list, 0.0, root, super::Color::BLACK, memory)?;
        return Ok(Some(Specified::Ready(computed)));
    }
    Ok(Some(Specified::Shadows(BudgetShared::new(memory, list)?)))
}

fn shadow(v: &[Component]) -> Result<Option<WrittenShadow>, Error> {
    let mut lengths = [None; 4];
    let mut count = 0usize;
    // The lengths are one run: none may follow the colour or `inset`
    // once a length has been followed by either.
    let mut closed = false;
    let mut color = None;
    let mut inset = false;
    for c in v.iter().filter(|c| !c.whitespace()) {
        if c.ident()
            .is_some_and(|name| name.eq_ignore_ascii_case("inset"))
        {
            if inset {
                return Ok(None);
            }
            inset = true;
            closed |= count > 0;
            continue;
        }
        if let Some(axis) = parse_axis(BoxShadow, c)? {
            let Some(slot) = lengths.get_mut(count).filter(|_| !closed) else {
                return Ok(None);
            };
            *slot = Some(axis);
            count += 1;
            continue;
        }
        let written = match parse_color(core::slice::from_ref(c))? {
            Some(Specified::Ready(ComputedValue::Color(c))) => ShadowColor::Color(c),
            Some(Specified::CurrentColor) => ShadowColor::Current,
            Some(Specified::Mix(m)) => ShadowColor::Mix(m),
            _ => return Ok(None),
        };
        if Option::replace(&mut color, written).is_some() {
            return Ok(None);
        }
        closed |= count > 0;
    }
    if count < 2 {
        return Ok(None);
    }
    let zero = Axis::Length(0.0, Unit::Px);
    let [x, y, blur, spread] = lengths;
    let (Some(x), Some(y)) = (x, y) else {
        return Ok(None);
    };
    let blur = blur.unwrap_or(zero);
    if negative(blur) {
        return Ok(None);
    }
    Ok(Some(WrittenShadow {
        lengths: [x, y, blur, spread.unwrap_or(zero)],
        color,
        inset,
    }))
}

/// Whether a written length is below zero as written; a calc() is
/// clamped when it is computed.
fn negative(axis: Axis) -> bool {
    matches!(axis, Axis::Length(n, _) if n < 0.0)
}

/// A shadow list computed: lengths in px at the element's font sizes and
/// the viewport, a blur never negative, `currentcolor` the element's
/// colour.
pub(super) fn compute_shadows(
    list: &[WrittenShadow],
    em: f64,
    root: Root,
    color: super::Color,
    memory: &Budget,
) -> Result<ComputedValue, Error> {
    let mut out = td_alloc::BudgetVec::with_capacity(memory, list.len())?;
    for written in list {
        let [x, y, blur, spread] = written.lengths.map(|axis| match axis {
            Axis::Length(n, unit) => (n * unit_px(unit, em, root.font_size, root.viewport))
                .clamp(-MAX_ABSOLUTE_VALUE, MAX_ABSOLUTE_VALUE),
            Axis::Calculated(value) => {
                match value.compute(em, root.font_size, root.viewport, Some(0.0), false) {
                    Length::Px(px) => px,
                    _ => 0.0,
                }
            }
        });
        let shadow = Shadow {
            x,
            y,
            blur: blur.max(0.0),
            spread,
            color: match &written.color {
                Some(ShadowColor::Color(c)) => *c,
                Some(ShadowColor::Mix(m)) => m.compute(color)?,
                Some(ShadowColor::Current) | None => color,
            },
            inset: written.inset,
        };
        out.push_within_capacity(shadow)
            .map_err(|_| Error::InvalidContext)?;
    }
    Ok(ComputedValue::Shadows(BudgetShared::new(memory, out)?))
}

/// One to four radii given, the four corners filled: a missing top right
/// takes the top left, a missing bottom right the top left, and a
/// missing bottom left the top right.
fn fill(given: [Option<Axis>; 4], count: usize) -> [Option<Axis>; 4] {
    let [a, b, c, d] = given;
    match count {
        1 => [a, a, a, a],
        2 => [a, b, a, b],
        3 => [a, b, c, b],
        _ => [a, b, c, d],
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::test_tree::{tree, Handle};
    use crate::{Origin, StyleSet};

    fn style(css: &str, inline: &str) -> ComputedStyle {
        let nodes = tree();
        let parent = ComputedStyle::new(&crate::memory().unwrap()).unwrap();
        StyleSet::new(&[(Origin::Author, css)])
            .unwrap()
            .compute(
                &Handle {
                    nodes: &nodes,
                    index: 3,
                },
                Some(&parent),
                16.0,
                inline,
            )
            .unwrap()
    }

    fn px(px: f32) -> Radius {
        Radius { px, percent: 0.0 }
    }

    fn corners(style: &ComputedStyle) -> [(Radius, Radius); 4] {
        [
            BorderTopLeftRadius,
            BorderTopRightRadius,
            BorderBottomRightRadius,
            BorderBottomLeftRadius,
        ]
        .map(|p| match style.get(p) {
            Some(ComputedValue::Corner(c)) => (c.horizontal, c.vertical),
            other => panic!("{p:?} {other:?}"),
        })
    }

    /// `border-radius` fills the corners as Backgrounds 3 §5.1 says,
    /// the vertical radii after a `/`, and a longhand after it wins.
    #[test]
    fn border_radius_fills_the_corners_in_order() {
        let at = |inline: &str| corners(&style("", inline));
        let one = |n| (px(n), px(n));
        assert_eq!(at("border-radius: 1px"), [one(1.0); 4]);
        assert_eq!(
            at("border-radius: 1px 2px"),
            [one(1.0), one(2.0), one(1.0), one(2.0)]
        );
        assert_eq!(
            at("border-radius: 1px 2px 3px"),
            [one(1.0), one(2.0), one(3.0), one(2.0)]
        );
        assert_eq!(
            at("border-radius: 1px 2px 3px 4px"),
            [one(1.0), one(2.0), one(3.0), one(4.0)]
        );
        assert_eq!(
            at("border-radius: 1px 2px / 5px"),
            [
                (px(1.0), px(5.0)),
                (px(2.0), px(5.0)),
                (px(1.0), px(5.0)),
                (px(2.0), px(5.0))
            ]
        );
        let half = Radius {
            px: 0.0,
            percent: 50.0,
        };
        assert_eq!(at("border-radius: 50%"), [(half, half); 4]);
        assert_eq!(
            at("border-radius: 8px; border-top-left-radius: 0"),
            [one(0.0), one(8.0), one(8.0), one(8.0)]
        );
        assert_eq!(at("border-radius: 1em / 2vw"), [(px(16.0), px(25.6)); 4]);
        // Through var().
        assert_eq!(
            corners(&style("* { --r: 3px 4px }", "border-radius: var(--r)")),
            [one(3.0), one(4.0), one(3.0), one(4.0)]
        );
    }

    /// An invalid radius drops its declaration, leaving the corners as
    /// they were.
    #[test]
    fn an_invalid_radius_is_dropped() {
        for invalid in [
            "border-radius: -1px",
            "border-radius: 1px 2px 3px 4px 5px",
            "border-radius: / 1px",
            "border-radius: 1px /",
            "border-radius: 1px / 2px / 3px",
            "border-radius: 1px / 1px 2px 3px 4px 5px",
            "border-radius: red",
            "border-radius: auto",
            "border-radius: 1px, 2px",
        ] {
            let style = style("* { border-radius: 7px }", invalid);
            assert_eq!(corners(&style), [(px(7.0), px(7.0)); 4], "{invalid}");
        }
        for invalid in [
            "border-top-left-radius: 1px 2px 3px",
            "border-top-left-radius: -1px",
            "border-top-left-radius: 1px / 2px",
        ] {
            let style = style("* { border-top-left-radius: 7px }", invalid);
            assert_eq!(corners(&style)[0], (px(7.0), px(7.0)), "{invalid}");
        }
        assert_eq!(corners(&style("", "")), [(px(0.0), px(0.0)); 4]);
        assert!(crate::conditions::supports_matches("(border-radius: 1px / 50%)").unwrap());
        assert!(!crate::conditions::supports_matches("(border-radius: -1px)").unwrap());
    }

    fn shadows(style: &ComputedStyle) -> Vec<Shadow> {
        match style.get(BoxShadow) {
            Some(ComputedValue::Shadows(list)) => list.iter().copied().collect(),
            Some(ComputedValue::Keyword("none")) => Vec::new(),
            other => panic!("{other:?}"),
        }
    }

    fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> crate::values::Color {
        crate::values::Color {
            red,
            green,
            blue,
            alpha,
        }
    }

    /// `box-shadow` computes each shadow's lengths to px, its blur and
    /// spread defaulting to 0, its colour to `currentcolor` when none is
    /// given, in either place, and `inset` before or after.
    #[test]
    fn box_shadows_compute_in_order() {
        let at = |inline: &str| shadows(&style("", inline));
        let shadow = |x, y, blur, spread, color, inset| Shadow {
            x,
            y,
            blur,
            spread,
            color,
            inset,
        };
        let red = rgba(255, 0, 0, 255);
        assert_eq!(
            at("box-shadow: 1px 2px 3px 4px red"),
            [shadow(1.0, 2.0, 3.0, 4.0, red, false)]
        );
        assert_eq!(
            at("box-shadow: red -1px -2px"),
            [shadow(-1.0, -2.0, 0.0, 0.0, red, false)]
        );
        assert_eq!(
            at("color: #00f; box-shadow: inset 0 0 1em rgba(0,0,0,.5), 2px 2px 0 -1px inset"),
            [
                shadow(0.0, 0.0, 16.0, 0.0, rgba(0, 0, 0, 128), true),
                shadow(2.0, 2.0, 0.0, -1.0, rgba(0, 0, 255, 255), true)
            ]
        );
        assert_eq!(
            at("box-shadow: 1vw calc(1em + 2px) 0 0 currentcolor"),
            [shadow(12.8, 18.0, 0.0, 0.0, rgba(0, 0, 0, 255), false)]
        );
        assert_eq!(at("box-shadow: 1px 1px; box-shadow: none"), []);
        assert_eq!(at(""), []);
        let mut many = String::from("box-shadow: 0 0");
        for _ in 1..MAX_SHADOWS {
            many.push_str(", 0 0");
        }
        assert_eq!(at(&many).len(), MAX_SHADOWS);
        many.push_str(", 0 0");
        assert_eq!(at(&many), []);
    }

    /// A list of absolute lengths and colours computes once, as parsed;
    /// one with a relative length or `currentcolor` per element.
    #[test]
    fn fixed_shadows_compute_as_parsed() {
        let memory = crate::memory().unwrap();
        let parsed = |text: &str| {
            let v = syntax::parse_components(text).unwrap();
            super::shadows(v.value(), &memory).unwrap().unwrap()
        };
        for fixed in ["1px 2px red", "inset 0 0 calc(2px + 1pt) #000, 1in 0 blue"] {
            assert!(
                matches!(parsed(fixed), Specified::Ready(ComputedValue::Shadows(_))),
                "{fixed}"
            );
        }
        for relative in [
            "1em 0 red",
            "0 0 1vw red",
            "1px 1px",
            "1px 1px currentcolor",
        ] {
            assert!(
                matches!(parsed(relative), Specified::Shadows(_)),
                "{relative}"
            );
        }
    }

    /// An invalid shadow drops the whole declaration.
    #[test]
    fn an_invalid_box_shadow_is_dropped() {
        for invalid in [
            "box-shadow: 1px",
            "box-shadow: 1px 2px -3px",
            "box-shadow: 1px red 2px",
            "box-shadow: 1px inset 2px",
            "box-shadow: inset inset 1px 1px",
            "box-shadow: 1px 2px 3px 4px 5px",
            "box-shadow: 10% 1px",
            "box-shadow: 1px 2px red blue",
            "box-shadow: 1px 2px,",
            "box-shadow: none, 1px 1px",
            "box-shadow: 1px 1px auto",
        ] {
            let style = style("* { box-shadow: 9px 9px }", invalid);
            assert_eq!(shadows(&style).len(), 1, "{invalid}");
            assert_eq!(shadows(&style).first().map(|s| s.x), Some(9.0), "{invalid}");
        }
        assert!(crate::conditions::supports_matches("(box-shadow: 0 0 1px red)").unwrap());
        assert!(!crate::conditions::supports_matches("(box-shadow: 1px)").unwrap());
    }
}
