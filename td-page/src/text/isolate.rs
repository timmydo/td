//! Position one HTML bdi source fragment. Visits stay in DOM order so
//! copy, hit highlights and the semantic reading stream keep their order.
use super::*;

pub(super) fn base(laid: &Laid, f: &TextFragment) -> Option<bool> {
    if f.generated || f.display != DisplayText::Source {
        return None;
    }
    let doc = laid.tree().document();
    let parent = doc.node(doc.node(f.node)?.parent()?)?.element()?;
    if parent.namespace != td_html::document::Namespace::Html || parent.name.as_str() != "bdi" {
        return None;
    }
    let text = fragment_text(laid, f);
    if !text.chars().any(right) {
        return None;
    }
    match parent.attribute("dir") {
        Some(s) if s.eq_ignore_ascii_case("rtl") => Some(true),
        Some(s) if s.eq_ignore_ascii_case("ltr") => Some(false),
        _ => Some(text.chars().find(|c| c.is_alphabetic()).is_some_and(right)),
    }
}

// The initial subset covers the Hebrew and Arabic scripts used in names.
// Formatting controls never introduce an embedding outside this fragment.
fn right(c: char) -> bool {
    matches!(c, '\u{0590}'..='\u{08ff}'|'\u{fb1d}'..='\u{fdff}'|'\u{fe70}'..='\u{fefc}')
        && c.is_alphabetic()
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Left,
    Right,
    Number,
    Neutral,
}

impl Kind {
    fn of(c: char) -> Self {
        if right(c) {
            Self::Right
        } else if c.is_numeric() {
            Self::Number
        } else if c.is_alphabetic() {
            Self::Left
        } else {
            Self::Neutral
        }
    }
    fn strong(self) -> Self {
        if self == Self::Number {
            Self::Right
        } else {
            self
        }
    }
}

// Neutrals between like directions join them. Digits in right-to-left
// text and embedded left-to-right words keep their internal order.
fn levels(kinds: &mut [Kind], rtl: bool) {
    use Kind::*;
    let base = if rtl { Right } else { Left };
    // Digits after a left-to-right word join it before resolving
    // separators, including within a right-to-left paragraph.
    let mut context = base;
    for k in kinds.iter_mut() {
        match *k {
            Left | Right => context = *k,
            Number if context == Left => *k = Left,
            _ => {}
        }
    }
    let mut before = base;
    let mut rest = &mut *kinds;
    while let Some((first, tail)) = rest.split_first_mut() {
        rest = tail;
        if *first == Neutral {
            let n = rest.iter().take_while(|k| **k == Neutral).count();
            let after = rest.get(n).copied().unwrap_or(base).strong();
            *first = if before == after { before } else { base };
            let Some((span, tail)) = rest.split_at_mut_checked(n) else {
                return;
            };
            span.fill(*first);
            rest = tail;
        }
        before = first.strong();
    }
    if rtl {
        for k in kinds {
            if *k == Left {
                *k = Number;
            }
        }
    }
}

// Do not put the fixed replay buffers on ordinary text paths.
#[inline(never)]
pub(super) fn replay(
    laid: &Laid,
    measure: &mut (impl FontMetrics + ?Sized),
    line: &Line,
    f: &TextFragment,
    rtl: bool,
    mut each: impl FnMut(Extent, bool) -> ControlFlow<()>,
) -> bool {
    use td_layout::MAX_FRAGMENT_SCALARS as MAX;
    const _: () = assert!(MAX <= u16::MAX as usize);
    let mut widths = [0.; MAX];
    let mut kinds = [Kind::Neutral; MAX];
    let mut order = [0u16; MAX];
    let mut count = 0;
    let mut last = Kind::Neutral;
    let mut overflow = false;
    if !plain(laid, measure, line, f, |e| {
        let (Some(width), Some(kind), Some(index)) = (
            widths.get_mut(count),
            kinds.get_mut(count),
            order.get_mut(count),
        ) else {
            overflow = true;
            return ControlFlow::Break(());
        };
        *width = e.width;
        *kind = if e.width == 0. {
            last
        } else {
            Kind::of(e.shown)
        };
        last = *kind;
        *index = count as u16;
        count += 1;
        ControlFlow::Continue(())
    }) || overflow
    {
        return false;
    }
    let (Some(kinds), Some(order)) = (kinds.get_mut(..count), order.get_mut(..count)) else {
        return false;
    };
    levels(kinds, rtl);
    // Reverse embedded left-to-right runs before their enclosing RTL span.
    for inner in [true, false] {
        let mut rest = &mut *order;
        let mut begin = 0;
        for (at, k) in kinds.iter().enumerate() {
            if *k == Kind::Left || (inner && *k != Kind::Number) {
                let Some((run, tail)) = rest.split_at_mut_checked(at - begin) else {
                    return false;
                };
                run.reverse();
                let Some((_, tail)) = tail.split_first_mut() else {
                    return false;
                };
                rest = tail;
                begin = at + 1;
            }
        }
        rest.reverse();
    }
    let mut x = f.x;
    for index in order {
        let Some(width) = widths.get_mut(usize::from(*index)) else {
            return false;
        };
        let advance = *width;
        *width = x;
        x += advance;
    }
    let mut pen = None;
    let mut positions = widths.iter().zip(kinds.iter());
    plain(laid, measure, line, f, |mut e| {
        let Some((&x, &kind)) = positions.next() else {
            return ControlFlow::Break(());
        };
        // A mark shares the post-advance pen of its base in either
        // direction. Leading marks keep their own visual edge.
        if e.width == 0. {
            e.x = pen.unwrap_or(x);
        } else {
            e.x = x;
            pen = Some(x + e.width);
        }
        each(e, kind == Kind::Right)
    })
}
