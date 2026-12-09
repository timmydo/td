//! The decoration longhands td-page paints: a corner's radii (Backgrounds
//! 3 §5.1), and the `border-radius` shorthand.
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
}
