//! Position a bounded source fragment. Visits stay in DOM order so
//! copy, hit highlights and the semantic reading stream keep their order.
use super::*;
use td_layout::MAX_FRAGMENT_SCALARS as MAX;
use td_unicode::{arabic_forms, bidi_class, Bidi, Bidi::*};

pub(super) fn base(laid: &Laid, f: &TextFragment) -> Option<bool> {
    if f.generated || f.display != DisplayText::Source {
        return None;
    }
    let text = fragment_text(laid, f);
    let declared = laid.tree().rtl(f.node);
    if declared == Some(true) {
        return Some(true);
    }
    if text.is_ascii()
        || !text.chars().any(|c| {
            c >= '\u{590}'
                && matches!(
                    bidi_class(c),
                    R | Al | An | Rlo | Rle | Lre | Lro | Lri | Rli | Fsi
                )
        })
    {
        return None;
    }
    Some(declared.unwrap_or_else(|| first_strong(text)))
}

fn first_strong(text: &str) -> bool {
    let mut depth = 0usize;
    for c in text.chars() {
        match bidi_class(c) {
            Lri | Rli | Fsi => depth += 1,
            Pdi => depth = depth.saturating_sub(1),
            R | Al if depth == 0 => return true,
            L if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

#[derive(Clone, Copy)]
struct Unit {
    glyph: char,
    kind: Bidi,
    at: u16,
    run: u16,
    level: u8,
}

const EMPTY: Unit = Unit {
    glyph: '\0',
    kind: On,
    at: 0,
    run: 0,
    level: 0,
};
const _: () = assert!(MAX < u16::MAX as usize);
const OMIT: u16 = u16::MAX;

fn direction(level: u8) -> Bidi {
    if level.is_multiple_of(2) {
        L
    } else {
        R
    }
}

fn strong(kind: Bidi) -> Bidi {
    match kind {
        En | An => R,
        _ => kind,
    }
}

// Choose only one-to-one presentation characters. Nonspacing marks are
// transparent. Tatweel and ZWJ connect either way, ZWNJ breaks the pair.
fn shape(items: &mut [Unit]) {
    let mut previous: Option<(&mut Unit, [Option<char>; 4], bool)> = None;
    for item in items {
        if item.kind == Nsm {
            continue;
        }
        let forms = match item.glyph {
            '\u{640}' | '\u{200d}' => [Some(item.glyph); 4],
            c if item.kind == Al => arabic_forms(c).unwrap_or_default(),
            _ => [None; 4],
        };
        let mut joined = false;
        if let Some((before, [_, _, initial, medial], from_right)) = previous.take() {
            if let (Some(left), [_, Some(right), _, _]) =
                (if from_right { medial } else { initial }, forms)
            {
                before.glyph = left;
                item.glyph = right;
                joined = true;
            }
        }
        previous = Some((item, forms, joined));
    }
}

// Resolve first-strong isolates in one backwards pass. A closed nested
// isolate contributes no strong character to its surroundings.
fn first_isolates(items: &mut [Unit]) {
    let mut saved = [L; MAX];
    let mut depth = 0usize;
    let mut first = L;
    for item in items.iter_mut().rev() {
        match item.kind {
            Pdi => {
                if let Some(slot) = saved.get_mut(depth) {
                    *slot = first;
                }
                first = L;
                depth += 1;
            }
            Lri | Rli | Fsi => {
                if item.kind == Fsi {
                    item.kind = if first == L { Lri } else { Rli };
                }
                first = depth
                    .checked_sub(1)
                    .and_then(|n| saved.get(n))
                    .copied()
                    .unwrap_or(L);
                depth = depth.saturating_sub(1);
            }
            R | Al | L => first = item.kind,
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct Status {
    level: u8,
    run: u16,
    override_kind: Option<Bidi>,
    isolate: bool,
}

// X1-X9. A matching PDI rejoins the outer isolating run sequence.
// Overflow counters keep closing controls from prematurely popping it.
fn explicit(items: &mut [Unit], base: u8) {
    first_isolates(items);
    let mut state = Status {
        level: base,
        run: 0,
        override_kind: None,
        isolate: false,
    };
    let mut stack = [state; 125];
    let mut depth = 0usize;
    let mut skipped = 0;
    let mut skipped_isolates = 0;
    let mut isolates = 0;
    let mut last_run = None;
    for unit in items.iter_mut() {
        unit.level = state.level;
        unit.run = state.run;
        let next_run = unit.at + 1;
        match unit.kind {
            Lre | Lro | Rle | Rlo | Lri | Rli => {
                let kind = unit.kind;
                let isolate = matches!(kind, Lri | Rli);
                if isolate {
                    unit.kind = state.override_kind.unwrap_or(On);
                } else {
                    unit.run = OMIT;
                }
                let rtl = matches!(kind, Rle | Rlo | Rli);
                let level = state.level + 1 + u8::from((state.level % 2 == 1) == rtl);
                if level <= 125 && skipped == 0 && skipped_isolates == 0 {
                    if let Some(slot) = stack.get_mut(depth) {
                        *slot = state;
                        depth += 1;
                        isolates += usize::from(isolate);
                        state = Status {
                            level,
                            run: next_run,
                            isolate,
                            override_kind: match kind {
                                Rlo => Some(R),
                                Lro => Some(L),
                                _ => None,
                            },
                        };
                    }
                } else if isolate {
                    skipped_isolates += 1;
                } else if skipped_isolates == 0 {
                    skipped += 1;
                }
            }
            Pdf => {
                unit.run = OMIT;
                if skipped_isolates != 0 {
                    continue;
                }
                if skipped != 0 {
                    skipped -= 1;
                } else if depth > 0 && !state.isolate {
                    depth -= 1;
                    if let Some(&outer) = stack.get(depth) {
                        state = outer;
                        // X9 removes formatting controls. An empty embedding
                        // cannot split its parent's retained level run.
                        if last_run.is_some_and(|run| run != outer.run) {
                            state.run = next_run;
                        }
                    }
                }
            }
            Pdi => {
                if skipped_isolates != 0 {
                    skipped_isolates -= 1;
                } else if isolates > 0 {
                    skipped = 0;
                    isolates -= 1;
                    while depth != 0 {
                        let last = state.isolate;
                        depth -= 1;
                        if let Some(&outer) = stack.get(depth) {
                            state = outer;
                        }
                        if last {
                            break;
                        }
                    }
                }
                unit.level = state.level;
                unit.run = state.run;
                unit.kind = state.override_kind.unwrap_or(On);
            }
            Bn => unit.run = OMIT,
            _ => unit.kind = state.override_kind.unwrap_or(unit.kind),
        }
        if unit.run != OMIT {
            last_run = Some(unit.run);
        }
    }
}

fn weak(items: &mut [Unit], start: Bidi) {
    // W1-W3. European digits after Arabic letters become Arabic numbers.
    let mut previous = start;
    let mut context = start;
    for item in items.iter_mut() {
        if item.kind == Nsm {
            item.kind = previous;
        }
        previous = item.kind;
        match item.kind {
            L | R => context = item.kind,
            Al => {
                context = Al;
                item.kind = R;
            }
            En if context == Al => item.kind = An,
            _ => {}
        }
    }
    // W4-W6. A separator between numbers and a run of terminators
    // adjoining European digits stay inside the number.
    for i in 1..items.len().saturating_sub(1) {
        let Some([a, b, c]) = items.get_mut(i - 1..=i + 1) else {
            break;
        };
        if a.kind == c.kind && matches!((a.kind, b.kind), (En, Es | Cs) | (An, Cs)) {
            b.kind = a.kind;
        }
    }
    let mut rest = &mut *items;
    previous = start;
    while let Some((item, tail)) = rest.split_first_mut() {
        rest = tail;
        if item.kind == Et {
            let n = rest.iter().take_while(|u| u.kind == Et).count();
            let Some((span, tail)) = rest.split_at_mut_checked(n) else {
                break;
            };
            item.kind = if previous == En || tail.first().is_some_and(|u| u.kind == En) {
                En
            } else {
                On
            };
            for v in span {
                v.kind = item.kind;
            }
            rest = tail;
        }
        previous = item.kind;
    }
    // W7. Leave all neutrals in one class for N0-N2.
    context = start;
    for item in items {
        match item.kind {
            L | R => context = item.kind,
            En if context == L => item.kind = L,
            En | An => {}
            _ => item.kind = On,
        }
    }
}

const PAIRS: &[(char, char)] = &[
    ('(', ')'),
    ('[', ']'),
    ('{', '}'),
    ('（', '）'),
    ('［', '］'),
    ('｛', '｝'),
    ('「', '」'),
    ('『', '』'),
    ('【', '】'),
    ('〈', '〉'),
    ('《', '》'),
];

fn mirror(c: char) -> char {
    match c {
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        '‹' => '›',
        '›' => '‹',
        _ => PAIRS
            .iter()
            .find_map(|&(a, b)| {
                if a == c {
                    Some(b)
                } else {
                    (b == c).then_some(a)
                }
            })
            .unwrap_or(c),
    }
}

// N0. Match common brackets with the 63-entry bound. Resolve outer
// pairs first, so inner pairs see an already resolved preceding opener.
fn brackets(items: &mut [Unit], start: Bidi, base: Bidi) {
    let mut stack = [(0usize, '\0'); 63];
    let mut depth = 0usize;
    let mut ends = [0u16; MAX];
    for (at, item) in items.iter().enumerate() {
        if item.kind != On {
            continue;
        }
        if let Some(&(_, close)) = PAIRS.iter().find(|&&(a, _)| a == item.glyph) {
            let Some(slot) = stack.get_mut(depth) else {
                break;
            };
            *slot = (at, close);
            depth += 1;
        } else if let Some(open) = stack
            .get(..depth)
            .and_then(|s| s.iter().rposition(|&(_, c)| c == item.glyph))
        {
            depth = open;
            if let Some(slot) = stack.get(open).and_then(|&(i, _)| ends.get_mut(i)) {
                *slot = at as u16;
            }
        }
    }
    let mut before = start;
    for (i, &end) in ends.iter().take(items.len()).enumerate() {
        if end != 0 {
            let end = usize::from(end);
            let mut result = On;
            for u in items.get(i + 1..end).unwrap_or_default() {
                let kind = strong(u.kind);
                if kind == base {
                    result = base;
                    break;
                }
                if kind != On {
                    result = before;
                }
            }
            if let Some(open) = items.get_mut(i) {
                open.kind = result;
            }
            if let Some(close) = items.get_mut(end) {
                close.kind = result;
            }
        }
        if let Some(item) = items.get(i).filter(|u| u.kind != On) {
            before = strong(item.kind);
        }
    }
}

fn implicit(items: &mut [Unit], start: Bidi, end: Bidi, base: Bidi) {
    weak(items, start);
    brackets(items, start, base);
    let mut before = start;
    let mut rest = &mut *items;
    while let Some((first, tail)) = rest.split_first_mut() {
        rest = tail;
        if first.kind == On {
            let n = rest.iter().take_while(|k| k.kind == On).count();
            let after = rest.get(n).map_or(end, |u| strong(u.kind));
            first.kind = if before == after { before } else { base };
            let Some((span, tail)) = rest.split_at_mut_checked(n) else {
                return;
            };
            for u in span {
                u.kind = first.kind;
            }
            rest = tail;
        }
        before = strong(first.kind);
    }
    for item in items {
        item.level += match (base, item.kind) {
            (L, En | An) => 2,
            (L, R) | (R, L | En | An) => 1,
            _ => 0,
        };
    }
}

fn levels(items: &mut [Unit], base: u8) {
    if !items.iter().any(|item| {
        matches!(
            item.kind,
            Lre | Lro | Rle | Rlo | Lri | Rli | Fsi | Pdi | Pdf | Bn
        )
    }) {
        implicit(items, direction(base), direction(base), direction(base));
    } else {
        explicit(items, base);
        // Preserve the original neighbours of each run before grouping
        // by sequence. Skip removed formatting controls on both edges.
        let mut edges = [(base, base); MAX];
        let mut last = None;
        for item in items.iter().filter(|u| u.run != OMIT) {
            if let Some((pos, level)) = last {
                if let Some((_, end)) = edges.get_mut(pos) {
                    *end = item.level;
                }
                if let Some((start, _)) = edges.get_mut(usize::from(item.at)) {
                    *start = level;
                }
            }
            last = Some((usize::from(item.at), item.level));
        }
        items.sort_unstable_by_key(|u| (u.run, u.at));
        for run in items.chunk_by_mut(|a, b| a.run == b.run) {
            let (Some(first), Some(last)) = (run.first(), run.last()) else {
                continue;
            };
            if first.run == OMIT {
                break;
            }
            let level = first.level;
            let before = edges.get(usize::from(first.at)).map_or(base, |v| v.0);
            let after = edges.get(usize::from(last.at)).map_or(base, |v| v.1);
            implicit(
                run,
                direction(before.max(level)),
                direction(after.max(level)),
                direction(level),
            );
        }
        items.sort_unstable_by_key(|u| u.at);
        let mut last = base;
        for item in items.iter_mut() {
            if item.run == OMIT {
                item.level = last;
            }
            last = item.level;
        }
    }
    // L1. Keep trailing whitespace on the paragraph side.
    let mut trailing = true;
    for item in items.iter_mut().rev() {
        match bidi_class(item.glyph) {
            B | S => trailing = true,
            Ws | Lri | Rli | Fsi | Pdi | Bn | Lre | Lro | Rle | Rlo | Pdf => {}
            _ => trailing = false,
        }
        if trailing {
            item.level = base;
        }
    }
}

// L2. Keep only the visual permutation, never permute DOM places.
fn reorder(items: &[Unit], order: &mut [u16]) {
    let highest = items.iter().map(|u| u.level).max().unwrap_or(0);
    for level in (1..=highest).rev() {
        let mut rest = &mut *order;
        let mut begin = 0;
        for (at, item) in items.iter().enumerate() {
            if item.level < level {
                let Some((run, tail)) = rest.split_at_mut_checked(at - begin) else {
                    return;
                };
                run.reverse();
                let Some((_, tail)) = tail.split_first_mut() else {
                    return;
                };
                rest = tail;
                begin = at + 1;
            }
        }
        rest.reverse();
    }
}

#[inline(never)]
pub(super) fn replay(
    laid: &Laid,
    measure: &mut (impl FontMetrics + ?Sized),
    line: &Line,
    f: &TextFragment,
    rtl: bool,
    mut each: impl FnMut(Extent, bool, char) -> ControlFlow<()>,
) -> bool {
    let mut widths = [0.; MAX];
    let mut items = [EMPTY; MAX];
    let mut order = [0u16; MAX];
    let mut count = 0;
    let mut overflow = false;
    if !plain(laid, measure, line, f, |e| {
        let (Some(width), Some(unit), Some(index)) = (
            widths.get_mut(count),
            items.get_mut(count),
            order.get_mut(count),
        ) else {
            overflow = true;
            return ControlFlow::Break(());
        };
        *width = e.width;
        *index = count as u16;
        *unit = Unit {
            glyph: e.shown,
            kind: bidi_class(e.shown),
            level: u8::from(rtl),
            at: *index,
            run: 0,
        };
        count += 1;
        ControlFlow::Continue(())
    }) || overflow
    {
        return false;
    }
    let (Some(items), Some(order)) = (items.get_mut(..count), order.get_mut(..count)) else {
        return false;
    };
    shape(items);
    levels(items, u8::from(rtl));
    reorder(items, order);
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
    let mut positions = widths.iter().zip(items.iter());
    plain(laid, measure, line, f, |mut e| {
        let Some((&x, unit)) = positions.next() else {
            return ControlFlow::Break(());
        };
        // A mark shares the post-advance pen of its base in either direction.
        if e.width == 0. {
            e.x = pen.unwrap_or(x);
        } else {
            e.x = x;
            pen = Some(x + e.width);
        }
        let rtl = direction(unit.level) == R;
        let glyph = if rtl { mirror(unit.glyph) } else { unit.glyph };
        each(e, rtl, glyph)
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing)]
    use super::*;

    fn process(text: &str) -> (Vec<Unit>, Vec<u16>) {
        let mut items: Vec<_> = text
            .chars()
            .enumerate()
            .map(|(i, c)| Unit {
                at: i as u16,
                glyph: c,
                kind: bidi_class(c),
                ..EMPTY
            })
            .collect();
        let mut order: Vec<_> = (0..items.len() as u16).collect();
        shape(&mut items);
        levels(&mut items, 0);
        reorder(&items, &mut order);
        (items, order)
    }

    #[test]
    fn marks_are_transparent_but_the_non_joiner_interrupts_joining() {
        for (text, expected) in [
            ("ب\u{64e}ب", "\u{fe91}\u{64e}\u{fe90}"),
            ("ب\u{200d}ب", "\u{fe91}\u{200d}\u{fe90}"),
            ("ب\u{200c}ب", "ب\u{200c}ب"),
            ("بـب", "\u{fe91}ـ\u{fe90}"),
        ] {
            let (items, _) = process(text);
            assert_eq!(items.iter().map(|i| i.glyph).collect::<String>(), expected);
        }
    }

    #[test]
    fn empty_embeddings_preserve_the_surrounding_numeric_context() {
        for empty in [
            "\u{202b}\u{202c}",
            "\u{202a}\u{202e}\u{200d}\u{202c}\u{202c}",
        ] {
            let (items, order) = process(&format!("א{empty}1"));
            let visual: String = order
                .iter()
                .map(|&n| items[n as usize])
                .filter(|unit| unit.run != OMIT)
                .map(|unit| unit.glyph)
                .collect();
            assert_eq!(visual, "1א");
        }
    }

    #[test]
    fn explicit_overrides_and_isolates_restore_the_outer_run() {
        for (text, expected) in [
            ("x\u{202e}abc\u{202c}y", "xcbay"),
            ("x\u{2067}א1\u{2069}y", "x1אy"),
            ("x\u{2068}אa\u{2069}y", "xaאy"),
            ("x\u{2068}aא\u{2069}y", "xaאy"),
            ("x\u{2067}א\u{2066}ab\u{2069}ב\u{2069}y", "xבabאy"),
        ] {
            let (items, order) = process(text);
            let visual: String = order
                .iter()
                .map(|&n| items[n as usize].glyph)
                .filter(|&c| !matches!(bidi_class(c), Rlo | Pdf | Lri | Rli | Fsi | Pdi))
                .collect();
            assert_eq!(visual, expected, "{text:?}");
        }
    }

    #[test]
    fn overdeep_formatting_drops_no_source_place() {
        let mut text = "\u{2067}".repeat(MAX / 2 - 1);
        text.push('A');
        text.push_str(&"\u{2069}".repeat(MAX / 2 - 1));
        text.push('B');
        let (items, mut order) = process(&text);
        assert_eq!(items.len(), MAX);
        assert_eq!(items[MAX - 1].level, 0);
        order.sort_unstable();
        assert_eq!(order, (0..MAX as u16).collect::<Vec<_>>());
    }
}
