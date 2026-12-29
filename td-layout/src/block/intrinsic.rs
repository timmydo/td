//! Min-content and max-content widths (CSS 2.2 §17.5.2.2's minimum and
//! maximum cell widths) of block content, for table columns: the widest
//! piece nothing may break and the widest line only forced breaks end,
//! by the same white space, wrap opportunities and advances inline layout
//! uses. Work is charged per box and scalar, as layout's is.
use super::table::{units, up, Measured};
use super::*;
use crate::inline::edges::{self as inline_edges, Close, Item};
use crate::inline::{
    advance, letter_spacing, shown, tab_advance, tab_interval, transformed, white_space,
};

/// Work a measured block, table or image costs: its style read, its
/// edges resolved and its children gathered or size taken take some ten
/// times a scalar's time, which a unit of work is (DESIGN.md §6).
pub(super) const MEASURE_BOX: usize = 8;
/// Whole px, rounded half up as a line's fit test rounds, in 1/64 px.
fn whole(units: i64) -> i64 {
    units.saturating_add(32).div_euclid(64).saturating_mul(64)
}
/// An inline sequence measured so far.
#[derive(Default)]
struct Measure {
    /// Only the first solid item consumes this. An empty line drops it.
    indent: i64,
    /// The line's pen excluding hanging spaces.
    line: i64,
    /// Hanging spaces, laid if another solid item follows.
    pending: i64,
    /// The piece no opportunity breaks, and spaces inside it pending.
    word: i64,
    leading: i64,
    word_pending: i64,
    min: i64,
    max: i64,
    /// A collapsible space was the last scalar, or the line just started.
    last_space: bool,
    previous_cr: bool,
    breaks: crate::breaks::Wrapping,
    depth: usize,
    previous: Option<BoxId>,
    /// The last item that can carry a closing side, including controls.
    last_attached: Option<BoxId>,
    gap: Option<BoxId>,
    after_break: bool,
}
impl Measure {
    fn new() -> Self {
        Self {
            last_space: true,
            ..Self::default()
        }
    }
    fn opportunity(&mut self) {
        self.min = self.min.max(whole(self.word));
        self.word = 0;
        self.word_pending = 0;
    }
    fn opening(&mut self) -> i64 {
        core::mem::take(&mut self.leading).saturating_add(core::mem::take(&mut self.indent))
    }
    fn solid(&mut self, advance: i64) {
        let advance = advance.saturating_add(self.opening());
        self.line = self
            .line
            .saturating_add(self.pending)
            .saturating_add(advance);
        self.pending = 0;
        self.word = self
            .word
            .saturating_add(self.word_pending)
            .saturating_add(advance);
        self.word_pending = 0;
    }
    fn note(&mut self, decision: &crate::breaks::Decision) {
        if decision.intrinsic {
            if let Some(dash) = decision.hyphen.filter(|_| !decision.optional_dash) {
                // A visible dash makes any held spaces interior.
                self.word = self
                    .word
                    .saturating_add(self.word_pending)
                    .saturating_add(dash);
            }
            self.opportunity();
        }
    }
    fn atomic(&mut self, least: i64, most: i64, soft: bool, style: &ComputedStyle) {
        let edge = self.breaks.atomic(soft, style);
        self.note(&edge);
        self.solid(least);
        self.line = self.line.saturating_add(most.saturating_sub(least));
    }
    fn item(&mut self, id: BoxId, rule: Item, least: i64, most: i64) {
        self.after_break = false;
        if rule.hangs() {
            self.gap = Some(id);
            self.pending = self.pending.saturating_add(most);
            self.word_pending = self.word_pending.saturating_add(least);
            return;
        }
        self.last_attached = Some(id);
        self.gap = None;
        let gap = if matches!(rule, Item::Blank) {
            self.word_pending = 0;
            core::mem::take(&mut self.pending)
        } else {
            0
        };
        self.solid(least);
        self.pending = gap;
        self.line = self.line.saturating_add(most.saturating_sub(least));
    }
    fn edge(&mut self, id: BoxId, edge: InlineEdge, style: &ComputedStyle) {
        // Box ids follow tree order. A later item before this close
        // belongs to the span, even if a child supplied it.
        let inside = |item: Option<BoxId>| item.is_some_and(|i| i.index() > id.index());
        if !matches!(edge, InlineEdge::Close) {
            self.depth += 1;
            if matches!(edge, InlineEdge::Open) {
                self.leading = self
                    .leading
                    .saturating_add(inline_edges::edge(style, 0., true).advance());
            } else {
                self.previous = Some(id);
            }
            return;
        }
        self.depth = self.depth.saturating_sub(1);
        let right = inline_edges::edge(style, 0., false);
        let first = self.previous != Some(id) && !inside(self.previous);
        let width = right.advance();
        match inline_edges::closing(
            style,
            0.,
            first,
            !inside(self.last_attached),
            inside(self.gap),
            self.after_break,
            right,
        ) {
            Close::Omit => {}
            Close::Insert(rule) => {
                let edge = self.breaks.empty(matches!(rule, Item::Blank));
                self.note(&edge);
                self.item(id, rule, width, width);
                self.last_space = matches!(rule, Item::Blank);
            }
            Close::Attach => {
                // The right side precedes any hanging gap and the
                // opportunity after the last item.
                self.line = self.line.saturating_add(width);
                self.word = self.word.saturating_add(width);
            }
        }
    }
    fn hard_break(&mut self) {
        self.previous = self.last_attached.take().or(self.previous);
        self.gap = None;
        self.after_break = true;
        self.breaks = Default::default();
        self.indent = 0;
        self.opportunity();
        self.max = self.max.max(whole(self.line));
        self.line = 0;
        self.pending = 0;
        self.last_space = true;
    }
}

impl<M: FontMetrics> Engine<'_, '_, '_, '_, M> {
    fn intrinsic_indent(&self, strut: StyleId) -> Result<i64, Error> {
        let style = self.styled.style(strut).ok_or(Error::Invalid)?;
        Ok(units(
            length(style, Property::TextIndent, Some(0.)).unwrap_or(0.),
        ))
    }

    /// The intrinsic widths of the content of a block container, the
    /// siblings from `first` up to `until`, in whole px as 1/64 px.
    pub(super) fn content_intrinsic(
        &mut self,
        first: Option<BoxId>,
        until: Option<BoxId>,
        strut: StyleId,
        depth: usize,
    ) -> Result<(i64, i64), Error> {
        self.content_with(first, until, strut, None, depth)
    }
    /// As content_intrinsic, led by an inside marker's advance and whether
    /// a line may wrap after it. The events' storage is charged while it is
    /// held and given back after, so that measuring the same content for
    /// each table around it charges its peak, not a multiple.
    pub(super) fn content_with(
        &mut self,
        first: Option<BoxId>,
        until: Option<BoxId>,
        strut: StyleId,
        mut lead: Option<(i64, bool)>,
        depth: usize,
    ) -> Result<(i64, i64), Error> {
        if depth > self.counters.limits.depth {
            return Err(Error::Limit("MAX_DEPTH"));
        }
        let before = self.counters.bytes;
        let events = self.events(first, until)?;
        let held = self.counters.bytes - before;
        let measured = self.measure_events(&events, strut, &mut lead, depth);
        self.counters.bytes -= held;
        let (mut min, mut max) = measured?;
        // A marker before nothing inline is a line of its own.
        if let Some((advance, _)) = lead {
            let advance = advance.saturating_add(self.intrinsic_indent(strut)?);
            min = min.max(whole(advance));
            max = max.max(whole(advance));
        }
        Ok((min, max.max(min)))
    }
    fn measure_events(
        &mut self,
        events: &Events,
        strut: StyleId,
        lead: &mut Option<(i64, bool)>,
        depth: usize,
    ) -> Result<(i64, i64), Error> {
        let (mut min, mut max) = (0i64, 0i64);
        let mut at = 0;
        while let Some(event) = events.get(at).copied() {
            let (least, most) = match event {
                Event::Block(id) => {
                    if let Some((advance, _)) = lead.take() {
                        let advance = advance.saturating_add(self.intrinsic_indent(strut)?);
                        min = min.max(whole(advance));
                        max = max.max(whole(advance));
                    }
                    let b = *self.styled.box_node(id).ok_or(Error::Invalid)?;
                    let role = self.role(&b)?;
                    if let Some(end) = self.table_run(events, at, role)? {
                        let measured = self.table_intrinsic(
                            Measured::Anonymous(events, at..end),
                            strut,
                            depth + 1,
                        )?;
                        at = end;
                        measured
                    } else {
                        at += 1;
                        self.block_intrinsic(id, b, role, depth + 1)?
                    }
                }
                Event::Inline(_)
                | Event::Edge(..)
                | Event::Float(_)
                | Event::Atomic(_)
                | Event::Absolute(_) => {
                    let start = at;
                    while events.get(at).is_some_and(|e| e.flows()) {
                        at += 1;
                    }
                    self.inline_intrinsic(events, start..at, strut, lead.take(), depth)?
                }
            };
            min = min.max(least);
            max = max.max(most);
        }
        Ok((min, max))
    }
    /// A list item's inside marker, measured as layout lays it: its
    /// advance, and whether its item's lines wrap after it.
    pub(super) fn inside_marker(
        &mut self,
        id: BoxId,
        b: &BoxNode,
    ) -> Result<Option<(i64, bool)>, Error> {
        let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
        if b.kind != BoxKind::Block
            || keyword(style, Property::Display) != "list-item"
            || keyword(style, Property::ListStylePosition) != "inside"
        {
            return Ok(None);
        }
        let Some(kind) = MarkerKind::from_keyword(keyword(style, Property::ListStyleType)) else {
            return Ok(None);
        };
        let soft = white_space(style).2;
        let ordinal = self.styled.ordinal(id).ok_or(Error::Invalid)?;
        let marker = Marker::new(
            self.styled,
            self.metrics,
            (b.node, b.style),
            (kind, ordinal),
            None,
            &mut self.counters,
        )?;
        Ok(Some((marker.advance, soft)))
    }
    /// A block-level box's contribution: its intrinsic content widths, or
    /// its width where set in px, within its px min and max, with its
    /// padding, border and margins; percentages are auto, or 0 for edges.
    pub(super) fn block_intrinsic(
        &mut self,
        id: BoxId,
        b: BoxNode,
        role: Option<TableRole>,
        depth: usize,
    ) -> Result<(i64, i64), Error> {
        self.block_contribution(id, b, role, None, depth)
    }
    /// block_intrinsic(), or a flex item's contribution (Flexbox 1
    /// §9.9.3) where `flex` is given: a block's widths clamped by its flex
    /// base size, as a maximum where it cannot grow and a minimum where it
    /// cannot shrink, never below its automatic minimum, then within its
    /// min and max widths.
    pub(super) fn block_contribution(
        &mut self,
        id: BoxId,
        b: BoxNode,
        role: Option<TableRole>,
        flex: Option<flex::Contribution>,
        depth: usize,
    ) -> Result<(i64, i64), Error> {
        self.counters.step(MEASURE_BOX)?;
        let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
        let margin = edges(
            style,
            [
                Property::MarginTop,
                Property::MarginRight,
                Property::MarginBottom,
                Property::MarginLeft,
            ],
            0.0,
            false,
        );
        let around = up(margin.horizontal());
        if b.kind == BoxKind::Image {
            let (least, most) = self.image_intrinsic(&b)?;
            return Ok(((least + around).max(0), (most + around).max(0)));
        }
        let (least, most) = if role == Some(TableRole::Table) {
            self.table_intrinsic(Measured::Root(id), b.style, depth)?
        } else {
            let dims = sized(self.styled, &b, style, None, None, None)?;
            let decoration = dims.decoration().horizontal();
            let to_content = |v: f64| {
                if keyword(style, Property::BoxSizing) == "border-box" {
                    (v - decoration).max(0.0)
                } else {
                    v.max(0.0)
                }
            };
            let low = length(style, Property::MinWidth, None).map_or(0.0, to_content);
            let high = length(style, Property::MaxWidth, None).map_or(f64::INFINITY, to_content);
            let bound = |w: i64| units((w as f64 / 64.0).min(high).max(low));
            let preferred = length(style, Property::Width, None).map(|w| up(to_content(w)));
            let base = flex.map(|f| match f.basis {
                flex::Basis::Length(v) => Some(up(to_content(v))),
                flex::Basis::Width => preferred,
                flex::Basis::Content => None,
            });
            // Content is measured where no width stands for it.
            let content = if preferred.is_none() || base == Some(None) {
                let lead = self.inside_marker(id, &b)?;
                Some(self.box_content(&b, lead, depth)?)
            } else {
                None
            };
            let (least, most) = match (preferred, content) {
                (Some(w), _) => (w, w),
                (None, Some(measured)) => measured,
                (None, None) => return Err(Error::Invalid),
            };
            let (least, most) = match flex {
                Some(item) => {
                    let base = match (base.flatten(), content) {
                        (Some(base), _) => base,
                        (None, Some((_, most))) => most,
                        (None, None) => return Err(Error::Invalid),
                    };
                    let (mut l, mut m) = (least, most);
                    if !item.growable {
                        (l, m) = (l.min(base), m.min(base));
                    }
                    if !item.shrinkable {
                        (l, m) = (l.max(base), m.max(base));
                    }
                    // Lowered by its base size: its automatic minimum, its
                    // min-content width or its width where that is less,
                    // holds it (§4.5), where its min-width is auto and it
                    // is no scroll container.
                    let automatic =
                        matches!(
                            style.get(Property::MinWidth),
                            Some(ComputedValue::Length(Length::Auto)) | None
                        ) && matches!(keyword(style, Property::OverflowX), "visible" | "clip");
                    if automatic && (l < least || m < most) {
                        let (low, _) = match content {
                            Some(measured) => measured,
                            None => {
                                let lead = self.inside_marker(id, &b)?;
                                self.box_content(&b, lead, depth)?
                            }
                        };
                        let floor = low.min(preferred.unwrap_or(low));
                        (l, m) = (l.max(floor), m.max(floor));
                    }
                    (l, m)
                }
                None => (least, most),
            };
            let (least, most) = (bound(least), bound(most));
            (least + up(decoration), most + up(decoration))
        };
        Ok(((least + around).max(0), (most + around).max(0)))
    }
    /// A replaced element's border box: its size with percentages as auto,
    /// and none at all where its width or maximum is a percentage, which
    /// may shrink it to nothing (CSS Sizing 3 §5.2.2). A ratio alone
    /// stretches to no width, so contributes nothing, but under a
    /// percentage width its widest is the default object size's 300, as
    /// Blink has it (DESIGN.md §5, "Intrinsic sizes").
    fn image_intrinsic(&mut self, b: &BoxNode) -> Result<(i64, i64), Error> {
        let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
        let relative = |p| {
            matches!(
                style.get(p),
                Some(ComputedValue::Length(
                    Length::Percent(_) | Length::Calc { .. } | Length::Bounded { .. }
                ))
            )
        };
        // No natural width or height: one with no ratio is 300 wide
        // whatever this says.
        let mut intrinsic = lookup(self.request, b);
        if let Some(alone) = intrinsic
            .as_mut()
            .filter(|i| i.width.is_none() && i.height.is_none())
        {
            if relative(Property::Width) {
                alone.width = Some(300 * 64);
            }
        }
        let dims = sized(self.styled, b, style, None, None, intrinsic)?;
        let decoration = up(dims.decoration().horizontal());
        let most = units(dims.width) + decoration;
        let least = if relative(Property::Width) || relative(Property::MaxWidth) {
            decoration
        } else {
            most
        };
        Ok((least, most))
    }
    /// An inline sequence: its widest unbreakable piece and its widest
    /// line between forced breaks, as Flow lays them (DESIGN.md §4).
    fn inline_intrinsic(
        &mut self,
        events: &Events,
        range: Range<usize>,
        strut: StyleId,
        lead: Option<(i64, bool)>,
        depth: usize,
    ) -> Result<(i64, i64), Error> {
        let mut m = Measure::new();
        let mut in_word = false;
        if range.start == 0 {
            m.indent = self.intrinsic_indent(strut)?;
        }
        let mut stops: Option<i64> = None;
        // An inside marker: whole, a wrap opportunity after it where its
        // item wraps, and spaces after it dropped as at a line's start.
        if let Some((advance, soft)) = lead {
            self.counters.step(1)?;
            m.atomic(
                advance,
                advance,
                soft,
                self.styled.style(strut).ok_or(Error::Invalid)?,
            );
        }
        for index in range {
            let id = match events.get(index).copied() {
                Some(Event::Inline(id)) => id,
                Some(Event::Edge(id, edge)) => {
                    self.counters.step(1)?;
                    let style = self
                        .styled
                        .box_node(id)
                        .and_then(|b| self.styled.style(b.style))
                        .ok_or(Error::Invalid)?;
                    m.edge(id, edge, style);
                    continue;
                }
                // Out of flow: it takes no room in its line (§5,
                // "Positioning").
                Some(Event::Absolute(_)) => continue,
                // A float: no wrap opportunity, as laid; its own least a
                // piece of its own, and its widest beside its line's
                // and the space before it, which the line's pen holds
                // when it is placed (DESIGN.md §5, "Floats").
                Some(Event::Float(id)) => {
                    let b = *self.styled.box_node(id).ok_or(Error::Invalid)?;
                    let (least, most) = self.block_intrinsic(id, b, None, depth + 1)?;
                    m.min = m.min.max(whole(least));
                    m.line = m.line.saturating_add(m.pending).saturating_add(most);
                    m.pending = 0;
                    continue;
                }
                // An inline-block: whole, its own widths with its edges,
                // an inline table's its table's, a wrap opportunity each
                // side where its parent wraps (DESIGN.md §5,
                // "Inline-blocks").
                Some(Event::Atomic(id)) => {
                    let b = *self.styled.box_node(id).ok_or(Error::Invalid)?;
                    let parent = b.parent.and_then(|p| self.styled.box_node(p));
                    let style = parent
                        .and_then(|p| self.styled.style(p.style))
                        .ok_or(Error::Invalid)?;
                    let role = self.role(&b)?;
                    let (least, most) = self.block_intrinsic(id, b, role, depth + 1)?;
                    let soft = white_space(style).2;
                    let edge = m.breaks.atomic(soft, style);
                    m.note(&edge);
                    m.item(id, Item::solid(soft), least, most);
                    m.last_space = false;
                    in_word = false;
                    m.previous_cr = false;
                    continue;
                }
                _ => return Err(Error::Invalid),
            };
            let b = *self.styled.box_node(id).ok_or(Error::Invalid)?;
            let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
            match b.kind {
                BoxKind::Text | BoxKind::Generated => {
                    let text = if b.kind == BoxKind::Text {
                        self.styled.document().node(b.node).and_then(|n| n.text())
                    } else {
                        self.styled.generated_text(id).map(|(_, text)| text)
                    }
                    .ok_or(Error::Invalid)?;
                    let (preserve, newline, soft) = white_space(style);
                    let spacing = letter_spacing(style);
                    let mode = keyword(style, Property::TextTransform);
                    let policy = crate::breaks::Policy::new(style);
                    let mut source = text.chars();
                    while let Some(scalar) = source.next() {
                        self.counters.step(1)?;
                        if m.previous_cr && scalar == '\n' && newline {
                            m.previous_cr = false;
                            continue;
                        }
                        m.previous_cr = scalar == '\r' && newline;
                        if crate::breaks::mandatory(scalar)
                            || newline && matches!(scalar, '\n' | '\r')
                        {
                            m.hard_break();
                            in_word = false;
                            m.previous_cr = scalar == '\r';
                            continue;
                        }
                        let ascii_space = matches!(scalar, ' ' | '\t' | '\n' | '\r' | '\x0c');
                        if !preserve && ascii_space && m.last_space {
                            continue;
                        }
                        m.last_space = !preserve && ascii_space;
                        let (shown, _) = shown(scalar, preserve);
                        let rule =
                            Item::text(matches!(shown, ' ' | '\t'), preserve, soft, m.depth > 0);
                        let boundary = m.breaks.text(shown, source.as_str(), policy, rule, || {
                            advance(self.metrics, style, '-', spacing)
                        });
                        m.note(&boundary);
                        let glyphs = transformed(mode, shown, &mut in_word);
                        if shown == '\t' {
                            let interval = match stops {
                                Some(interval) => interval,
                                None => {
                                    let block = self.styled.style(strut).ok_or(Error::Invalid)?;
                                    let interval =
                                        tab_interval(self.metrics, block, letter_spacing(block))?;
                                    stops = Some(interval);
                                    interval
                                }
                            };
                            // A break resets the word's pen before this tab.
                            let tab = |pen: i64, gap| {
                                tab_advance(
                                    pen.saturating_add(gap)
                                        .saturating_add(m.indent)
                                        .saturating_add(m.leading),
                                    interval,
                                )
                            };
                            let least = tab(m.word, m.word_pending);
                            let most = tab(m.line, m.pending);
                            m.item(id, rule, least, most);
                        } else if shown == ' ' {
                            let width = advance(self.metrics, style, ' ', spacing);
                            m.item(id, rule, width, width);
                        } else if boundary.control {
                            // A control consumes the same opening as ink,
                            // but preceding spaces hang unless we draw a dash.
                            m.after_break = false;
                            m.last_attached = Some(id);
                            let opening = m.opening();
                            m.word = m.word.saturating_add(opening);
                            m.line = m.line.saturating_add(opening);
                        } else {
                            for (i, glyph) in glyphs.enumerate() {
                                if i != 0 {
                                    self.counters.step(1)?;
                                }
                                let width = advance(self.metrics, style, glyph, spacing);
                                m.item(id, rule, width, width);
                            }
                        }
                    }
                }
                BoxKind::Opportunity => {
                    self.counters.step(1)?;
                    let soft = white_space(style).2;
                    m.breaks.hint(soft);
                    if soft {
                        m.previous_cr = false;
                    }
                }
                BoxKind::Break => {
                    self.counters.step(1)?;
                    m.hard_break();
                    in_word = false;
                }
                BoxKind::Image => {
                    self.counters.step(MEASURE_BOX)?;
                    let margin = edges(
                        style,
                        [
                            Property::MarginTop,
                            Property::MarginRight,
                            Property::MarginBottom,
                            Property::MarginLeft,
                        ],
                        0.0,
                        false,
                    );
                    let (least, most) = self.image_intrinsic(&b)?;
                    let around = up(margin.horizontal());
                    let soft = white_space(style).2;
                    let edge = m.breaks.atomic(soft, style);
                    m.note(&edge);
                    m.item(
                        id,
                        Item::solid(soft),
                        if soft { least } else { most } + around,
                        most + around,
                    );
                    m.last_space = false;
                    in_word = false;
                    m.previous_cr = false;
                }
                _ => return Err(Error::Invalid),
            }
        }
        m.hard_break();
        Ok((m.min.max(0), m.max.max(m.min).max(0)))
    }
}
