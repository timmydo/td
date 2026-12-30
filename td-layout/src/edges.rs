//! Decorated inline boxes. An inline edge rides its nearest source
//! item so it wraps with that item and adds no selectable text.
use super::*;
use crate::block::Rect;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InlineBox {
    pub id: BoxId,
    /// Absolute x and offset from the line's top.
    pub border: Rect,
    pub first: bool,
    pub last: bool,
}

// An extra allocation only on decorated lines. Keep the one-fragment
// representation of ordinary prose at its usual size.
#[derive(Debug)]
pub(super) struct Decorated<T> {
    pub values: BudgetVec<T>,
    pub boxes: BudgetVec<InlineBox>,
    pub rises: BudgetVec<f64>,
}

impl<T, M> Fragments<T, M> {
    pub(super) fn decoration(&self) -> Option<&Decorated<T>> {
        match &self.0 {
            FragmentStorage::Decorated(d, _) => d.first(),
            _ => None,
        }
    }
}
impl Line {
    pub fn inlines(&self) -> &[InlineBox] {
        self.fragments.decoration().map_or(&[], |d| &d.boxes)
    }
    pub fn text_baseline(&self, index: usize) -> f64 {
        self.baseline
            - self
                .fragments
                .decoration()
                .and_then(|d| d.rises.get(index))
                .copied()
                .unwrap_or(0.)
    }
    pub(crate) fn move_inlines(&mut self, dx: f64, counters: &mut Counters) -> Result<(), Error> {
        if let FragmentStorage::Decorated(d, _) = &mut self.fragments.0 {
            for b in &mut d.first_mut().ok_or(Error::Invalid)?.boxes {
                counters.step(1)?;
                b.border.x += dx;
                if !coordinate(b.border.x) || !coordinate(b.border.x + b.border.width) {
                    return Err(Error::Limit("MAX_COORDINATE"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub(super) enum Anchor {
    #[default]
    Baseline,
    Top,
    Bottom,
    GroupTop,
    GroupBottom,
}
#[derive(Clone, Copy, Default)]
pub(super) struct Shift {
    pub(super) anchor: Anchor,
    pub(super) rise: i64,
    group: Option<BoxId>,
    pub(super) decorated: bool,
}
impl Shift {
    fn aligned(
        self,
        style: &ComputedStyle,
        parent: &ComputedStyle,
        metrics: &mut impl FontMetrics,
        above: i64,
        below: i64,
    ) -> Result<Self, Error> {
        let rise = match keyword(style, Property::VerticalAlign) {
            "baseline" => return Ok(self),
            "top" => {
                return Ok(Self {
                    anchor: Anchor::Top,
                    rise: -above,
                    ..Self::default()
                })
            }
            "bottom" => {
                return Ok(Self {
                    anchor: Anchor::Bottom,
                    rise: below,
                    ..Self::default()
                })
            }
            "super" => round(parent.font_size() * 64. * 0.4) as i64,
            "sub" => -round(parent.font_size() * 64. * 0.2) as i64,
            "middle" => round(parent.font_size() * 16.) as i64 - (above - below) / 2,
            "text-top" => vertical(metrics, parent)?.0 - above,
            "text-bottom" => below - vertical(metrics, parent)?.1,
            _ => {
                let (a, b) = vertical(metrics, style)?;
                round(
                    crate::block::length(
                        style,
                        Property::VerticalAlign,
                        Some((a + b) as f64 / 64.),
                    )
                    .unwrap_or(0.)
                        * 64.,
                ) as i64
            }
        };
        Ok(Self {
            rise: self.rise.checked_add(rise).ok_or(Error::Invalid)?,
            ..self
        })
    }

    pub(super) fn value(self, above: i64, below: i64) -> i64 {
        self.rise
            + match self.anchor {
                Anchor::Baseline => 0,
                Anchor::Top | Anchor::GroupTop => above,
                Anchor::Bottom | Anchor::GroupBottom => -below,
            }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Span {
    id: BoxId,
    start: usize,
    first: bool,
    leading_space: bool,
    trailing_space: bool,
    end: Option<usize>,
    before: i64,
    adjust: i64,
    left: Side,
    right: Side,
    after: i64,
    top: f64,
    bottom: f64,
    previous: Shift,
    shift: Shift,
    above: i64,
    below: i64,
}
/// Whether inline layout keeps a separate border rectangle for this style.
pub fn needed(style: &ComputedStyle) -> bool {
    use Property::*;
    keyword(style, VerticalAlign) != "baseline"
        || matches!(style.get(BackgroundColor),Some(ComputedValue::Color(c)) if c.alpha!=0)
        || [
            MarginLeft,
            MarginRight,
            PaddingLeft,
            PaddingRight,
            PaddingTop,
            PaddingBottom,
            BorderLeftWidth,
            BorderRightWidth,
            BorderTopWidth,
            BorderBottomWidth,
        ]
        .iter()
        .any(|&prop| {
            !matches!(
                style.get(prop),
                None | Some(ComputedValue::Length(Length::Px(0.) | Length::Auto))
            )
        })
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Side {
    margin: i64,
    ink: i64,
}
impl Side {
    pub(crate) fn advance(self) -> i64 {
        self.margin + self.ink
    }
    pub(crate) fn present(self) -> bool {
        self.margin != 0 || self.ink != 0
    }
}
pub(crate) fn edge(style: &ComputedStyle, basis: f64, opening: bool) -> Side {
    use Property::*;
    let (margin, border, padding) = if opening {
        (MarginLeft, BorderLeftWidth, PaddingLeft)
    } else {
        (MarginRight, BorderRightWidth, PaddingRight)
    };
    let px = |p| crate::block::length(style, p, Some(basis)).unwrap_or(0.);
    Side {
        margin: round(64. * px(margin)) as i64,
        ink: round(64. * (px(border).max(0.) + px(padding).max(0.))) as i64,
    }
}
/// A pending item's end-of-line policy. Keep the wrap decision made at
/// the source, including the parent's decision for an inline-block.
#[derive(Clone, Copy)]
pub(crate) enum Item {
    Solid,
    NoWrap,
    Hanging,
    HangingNoWrap,
    Kept,
    KeptNoWrap,
    /// A collapsible space carrying the sides of an otherwise empty box.
    /// The sides survive at the line end, the glyph does not.
    Blank,
}

impl Item {
    pub(crate) fn solid(soft: bool) -> Self {
        if soft {
            Self::Solid
        } else {
            Self::NoWrap
        }
    }
    pub(crate) fn text(space: bool, preserve: bool, soft: bool, decorated: bool) -> Self {
        if !space {
            Self::solid(soft)
        } else if decorated && (preserve || !soft) {
            if soft {
                Self::Kept
            } else {
                Self::KeptNoWrap
            }
        } else if soft {
            Self::Hanging
        } else {
            Self::HangingNoWrap
        }
    }
    pub(crate) fn soft(self) -> bool {
        matches!(self, Self::Solid | Self::Hanging | Self::Kept | Self::Blank)
    }
    pub(crate) fn hangs(self) -> bool {
        matches!(self, Self::Hanging | Self::HangingNoWrap)
    }
    pub(crate) fn keeps_space(self) -> bool {
        matches!(self, Self::Kept | Self::KeptNoWrap)
    }
    pub(super) fn space(self) -> bool {
        self.keeps_space() || self.hangs() || matches!(self, Self::Blank)
    }
}

/// Spaces wait through controls. When a space becomes a blank badge,
/// its sides make earlier spaces interior, but its own glyph still hangs.
#[derive(Default)]
pub(crate) struct Hanging {
    earlier: i64,
    last: i64,
}
impl Hanging {
    pub(crate) fn width(&self) -> i64 {
        self.earlier.saturating_add(self.last)
    }
    pub(crate) fn hold_space(&mut self, advance: i64) {
        self.earlier = self.width();
        self.last = advance;
    }
    /// Return the width that becomes interior at a solid item.
    pub(crate) fn settle(&mut self, item: Item) -> i64 {
        if matches!(item, Item::Blank) {
            core::mem::take(&mut self.earlier)
        } else {
            core::mem::take(self).width()
        }
    }
}

pub(crate) enum Close {
    Attach,
    Omit,
    Insert(Item),
}

/// Resolve a close in both line layout and intrinsic measurement. An
/// opening crosses a hard break until used. A block interrupts the run
/// and resumes its ancestors without opening sides.
pub(crate) fn closing(
    style: &ComputedStyle,
    basis: f64,
    first: bool,
    empty: bool,
    gap: bool,
    after_break: bool,
    right: Side,
) -> Close {
    if !empty {
        return Close::Attach;
    }
    if (!first && !after_break)
        || !(right.present()
            || (first && edge(style, basis, true).present())
            || vertical_sides(style, basis) != (0., 0.))
    {
        return Close::Omit;
    }
    Close::Insert(if gap {
        Item::Blank
    } else {
        Item::solid(white_space(style).2)
    })
}

fn vertical_sides(style: &ComputedStyle, basis: f64) -> (f64, f64) {
    let px = |p| {
        crate::block::length(style, p, Some(basis))
            .unwrap_or(0.)
            .max(0.)
    };
    (
        px(Property::PaddingTop) + px(Property::BorderTopWidth),
        px(Property::PaddingBottom) + px(Property::BorderBottomWidth),
    )
}

impl Pending {
    pub(super) fn hangs(&self) -> bool {
        self.rule.hangs()
    }
    pub(super) fn x(&self) -> f64 {
        (self.pen + self.leading) as f64 / 64.
    }
    pub(super) fn end(&self) -> f64 {
        (self.pen + self.advance - self.trailing) as f64 / 64.
    }
    pub(super) fn rise(&self, above: i64, below: i64) -> i64 {
        let rise = match self.content {
            Content::Text { rise, .. } => rise,
            _ => 0,
        };
        Shift {
            rise,
            anchor: self.anchor,
            ..Shift::default()
        }
        .value(above, below)
    }
}

impl<'s, 'd, 'm, M: FontMetrics> Flow<'s, 'd, 'm, M> {
    pub(super) fn align_atomic(
        &mut self,
        style: StyleId,
        parent: StyleId,
        above: i64,
        below: i64,
    ) -> Result<Shift, Error> {
        let s = self.styled.style(style).ok_or(Error::Invalid)?;
        if keyword(s, Property::VerticalAlign) == "baseline" {
            return Ok(self.shift);
        }
        self.shift.aligned(
            s,
            self.styled.style(parent).ok_or(Error::Invalid)?,
            self.metrics,
            above,
            below,
        )
    }
    pub(crate) fn open(
        &mut self,
        id: BoxId,
        basis: f64,
        first: bool,
        counters: &mut Counters,
    ) -> Result<(), Error> {
        let b = self.styled.box_node(id).ok_or(Error::Invalid)?;
        let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
        let parent = b
            .parent
            .and_then(|i| self.styled.box_node(i))
            .map_or(self.strut, |p| p.style);
        let (above, below) = vertical(self.metrics, style)?;
        let mut shift = self.shift.aligned(
            style,
            self.styled.style(parent).ok_or(Error::Invalid)?,
            self.metrics,
            above,
            below,
        )?;
        shift.decorated = true;
        if matches!(shift.anchor, Anchor::Top | Anchor::Bottom) {
            shift.group = Some(id);
            shift.anchor = if matches!(shift.anchor, Anchor::Top) {
                Anchor::GroupTop
            } else {
                Anchor::GroupBottom
            };
        }
        let left = if first {
            edge(style, basis, true)
        } else {
            Side::default()
        };
        let (top, bottom) = vertical_sides(style, basis);
        let span = Span {
            id,
            start: self.pending.len(),
            first,
            leading_space: false,
            trailing_space: false,
            end: None,
            left,
            right: Side::default(),
            before: 0,
            after: 0,
            adjust: 0,
            top,
            bottom,
            previous: self.shift,
            shift,
            above,
            below,
        };
        if self.spans.is_none() {
            self.spans = Some(BudgetVec::new(self.memory)?);
        }
        let spans = self.spans.as_mut().ok_or(Error::Invalid)?;
        counters.step(1)?;
        spans.try_push(span)?;
        self.leading += left.advance();
        self.shift = shift;
        Ok(())
    }
    pub(crate) fn close(
        &mut self,
        id: BoxId,
        basis: f64,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        let Some(spans) = self.spans.as_ref() else {
            return Ok(());
        };
        let mut open = None;
        for (i, s) in spans.iter().enumerate().rev() {
            counters.step(1)?;
            if s.id == id {
                open = Some(i);
                break;
            }
        }
        let Some(index) = open else { return Ok(()) };
        let span = *spans.get(index).ok_or(Error::Invalid)?;
        let b = self.styled.box_node(id).ok_or(Error::Invalid)?;
        let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
        let right = edge(style, basis, false);
        let extra = right.advance();
        let close = closing(
            style,
            basis,
            span.first,
            span.start == self.pending.len(),
            span.leading_space,
            self.after_newline,
            right,
        );
        if let Close::Insert(rule) = close {
            let boundary = self.breaks.empty(matches!(rule, Item::Blank));
            if matches!(rule, Item::Blank) {
                // Give the space its box, then decide whether to keep
                // its glyph when the line's final prefix is known.
                let n = self.pending.len();
                if boundary.ordinary && n > 1 {
                    self.choices.choose(n - 1);
                }
                let last = self.pending.last_mut().ok_or(Error::Invalid)?;
                last.rule = rule;
                self.choices.hanging.settle(rule);
                last.leading = core::mem::take(&mut self.leading);
                last.advance += last.leading;
                self.pen += last.leading;
                for s in self.spans.as_mut().ok_or(Error::Invalid)?.iter_mut() {
                    counters.step(1)?;
                    if s.end.is_none() && s.leading_space && s.start == n {
                        s.start = n.saturating_sub(1);
                        s.leading_space = false;
                    }
                }
            } else {
                self.note(&boundary);
                self.queue(
                    Pending {
                        node: b.node,
                        style: b.style,
                        display: DisplayText::Source,
                        pen: 0,
                        advance: 0,
                        leading: 0,
                        trailing: 0,
                        anchor: self.shift.anchor,
                        above: span.above + self.shift.rise,
                        below: span.below - self.shift.rise,
                        rule,
                        content: Content::Empty,
                        source: Source::Dom,
                    },
                    counters,
                    sink,
                )?;
                self.last_space = false;
            }
        }
        let spans = self.spans.as_mut().ok_or(Error::Invalid)?;
        counters.step(spans.len().saturating_sub(index))?;
        let Some(s) = spans.iter_mut().rev().find(|s| s.id == id) else {
            return Ok(());
        };
        self.shift = s.previous;
        let mut end = self.pending.len();
        while end > s.start && self.pending.get(end - 1).is_some_and(Pending::hangs) {
            counters.step(1)?;
            end -= 1;
        }
        s.end = Some(end);
        s.trailing_space = end < self.pending.len();
        if end <= s.start {
            if s.first {
                self.leading -= s.left.advance();
            }
            return Ok(());
        }
        let last = self.pending.get_mut(end - 1).ok_or(Error::Invalid)?;
        last.trailing += extra;
        last.advance += extra;
        let blank = matches!(last.rule, Item::Blank);
        s.right = right;
        self.pen += extra;
        if !coordinate(self.pen as f64 / 64.) {
            return Err(Error::Limit("MAX_COORDINATE"));
        }
        while self.cut.is_none() && (extra > 0 || blank) {
            let width = self.pen - self.choices.hanging.width();
            if !self.over(width, 0) {
                break;
            }
            if self.beside.is_some() {
                self.descend(width - self.pen, counters)?;
                if !self.over(width, 0) {
                    break;
                }
            }
            let before = |&at: &usize| at > 0 && at < end;
            let (at, kind) = match self.choices.ordinary().filter(before) {
                Some(at) => (at, LineEnd::Wrap),
                None => match self.choices.emergency_at.filter(before) {
                    Some(at) => (at, LineEnd::Split),
                    None => break,
                },
            };
            self.break_at(at, kind, counters, sink)?;
            end -= at;
        }
        Ok(())
    }
}

// Edges have their own positions in tree order. The running pen
// uses their advances to fit a word while a boundary space might
// still hang. Once the break is known, place the edges around the
// spaces that survived, then advance the source items exactly once.
pub(super) fn position(
    spans: &mut Option<BudgetVec<Span>>,
    items: &mut [Pending],
    counters: &mut Counters,
) -> Result<(), Error> {
    let Some(spans) = spans.as_mut().filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let Some(mut pen) = items.first().map(|p| p.pen) else {
        return Ok(());
    };
    counters.step(items.len())?;
    for p in items.iter_mut() {
        p.advance -= p.leading + p.trailing;
        p.leading = 0;
        p.trailing = 0;
    }
    // Opening sides appear outermost first, closing sides innermost first.
    for s in spans.iter_mut() {
        counters.step(1)?;
        if s.leading_space && s.start > 0 && s.start <= items.len() {
            s.start -= 1;
            s.leading_space = false;
        }
        if s.trailing_space && s.end.is_some_and(|end| end < items.len()) {
            s.end = s.end.map(|end| end + 1);
            s.trailing_space = false;
        }
        if s.first && s.start < s.end.unwrap_or(items.len()).min(items.len()) {
            let first = items.get_mut(s.start).ok_or(Error::Invalid)?;
            s.before = first.leading + s.left.margin;
            first.leading += s.left.advance();
        }
    }
    for s in spans.iter_mut().rev() {
        counters.step(1)?;
        if let Some(end) = s.end.filter(|&e| e > s.start && e <= items.len()) {
            let last = items.get_mut(end - 1).ok_or(Error::Invalid)?;
            last.trailing += s.right.advance();
            s.after = last.trailing - s.right.margin;
        }
    }
    counters.step(items.len())?;
    for p in items {
        p.pen = pen;
        p.advance += p.leading + p.trailing;
        pen = pen.checked_add(p.advance).ok_or(Error::Invalid)?;
    }
    Ok(())
}

pub(super) fn skip_space(
    spans: &mut [Span],
    at: usize,
    counters: &mut Counters,
) -> Result<(), Error> {
    for s in spans.iter_mut().rev().take_while(|s| s.start == at) {
        counters.step(1)?;
        if s.end.is_none() {
            s.start += 1;
            s.leading_space = true;
        }
    }
    Ok(())
}

// Align an entire subtree, not each letter separately. Visit the
// innermost groups first so their items are already settled when an
// outer group measures its own descendants. Only mutate the emitted
// prefix; an open span computes a fresh adjustment on its next line.
pub(super) fn align_groups(
    spans: &mut Option<BudgetVec<Span>>,
    items: &mut [Pending],
    counters: &mut Counters,
) -> Result<(i64, i64), Error> {
    let mut sizes = (0, 0);
    let Some(spans) = spans else { return Ok(sizes) };
    for i in (0..spans.len()).rev() {
        counters.step(1)?;
        let s = *spans.get(i).ok_or(Error::Invalid)?;
        if s.shift.group != Some(s.id) {
            continue;
        }
        let end = s.end.unwrap_or(items.len()).min(items.len());
        if s.start >= end {
            continue;
        }
        let group = items.get_mut(s.start..end).ok_or(Error::Invalid)?;
        let mut a = s.above + s.shift.rise;
        let mut b = s.below - s.shift.rise;
        counters.step(group.len())?;
        for p in group.iter().filter(|p| p.anchor.in_group()) {
            a = a.max(p.above);
            b = b.max(p.below);
        }
        for nested in spans.iter().skip(i + 1).take_while(|n| n.start < end) {
            counters.step(1)?;
            if nested.shift.group == Some(s.id) && nested.end.is_none_or(|e| e > nested.start) {
                a = a.max(nested.above + nested.shift.rise);
                b = b.max(nested.below - nested.shift.rise);
            }
        }
        let top = matches!(s.shift.anchor, Anchor::GroupTop);
        let delta = if top {
            sizes.0 = sizes.0.max(a + b);
            -a
        } else {
            sizes.1 = sizes.1.max(a + b);
            b
        };
        for nested in spans.iter_mut().skip(i).take_while(|n| n.start < end) {
            counters.step(1)?;
            if nested.shift.group == Some(s.id) {
                nested.adjust = delta;
            }
        }
        counters.step(group.len())?;
        for p in group.iter_mut().filter(|p| p.anchor.in_group()) {
            p.anchor = if top { Anchor::Top } else { Anchor::Bottom };
            p.above += delta;
            p.below -= delta;
            match &mut p.content {
                Content::Text { rise, .. } => *rise += delta,
                Content::Image(_, _, _, rise) => *rise += delta as f64 / 64.,
                _ => {}
            }
        }
    }
    Ok(sizes)
}
impl Anchor {
    fn in_group(self) -> bool {
        matches!(self, Self::GroupTop | Self::GroupBottom)
    }
}

pub(super) fn dimensions(
    items: &[Pending],
    above: i64,
    below: i64,
    aligned: (i64, i64),
) -> (i64, i64) {
    let (mut a, mut b) = (above, below);
    let (mut top, mut bottom) = aligned;
    for p in items {
        match p.anchor {
            Anchor::Baseline => {
                a = a.max(p.above);
                b = b.max(p.below);
            }
            Anchor::Top | Anchor::GroupTop => top = top.max(p.below),
            Anchor::Bottom | Anchor::GroupBottom => bottom = bottom.max(p.above),
        }
    }
    b = b.max(top - a);
    a = a.max(bottom - b);
    (a, b)
}

pub(super) fn settle(
    spans: &mut Option<BudgetVec<Span>>,
    count: usize,
    counters: &mut Counters,
) -> Result<(), Error> {
    let Some(spans) = spans.as_mut() else {
        return Ok(());
    };
    let mut keep = 0;
    for i in 0..spans.len() {
        counters.step(1)?;
        let span = spans.get_mut(i).ok_or(Error::Invalid)?;
        if span.end.is_some_and(|e| e <= count) {
            continue;
        }
        if span.start < count {
            span.first = false;
        }
        span.start = span.start.saturating_sub(count);
        span.leading_space &= span.start > 0;
        span.end = span.end.map(|e| e - count);
        spans.swap(i, keep);
        keep += 1;
    }
    spans.truncate(keep);
    Ok(())
}

pub(super) fn pieces(
    spans: &Option<BudgetVec<Span>>,
    items: &[Pending],
    bounds: &mut LineBounds,
    ascent: (i64, i64),
    memory: &Budget,
    keep: bool,
    counters: &mut Counters,
) -> Result<Fragments<TextFragment>, Error> {
    let mut fragments = Fragments::with(());
    let Some(spans) = spans.as_ref() else {
        return Ok(fragments);
    };
    let (a, b) = ascent;
    for span in spans.iter() {
        counters.step(1)?;
        let end = span.end.unwrap_or(items.len()).min(items.len());
        if span.start >= end {
            continue;
        }
        let last = span.end == Some(end);
        let first = items.get(span.start).ok_or(Error::Invalid)?;
        let final_item = items.get(end - 1).ok_or(Error::Invalid)?;
        let left = (first.pen + if span.first { span.before } else { 0 }) as f64 / 64.;
        let right = if last {
            final_item.end() + span.after as f64 / 64.
        } else {
            (final_item.pen + final_item.advance) as f64 / 64.
        };
        let baseline = (a - span.shift.value(a, b) - span.adjust) as f64 / 64.;
        let top = baseline - span.above as f64 / 64. - span.top;
        let bottom = baseline + span.below as f64 / 64. + span.bottom;
        let border = Rect {
            x: left,
            y: top,
            width: (right - left).max(0.),
            height: (bottom - top).max(0.),
        };
        bounds.left = bounds.left.min(left);
        bounds.right = bounds.right.max(right);
        bounds.top = bounds.top.min(bounds.y + top);
        bounds.bottom = bounds.bottom.max(bounds.y + bottom);
        if keep {
            if counters.fragments >= counters.limits.fragments {
                return Err(Error::Limit("MAX_FRAGMENTS"));
            }
            counters.fragments += 1;
            if !matches!(fragments.0, FragmentStorage::Decorated(..)) {
                let mut d = BudgetVec::new(memory)?;
                counters.admit_growth(&mut d)?;
                d.try_push(Decorated {
                    values: BudgetVec::new(memory)?,
                    boxes: BudgetVec::new(memory)?,
                    rises: BudgetVec::new(memory)?,
                })?;
                fragments.0 = FragmentStorage::Decorated(d, ());
            }
            let FragmentStorage::Decorated(d, _) = &mut fragments.0 else {
                return Err(Error::Invalid);
            };
            let boxes = &mut d.first_mut().ok_or(Error::Invalid)?.boxes;
            counters.admit_growth(boxes)?;
            boxes.try_push(InlineBox {
                id: span.id,
                border,
                first: span.first,
                last,
            })?;
        }
    }
    Ok(fragments)
}
