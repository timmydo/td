//! Scalar wrapping with DOM-byte provenance. No retained glyph array.
use crate::block::float::{units, Floats, Item, Kind, View};
use crate::block::BoxGeometry;
use crate::list::{MarkerFragment, MarkerKind};
use crate::{
    cancelled, keyword, BoxId, Error, Limits, StyleId, StyledDocument, CANCEL_INTERVAL,
    MAX_COORDINATE,
};
use core::mem::size_of;
use core::ops::{ControlFlow, Range};
use core::sync::atomic::AtomicBool;
use td_alloc::{Budget, BudgetVec};
use td_css::values::Length;
use td_css::{ComputedStyle, ComputedValue, Property};
use td_html::document::NodeId;
use td_math::f64::{floor, round};

#[path = "edges.rs"]
pub(crate) mod edges;
pub use edges::InlineBox;
use edges::{Decorated, Shift, Span};

pub const UNIT: u32 = 64;
/// Where white space is preserved, a tab advances to the next multiple of
/// this many spaces' advance from the line's start (CSS tab-size: 8).
pub const TAB_SPACES: i64 = 8;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontLine {
    pub height: u32,
    pub baseline: u32,
}
/// Units are 1/64 CSS px. Providers own and bound their caches.
pub trait FontMetrics {
    fn advance(&mut self, style: &ComputedStyle, scalar: char) -> u32;
    fn line(&mut self, style: &ComputedStyle) -> FontLine;
}
#[derive(Clone, Debug)]
pub struct TextRun {
    pub node: NodeId,
    pub range: Range<usize>,
    pub style: StyleId,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayText {
    Source,
    Space,
    Replacement,
}
#[derive(Clone, Debug, PartialEq)]
pub struct TextFragment {
    /// Its text node; for a generated fragment, the pseudo-element's
    /// originating element.
    pub node: NodeId,
    /// Its bytes in its text node, or, generated, in the styled
    /// document's generated text (`StyledDocument::fragment_text`).
    pub range: Range<usize>,
    pub style: StyleId,
    pub display: DisplayText,
    /// Whether this fragment starts within a word, for capitalization.
    pub in_word: bool,
    // Keep the 48-byte fragment even with hanging spaces at both ends.
    edges: u8,
    pub x: f64,
    pub width: f64,
    /// A `::before` or `::after`'s text, no DOM text's (DESIGN.md,
    /// "Generated content").
    pub generated: bool,
}
const HYPHEN: u8 = 1;
const HANG_START: u8 = 2;
const HANG_END: u8 = 4;
/// A replaced element's box in its line, or, `atomic`, an inline-block's
/// border box: a placeholder holding its place, which draws nothing, its
/// box and lines laid apart (DESIGN.md §5, "Inline-blocks").
#[derive(Clone, Debug, PartialEq)]
pub struct ReplacedFragment {
    pub node: NodeId,
    pub style: StyleId,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub atomic: bool,
}
/// A single fragment lives in its line; longer runs own budgeted storage.
/// `M` rides in the storage's own tag word (a line's `LineTag`), so it
/// costs no bytes there.
pub struct Fragments<T, M = ()>(FragmentStorage<T, M>);
#[derive(Debug)]
enum FragmentStorage<T, M> {
    One(Option<T>, M),
    Many(BudgetVec<T>, M),
    Decorated(BudgetVec<Decorated<T>>, M),
}
impl<T, M: Copy> Fragments<T, M> {
    fn with(meta: M) -> Self {
        Self(FragmentStorage::One(None, meta))
    }
    fn meta(&self) -> M {
        *self.0.tag()
    }
    fn add(&mut self, value: T, memory: &Budget, counters: &mut Counters) -> Result<(), Error> {
        match &mut self.0 {
            FragmentStorage::One(first, _) if first.is_none() => *first = Some(value),
            FragmentStorage::One(first, meta) => {
                let mut values = BudgetVec::new(memory)?;
                // Reserve both before moving the first fragment out.
                counters.charge(
                    2usize
                        .checked_mul(size_of::<T>())
                        .and_then(|n| n.checked_mul(2))
                        .and_then(|n| n.checked_add(32))
                        .ok_or(Error::Limit("MAX_PAGE_BYTES"))?,
                )?;
                BudgetVec::try_reserve_exact(&mut values, 2)?;
                values.try_push(first.take().ok_or(Error::Invalid)?)?;
                values.try_push(value)?;
                self.0 = FragmentStorage::Many(values, *meta);
            }
            FragmentStorage::Decorated(d, _) => {
                let values = &mut d.first_mut().ok_or(Error::Invalid)?.values;
                counters.admit_growth(values)?;
                values.try_push(value)?;
            }
            FragmentStorage::Many(values, _) => {
                counters.admit_growth(values)?;
                values.try_push(value)?;
            }
        }
        Ok(())
    }
}
impl<T, M> core::ops::Deref for Fragments<T, M> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        match &self.0 {
            FragmentStorage::One(value, _) => value.as_slice(),
            FragmentStorage::Many(values, _) => values,
            FragmentStorage::Decorated(d, _) => d.first().map_or(&[], |s| s.values.as_slice()),
        }
    }
}
impl<T, M> core::ops::DerefMut for Fragments<T, M> {
    fn deref_mut(&mut self) -> &mut [T] {
        match &mut self.0 {
            FragmentStorage::One(value, _) => value.as_mut_slice(),
            FragmentStorage::Many(values, _) => values,
            FragmentStorage::Decorated(d, _) => d.first_mut().map_or(&mut [], |s| &mut *s.values),
        }
    }
}
impl<T: core::fmt::Debug, M: core::fmt::Debug> core::fmt::Debug for Fragments<T, M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Fragments")
            .field("items", &&**self)
            .field("tag", self.0.tag())
            .finish()
    }
}
impl<T, M> FragmentStorage<T, M> {
    fn tag(&self) -> &M {
        match self {
            Self::One(_, meta) | Self::Many(_, meta) | Self::Decorated(_, meta) => meta,
        }
    }
}
impl<T: PartialEq, M: PartialEq> PartialEq for Fragments<T, M> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
            && self.0.tag() == other.0.tag()
            && self
                .decoration()
                .map(|d| (d.boxes.as_slice(), d.rises.as_slice()))
                == other
                    .decoration()
                    .map(|d| (d.boxes.as_slice(), d.rises.as_slice()))
    }
}
impl<'a, T, M> IntoIterator for &'a Fragments<T, M> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a, T, M> IntoIterator for &'a mut Fragments<T, M> {
    type Item = &'a mut T;
    type IntoIter = core::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
#[derive(Debug, PartialEq)]
pub struct Line {
    pub y: f64,
    pub height: f64,
    pub baseline: f64,
    /// Content advance; negative replaced-element margins can make it signed.
    pub width: f64,
    pub fragments: Fragments<TextFragment>,
    /// Its replaced fragments, and its block and end (`Line::block`,
    /// `Line::end`) in their storage's tag word.
    pub replaced: Fragments<ReplacedFragment, LineTag>,
}
impl Line {
    /// The block container whose inline content laid it: a table cell's
    /// lines name the cell, an anonymous cell's the box holding its run.
    /// Every `block::layout` line names one (td-css blockifies the root);
    /// `wrap_text`'s lines name none.
    pub fn block(&self) -> Option<BoxId> {
        self.replaced.meta().block()
    }
    /// How it ended; within a whole layout, a paragraph's last line ends
    /// `Newline`, `Break` or `End` (DESIGN.md §4, "Line ends").
    pub fn end(&self) -> LineEnd {
        self.replaced.meta().end()
    }
}
/// How a line ended (DESIGN.md §4, "Line ends").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LineEnd {
    /// Wrapped where a break may fall: at a space, laid, trimmed or
    /// dropped past a cut, or at an image's or inside marker's edge. The
    /// source between the two lines, which may hold no space, is what a
    /// copy puts there.
    Wrap,
    /// Wrapped between two scalars of a word with nothing between them:
    /// the next line's text continues it.
    Split,
    /// A preserved newline in the text, CR LF or CR as one.
    Newline,
    /// A `br`.
    Break,
    /// The inline content ended: its block's end, or a block box in it.
    End,
}
/// A line's block and end, packed into four bytes: the end in the low
/// four bits, the block's index plus one (0 for none) above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineTag(u32);
// Every box's index fits the tag's 28 bits.
const _: () = assert!(crate::MAX_BOXES < 1 << 28);
impl LineTag {
    fn new(block: Option<BoxId>, end: LineEnd) -> Result<Self, Error> {
        let index = match block {
            Some(id) => u32::try_from(id.index())
                .ok()
                .and_then(|n| n.checked_add(1))
                .filter(|n| *n < 1 << 28)
                .ok_or(Error::Invalid)?,
            None => 0,
        };
        Ok(Self((index << 4) | u32::from(end as u8)))
    }
    fn block(self) -> Option<BoxId> {
        (self.0 >> 4).checked_sub(1).map(|n| BoxId(n as usize))
    }
    fn end(self) -> LineEnd {
        match self.0 & 15 {
            0 => LineEnd::Wrap,
            1 => LineEnd::Split,
            2 => LineEnd::Newline,
            3 => LineEnd::Break,
            _ => LineEnd::End,
        }
    }
}
pub struct WrappedText {
    pub lines: BudgetVec<Line>,
    /// The styled document's tree and styled charges and these lines'.
    pub page_bytes: usize,
    pub work: usize,
    pub cuts: Cuts,
}
/// Lines that do not wrap, cut at Limits::line_scalars: what follows a
/// cut, to its line's end, is not laid and has no fragment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cuts {
    /// Lines cut, counted whether emitted or not.
    pub lines: usize,
    /// The first item, scalar or replaced element, the first cut line
    /// dropped at the bound. Scalars before it can lack fragments too,
    /// as trailing spaces do.
    pub first: Option<Cut>,
}
/// A text node and a byte offset in it, or a replaced element and 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cut {
    pub node: NodeId,
    pub offset: usize,
}
/// One scalar of a laid text fragment, replayed through the metrics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replayed {
    /// Its bytes in the fragment's text node.
    pub range: Range<usize>,
    /// As shown: ' ' for a collapsed space, U+FFFD for a replaced scalar,
    /// '\t' for a preserved tab, which draws nothing.
    pub shown: char,
    /// From the fragment's x, in 1/64 CSS px.
    pub pen: i64,
    pub advance: i64,
}
#[derive(Clone)]
pub(crate) struct Pending {
    node: NodeId,
    style: StyleId,
    display: DisplayText,
    pen: i64,
    advance: i64,
    leading: i64,
    trailing: i64,
    anchor: edges::Anchor,
    above: i64,
    below: i64,
    rule: edges::Item,
    content: Content,
    /// DOM text, or generated text with `range` in the generated text.
    source: Source,
}
impl Pending {
    fn solid(&self) -> bool {
        !self.hangs() && !matches!(self.content, Content::Text { control: true, .. })
    }
}
/// Where a pending item's bytes are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Dom,
    Generated,
    /// A generated text box's first scalar: no fragment before it takes
    /// it, as the box before it, its range adjoining, is another.
    Starts,
}
impl Source {
    fn generated(self) -> bool {
        self != Self::Dom
    }
}
#[derive(Clone, Copy)]
struct Dash {
    width: i64,
    optional: bool,
}

#[derive(Default)]
struct Choices {
    wrap_at: Option<usize>,
    // Move the word and kept spaces together before trying inside the run.
    kept_at: Option<usize>,
    can_split: bool,
    // A control can carry a side through spaces which still hang.
    hanging: edges::Hanging,
    // A later nowrap run or cluster can rule out splitting at overflow.
    emergency_at: Option<usize>,
    // Width required for any deferred dash beside a float.
    deferred: Option<i64>,
}
impl Choices {
    fn remember(&mut self, at: usize, item: &Pending) {
        let content = item.content;
        // A moved blank brings both its space and the sides that closed it.
        if item.hangs() || matches!(item.rule, edges::Item::Blank) {
            self.hanging
                .hold_space(item.advance - item.leading - item.trailing);
        }
        if item.solid() {
            self.hanging.settle(item.rule);
        }
        if self.can_split
            && matches!(
                content,
                Content::Text {
                    emergency: true,
                    ..
                }
            )
        {
            self.emergency_at = Some(at);
        }
        self.can_split |= !matches!(content, Content::Text { control: true, .. });
    }
    fn ordinary(&self) -> Option<usize> {
        self.wrap_at.or(self.kept_at)
    }
    fn choose(&mut self, at: usize) {
        self.kept_at = None;
        self.wrap_at = Some(at);
        self.deferred = None;
    }
    fn recheck_dash(&mut self, at: usize, p: &Pending, room: u32, beside: bool) {
        if let Content::Text {
            hyphen: Some(dash), ..
        } = p.content
        {
            self.dash(at + 1, p.pen + p.advance, dash, room, beside);
        }
    }
    fn dash(&mut self, at: usize, pen: i64, dash: Dash, room: u32, beside: bool) {
        // Moving a tail can leave its first hyphen without a prefix.
        if !self.can_split {
            return;
        }
        let end = pen + dash.width;
        if (end + 32).div_euclid(64) <= i64::from(room) || (self.ordinary().is_none() && !beside) {
            self.choose(at);
        } else if self.ordinary().is_none() && beside {
            self.deferred = Some(self.deferred.map_or(end, |n| n.min(end)));
        }
    }
}

/// A source scalar or an atomic item. Keep case metadata in the space
/// occupied by an inline-block's geometry when laying one of those.
#[derive(Clone, Copy)]
enum Content {
    Empty,
    Text {
        start: usize,
        bytes: u8,
        rise: i64,
        tab: bool,
        in_word: bool,
        glyphs: u8,
        control: bool,
        emergency: bool,
        hyphen: Option<Dash>,
    },
    /// Its width, height and left margin, and how far its border box
    /// rises above the baseline.
    Image(f64, f64, f64, f64),
    Marker(MarkerKind, i32),
    /// An inline-block's item index and border box relative to its margin box.
    Apart(u32, [f64; 4]),
}
impl Content {
    fn start(self) -> usize {
        match self {
            Self::Text { start, .. } => start,
            _ => 0,
        }
    }
    fn tab(self) -> bool {
        matches!(self, Self::Text { tab: true, .. })
    }

    fn atomic(self) -> bool {
        !matches!(self, Self::Text { .. })
    }
}
/// A list item's marker, measured: its item, style, text and line metrics,
/// all in 1/64 CSS px.
#[derive(Clone, Copy)]
pub(crate) struct Marker {
    pub item: NodeId,
    pub style: StyleId,
    pub kind: MarkerKind,
    pub ordinal: i32,
    pub advance: i64,
    pub above: i64,
    pub below: i64,
    /// Its text's scalars, the work measuring it costs.
    pub scalars: usize,
}
impl Marker {
    /// Measures `kind`'s text for `ordinal` in the item's style, a work
    /// unit a scalar (at most MAX_MARKER_BYTES); `known` is the style's
    /// line metrics when already measured.
    pub fn new(
        styled: &StyledDocument<'_>,
        metrics: &mut impl FontMetrics,
        (item, style): (NodeId, StyleId),
        (kind, ordinal): (MarkerKind, i32),
        known: Option<(i64, i64)>,
        counters: &mut Counters,
    ) -> Result<Self, Error> {
        let computed = styled.style(style).ok_or(Error::Invalid)?;
        let spacing = letter_spacing(computed);
        let text = kind.text(ordinal);
        let mut width: i64 = 0;
        let mut scalars = 0;
        for scalar in text.as_str().chars() {
            counters.step(1)?;
            scalars += 1;
            width = width
                .checked_add(advance(metrics, computed, scalar, spacing))
                .ok_or(Error::Invalid)?;
        }
        if !coordinate(width as f64 / 64.0) {
            return Err(Error::Limit("MAX_COORDINATE"));
        }
        let (above, below) = match known {
            Some(known) => known,
            None => vertical(metrics, computed)?,
        };
        Ok(Self {
            item,
            style,
            kind,
            ordinal,
            advance: width,
            above,
            below,
            scalars,
        })
    }
    /// Placed with its end at `end` and its baseline at `baseline`.
    pub fn fragment(&self, end: f64, baseline: f64, inside: bool) -> MarkerFragment {
        let width = self.advance as f64 / 64.0;
        MarkerFragment {
            item: self.item,
            ordinal: self.ordinal,
            kind: self.kind,
            inside,
            style: self.style,
            line: None,
            x: end - width,
            y: baseline - self.above as f64 / 64.0,
            width,
            height: (self.above + self.below).max(0) as f64 / 64.0,
            baseline,
        }
    }
}
pub(crate) struct Counters<'c> {
    pub bytes: usize,
    pub work: usize,
    pub lines: usize,
    pub fragments: usize,
    pub cuts: Cuts,
    /// All-space line starts dropped before a word that moved (§4): a
    /// wider line could keep each, with its word, as a line of its own.
    pub indents: usize,
    pub limits: Limits<'static>,
    cancel: Option<&'c AtomicBool>,
    next_check: usize,
}
impl<'c> Counters<'c> {
    pub fn new(styled: &StyledDocument<'_>, cancel: Option<&'c AtomicBool>) -> Self {
        Self {
            bytes: styled.charges().held(),
            work: 0,
            lines: 0,
            fragments: 0,
            cuts: Cuts::default(),
            indents: 0,
            limits: styled.limits(),
            cancel,
            next_check: 0,
        }
    }
    /// Every visit ticks here, so the flag is read once per CANCEL_INTERVAL
    /// units and at the first.
    pub fn step(&mut self, count: usize) -> Result<(), Error> {
        self.work = self
            .work
            .checked_add(count)
            .filter(|n| *n <= self.limits.work)
            .ok_or(Error::Limit("MAX_LAYOUT_WORK"))?;
        if self.work >= self.next_check {
            self.next_check = self.work.saturating_add(CANCEL_INTERVAL);
            if cancelled(self.cancel) {
                return Err(Error::Cancelled);
            }
        }
        Ok(())
    }
    pub fn admit_growth<T>(&mut self, values: &mut BudgetVec<T>) -> Result<(), Error> {
        if values.len() == values.capacity() {
            let capacity = values
                .capacity()
                .checked_mul(2)
                .map(|n| n.max(1))
                .ok_or(Error::Limit("MAX_PAGE_BYTES"))?;
            let added = capacity - values.capacity();
            let charge = added
                .checked_mul(size_of::<T>())
                .and_then(|n| n.checked_mul(2))
                .and_then(|n| n.checked_add(32))
                .ok_or(Error::Limit("MAX_PAGE_BYTES"))?;
            self.charge(charge)?;
            BudgetVec::try_reserve_exact(values, capacity - values.len())?;
        }
        Ok(())
    }
    pub fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|n| *n <= self.limits.bytes)
            .ok_or(Error::Limit("MAX_PAGE_BYTES"))?;
        Ok(())
    }
}
pub(crate) struct LineBounds {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub advance: f64,
    /// The line box's own top, height and baseline from its top.
    pub y: f64,
    pub height: f64,
    pub baseline: f64,
    /// The byte its first item starts at, if it has one.
    pub start: Option<usize>,
    /// Its inset from its block's content edge and its room, where floats
    /// may shorten it (DESIGN.md §5, "Floats"); None where none can.
    pub band: Option<(f64, f64)>,
}
pub(crate) trait LineSink {
    /// Every line, retained or not: where it starts, in flow, before any
    /// relative offset, as items laid apart are placed.
    fn measure(&mut self, _bounds: LineBounds, _counters: &mut Counters) -> Result<f64, Error> {
        Ok(0.0)
    }
    fn wants(&self, y: f64, height: f64) -> bool;
    /// A retained line, with the inside marker it starts with, if any,
    /// and its band, as `LineBounds::band`.
    fn line(
        &mut self,
        line: Line,
        marker: Option<MarkerFragment>,
        band: Option<(f64, f64)>,
        counters: &mut Counters,
    ) -> Result<(), Error>;
}
struct AllLines(BudgetVec<Line>);
impl LineSink for AllLines {
    fn wants(&self, _: f64, _: f64) -> bool {
        true
    }
    fn line(
        &mut self,
        line: Line,
        _: Option<MarkerFragment>,
        _: Option<(f64, f64)>,
        counters: &mut Counters,
    ) -> Result<(), Error> {
        counters.admit_growth(&mut self.0)?;
        self.0.try_push(line)?;
        Ok(())
    }
}
/// A finite run list is one inline sequence, with no implicit breaks at runs.
pub fn wrap_text(
    styled: &StyledDocument<'_>,
    metrics: &mut impl FontMetrics,
    runs: &[TextRun],
    width: u32,
    strut: StyleId,
) -> Result<WrappedText, Error> {
    wrap_text_with_budget(styled, metrics, runs, width, strut, styled.budget())
}
pub fn wrap_text_with_budget(
    styled: &StyledDocument<'_>,
    metrics: &mut impl FontMetrics,
    runs: &[TextRun],
    width: u32,
    strut: StyleId,
    memory: &Budget,
) -> Result<WrappedText, Error> {
    let mut counters = Counters::new(styled, None);
    counters.step(runs.len())?;
    let mut sink = AllLines(BudgetVec::new(memory)?);
    let mut pending = BudgetVec::new(memory)?;
    let mut flow = Flow::new(styled, metrics, width, strut, 0.0, memory, &mut pending)?
        .indent(f64::from(width))?;
    for run in runs {
        flow.text(run, &mut counters, &mut sink)?;
    }
    flow.finish(&mut counters, &mut sink)?;
    Ok(WrappedText {
        lines: sink.0,
        page_bytes: counters.bytes,
        work: counters.work,
        cuts: counters.cuts,
    })
}
pub(crate) struct ImageRun {
    pub node: NodeId,
    pub style: StyleId,
    pub parent: StyleId,
    pub width: f64,
    pub height: f64,
    pub margin: [f64; 4],
    /// Its baseline below its border box's top, in CSS px, when it has
    /// one of its own (`IntrinsicSizes::baseline`); else its bottom
    /// margin edge sits on the line's.
    pub baseline: Option<f64>,
}
pub(crate) struct Flow<'s, 'd, 'm, M> {
    styled: &'s StyledDocument<'d>,
    memory: &'s Budget,
    metrics: &'m mut M,
    width: u32,
    spans: Option<BudgetVec<Span>>,
    shift: Shift,
    leading: i64,
    pending: &'m mut BudgetVec<Pending>,
    pen: i64,
    indent: i64,
    in_word: bool,
    choices: Choices,
    breaks: crate::breaks::Wrapping,
    last_space: bool,
    after_newline: bool,
    previous_cr: bool,
    /// The first place this line dropped at Limits::line_scalars, and
    /// whether it dropped more than spaces, which counts the line cut.
    cut: Option<Cut>,
    cut_counted: bool,
    /// While cut: a wrap opportunity was dropped since the last non-space.
    cut_opportunity: bool,
    /// While cut: the last item dropped was a space, wrapping or not.
    cut_space: bool,
    /// The block's style, whose space sets the tab interval, found once.
    strut: StyleId,
    /// The block its lines name.
    block: Option<BoxId>,
    stops: Option<i64>,
    above: i64,
    below: i64,
    pub y: f64,
    /// Its last line's baseline, in flow.
    pub baseline: Option<f64>,
    /// An inline-block was met: lines emitted place those they hold.
    apart: bool,
    /// The floats of its formatting context and its block's content edges,
    /// where any may float beside its lines (DESIGN.md §5, "Floats").
    area: Option<Area<'m>>,
    /// The items laid apart that it places, where it holds any: indices
    /// met in it are into these.
    items: Option<&'m mut BudgetVec<Item>>,
    /// The boxes laid so far, an inline-block's last its own, and its
    /// block's relative offset, which they were laid with.
    laid: &'m [BoxGeometry],
    offset: (f64, f64),
    /// The line's inset and room among those floats, and the nearest bottom
    /// of those beside it.
    inset: f64,
    room: f64,
    beside: Option<f64>,
    /// Floats met that wait for the next line's top: their items.
    waiting: Option<BudgetVec<usize>>,
    /// Lines emitted, and the floats met after pending items, with how
    /// many came before them: each goes after the line those items are
    /// laid on, or before the next where they are dropped.
    emitted: usize,
    unsettled: Option<BudgetVec<(usize, usize)>>,
}
struct Area<'m> {
    floats: &'m mut Floats,
    edges: (f64, f64),
}
impl<'s, 'd, 'm, M: FontMetrics> Flow<'s, 'd, 'm, M> {
    pub fn new(
        styled: &'s StyledDocument<'d>,
        metrics: &'m mut M,
        width: u32,
        strut: StyleId,
        y: f64,
        memory: &'s Budget,
        pending: &'m mut BudgetVec<Pending>,
    ) -> Result<Self, Error> {
        if f64::from(width) > MAX_COORDINATE || !coordinate(y) {
            return Err(Error::Invalid);
        }
        pending.clear();
        let style = styled.style(strut).ok_or(Error::Invalid)?;
        let (above, below) = vertical(metrics, style)?;
        Ok(Self {
            styled,
            memory,
            metrics,
            width,
            pending,
            spans: None,
            shift: Shift::default(),
            leading: 0,
            pen: 0,
            indent: 0,
            in_word: false,
            choices: Choices::default(),
            breaks: Default::default(),
            last_space: true,
            after_newline: false,
            previous_cr: false,
            cut: None,
            cut_counted: false,
            cut_opportunity: false,
            cut_space: false,
            strut,
            block: None,
            stops: None,
            above,
            below,
            y,
            baseline: None,
            apart: false,
            area: None,
            items: None,
            laid: &[],
            offset: (0.0, 0.0),
            inset: 0.0,
            room: f64::from(width),
            beside: None,
            waiting: None,
            emitted: 0,
            unsettled: None,
        })
    }
    /// Set only on the first inline sequence of a block. Its own
    /// content width is the basis even when a float shortens a line.
    pub fn indent(mut self, basis: f64) -> Result<Self, Error> {
        let style = self.styled.style(self.strut).ok_or(Error::Invalid)?;
        let px = crate::block::length(style, Property::TextIndent, Some(basis)).unwrap_or(0.);
        self.indent = round(px * 64.) as i64;
        self.pen = self.indent;
        Ok(self)
    }

    fn start_pen(&self) -> i64 {
        if self.emitted == 0 {
            self.indent
        } else {
            0
        }
    }

    /// Its lines name `block`; without, none.
    pub fn naming(mut self, block: Option<BoxId>) -> Self {
        self.block = block;
        self
    }
    /// The items laid apart for it, which those met in it index, and the
    /// boxes laid, with its block's relative `offset`.
    #[cold]
    #[inline(never)]
    pub fn nesting(
        &mut self,
        items: &'m mut BudgetVec<Item>,
        laid: &'m [BoxGeometry],
        offset: (f64, f64),
    ) {
        self.items = Some(items);
        self.laid = laid;
        self.offset = offset;
    }
    /// Its lines take the room `floats` leave between the block's content
    /// edges, `edges`, and it places the floats met in it among the items
    /// `nesting` gives it.
    #[cold]
    #[inline(never)]
    pub fn beside(
        &mut self,
        floats: &'m mut Floats,
        edges: (f64, f64),
        counters: &mut Counters,
    ) -> Result<(), Error> {
        self.area = Some(Area { floats, edges });
        self.reband(counters)
    }
    /// The line at `y` takes the room the floats beside its block's line
    /// height leave: a taller line may overlap one below that.
    #[cold]
    #[inline(never)]
    fn reband(&mut self, counters: &mut Counters) -> Result<(), Error> {
        let strut = (self.above + self.below).max(0) as f64 / 64.0;
        let Some(area) = self.area.as_mut() else {
            return Ok(());
        };
        let band = area
            .floats
            .band(area.edges, self.y, strut, View::Lines, counters)?;
        self.inset = band.left - area.edges.0;
        self.room = band.room();
        self.beside = band.below;
        let width = floor(units(self.room) / 64.0);
        if !(0.0..=MAX_COORDINATE).contains(&width) || !coordinate(self.inset) {
            return Err(Error::Limit("MAX_COORDINATE"));
        }
        self.width = width as u32;
        Ok(())
    }
    /// A float met in the sequence after its `emitted` lines, laid as
    /// `items[index]`: placed on this line where it fits beside what the
    /// line holds and no earlier float waits, else at the next line's top
    /// (CSS 2.2 §9.5.1). Its lines go after the line holding what came
    /// before it.
    #[cold]
    #[inline(never)]
    pub fn float(&mut self, index: usize, counters: &mut Counters) -> Result<(), Error> {
        counters.step(1)?;
        let pen = self.pen as f64;
        let y = self.y;
        let empty = self.pending.is_empty();
        let queued = self.waiting.as_ref().is_some_and(|w| !w.is_empty());
        // An inside marker alone holds no place: the float comes first.
        let content = match self.pending.first() {
            Some(p) if matches!(p.content, Content::Marker(..)) => self.pending.len() > 1,
            first => first.is_some(),
        };
        if content {
            if self.unsettled.is_none() {
                self.unsettled = Some(BudgetVec::new(self.memory)?);
            }
            let unsettled = self.unsettled.as_mut().ok_or(Error::Invalid)?;
            counters.admit_growth(unsettled)?;
            unsettled.try_push((index, self.pending.len()))?;
        }
        let items = self.items.as_mut().ok_or(Error::Invalid)?;
        let item = items.get_mut(index).ok_or(Error::Invalid)?;
        item.anchor = self.emitted;
        let item = *item;
        let Kind::Float { side, clear } = item.kind else {
            return Err(Error::Invalid);
        };
        let area = self.area.as_mut().ok_or(Error::Invalid)?;
        let (x, top, room) = area.floats.place(
            (item.width, item.height),
            side,
            clear,
            area.edges,
            y,
            counters,
        )?;
        let fits = units(item.width.max(0.0)) + pen <= units(room);
        if !queued && (top > y || empty || fits) {
            return self.put(index, (x, top), counters);
        }
        if self.waiting.is_none() {
            self.waiting = Some(BudgetVec::new(self.memory)?);
        }
        let waiting = self.waiting.as_mut().ok_or(Error::Invalid)?;
        counters.admit_growth(waiting)?;
        waiting.try_push(index)?;
        Ok(())
    }
    /// An absolutely positioned box met in the sequence after its
    /// `emitted` lines, laid as `items[index]`: placed at once at its
    /// static position (CSS 2.2 §10.3.7, §10.6.4), the pen on this line
    /// from `x`, its block's content edge, before any text-align moves
    /// the line, and the line's top. Its lines go after the line holding
    /// what came before it, as a float's do.
    #[cold]
    #[inline(never)]
    pub fn absolute(&mut self, index: usize, x: f64, counters: &mut Counters) -> Result<(), Error> {
        counters.step(1)?;
        let content = match self.pending.first() {
            Some(p) if matches!(p.content, Content::Marker(..)) => self.pending.len() > 1,
            first => first.is_some(),
        };
        if content {
            if self.unsettled.is_none() {
                self.unsettled = Some(BudgetVec::new(self.memory)?);
            }
            let unsettled = self.unsettled.as_mut().ok_or(Error::Invalid)?;
            counters.admit_growth(unsettled)?;
            unsettled.try_push((index, self.pending.len()))?;
        }
        let at = (x + self.inset + self.pen as f64 / 64.0, self.y);
        let items = self.items.as_mut().ok_or(Error::Invalid)?;
        let item = items.get_mut(index).ok_or(Error::Invalid)?;
        item.anchor = self.emitted;
        item.place(at);
        Ok(())
    }
    /// `items[index]` placed at `at`, and the line's room again.
    fn put(&mut self, index: usize, at: (f64, f64), counters: &mut Counters) -> Result<(), Error> {
        let items = self.items.as_mut().ok_or(Error::Invalid)?;
        let item = items.get_mut(index).ok_or(Error::Invalid)?;
        item.place(at);
        let size = (item.width, item.height);
        let Kind::Float { side, .. } = item.kind else {
            return Err(Error::Invalid);
        };
        let area = self.area.as_mut().ok_or(Error::Invalid)?;
        area.floats.add(at, size, side, counters)?;
        self.reband(counters)
    }
    /// A line begins: the floats waiting for it placed from its top, and
    /// its room found.
    #[inline]
    fn next_line(&mut self, counters: &mut Counters) -> Result<(), Error> {
        if self.area.is_none() {
            return Ok(());
        }
        self.next_line_beside(counters)
    }
    #[cold]
    #[inline(never)]
    fn next_line_beside(&mut self, counters: &mut Counters) -> Result<(), Error> {
        if let Some(mut waiting) = self.waiting.take() {
            for &index in waiting.iter() {
                counters.step(1)?;
                let items = self.items.as_ref().ok_or(Error::Invalid)?;
                let item = *items.get(index).ok_or(Error::Invalid)?;
                let Kind::Float { side, clear } = item.kind else {
                    return Err(Error::Invalid);
                };
                let area = self.area.as_mut().ok_or(Error::Invalid)?;
                let (x, top, _) = area.floats.place(
                    (item.width, item.height),
                    side,
                    clear,
                    area.edges,
                    self.y,
                    counters,
                )?;
                self.put(index, (x, top), counters)?;
            }
            waiting.clear();
            self.waiting = Some(waiting);
        }
        self.reband(counters)
    }
    /// A line whose content so far, with an item `advance` wide, has no
    /// break and does not fit beside floats moves down past the nearest,
    /// until it fits or none shortens it (CSS 2.2 §9.5).
    #[cold]
    #[inline(never)]
    fn descend(&mut self, advance: i64, counters: &mut Counters) -> Result<(), Error> {
        if self.choices.ordinary().is_some() || !self.over(self.pen, advance) {
            return Ok(());
        }
        let target = self
            .choices
            .deferred
            .map_or(self.pen + advance, |n| n.min(self.pen + advance));
        while let Some(below) = self.beside {
            if !self.over(target, 0) {
                break;
            }
            counters.step(1)?;
            self.y = below;
            self.reband(counters)?;
        }
        // One charged pass after descending, not one per float.
        if self.choices.deferred.take().is_some() {
            counters.step(self.pending.len())?;
            for (at, p) in self.pending.iter().enumerate() {
                self.choices
                    .recheck_dash(at, p, self.width, self.beside.is_some());
            }
        }
        Ok(())
    }
    fn over(&self, pen: i64, advance: i64) -> bool {
        (pen + advance + 32).div_euclid(64) > i64::from(self.width)
    }
    pub fn text(
        &mut self,
        run: &TextRun,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        let text = self
            .styled
            .document()
            .node(run.node)
            .and_then(|n| n.text())
            .and_then(|s| s.get(run.range.start..run.range.end))
            .ok_or(Error::Invalid)?;
        self.scalars(text, run, false, counters, sink)
    }
    /// A pseudo-element's text, `run.range` its bytes in the styled
    /// document's generated text and `run.node` its originating element:
    /// laid as text is, its fragments generated (DESIGN.md, "Generated
    /// content"). A cut in it is placed at its element and 0.
    pub(crate) fn generated(
        &mut self,
        run: &TextRun,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        let text = self
            .styled
            .generated_slice(run.range.start..run.range.end)
            .ok_or(Error::Invalid)?;
        self.scalars(text, run, true, counters, sink)
    }
    /// `text`, the bytes of `run`, scalar by scalar.
    /// The count can include following text for LB15/LB25/LB28a
    /// lookahead across chunks. Consume only run.range.len() bytes.
    pub(super) fn scalars(
        &mut self,
        text: &str,
        run: &TextRun,
        generated: bool,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        let style = self.styled.style(run.style).ok_or(Error::Invalid)?;
        // A generated text box's first scalar starts a fragment of its own.
        let mut first = generated;
        let (preserve, newline, soft) = white_space(style);
        let (above, below) = vertical(self.metrics, style)?;
        let spacing = letter_spacing(style);
        let mode = keyword(style, Property::TextTransform);
        let policy = crate::breaks::Policy::new(style);
        let mut source = text.char_indices();
        while let Some((at, scalar)) = source.next() {
            if at >= run.range.len() {
                break;
            }
            counters.step(1)?;
            if self.previous_cr && scalar == '\n' && newline {
                self.previous_cr = false;
                continue;
            }
            self.previous_cr = scalar == '\r' && newline;
            if crate::breaks::mandatory(scalar) || newline && matches!(scalar, '\n' | '\r') {
                self.hard_break(run.style, LineEnd::Newline, counters, sink)?;
                self.previous_cr = scalar == '\r';
                continue;
            }
            let ascii_space = matches!(scalar, ' ' | '\t' | '\n' | '\r' | '\x0c');
            if !preserve && ascii_space && self.last_space {
                continue;
            }
            let (shown, display) = shown(scalar, preserve);
            self.last_space = !preserve && ascii_space;
            let rule = edges::Item::text(
                matches!(shown, ' ' | '\t'),
                preserve,
                soft,
                self.shift.decorated,
            );
            let offset = run.range.start + at;
            let in_word = self.in_word;
            let glyphs = transformed(mode, shown, &mut self.in_word);
            // A cut line drops it unmeasured; its work is charged above.
            if self.cut.is_some() && self.drops(rule) {
                let place = if generated { 0 } else { offset };
                self.drop_item(run.node, place, rule, counters)?;
                continue;
            }
            let boundary = self.breaks.text(shown, source.as_str(), policy, rule, || {
                advance(self.metrics, style, '-', spacing)
            });
            if boundary.ordinary
                && rule.keeps_space()
                && self.pending.last().is_some_and(|p| p.rule.keeps_space())
            {
                self.choices.kept_at = Some(self.pending.len());
            } else {
                self.note(&boundary);
            }
            let mut count = 1u8;
            let (advance, tab) = if shown == '\t' {
                // The interval: queue lays it from the pen it then has.
                (self.stops()?, true)
            } else {
                let mut width = 0i64;
                for (i, glyph) in glyphs.enumerate() {
                    if i != 0 {
                        counters.step(1)?;
                        count += 1;
                    }
                    width += advance(self.metrics, style, glyph, spacing);
                }
                (width, false)
            };
            let item = Pending {
                node: run.node,
                style: run.style,
                display,
                pen: 0,
                leading: 0,
                trailing: 0,
                anchor: self.shift.anchor,
                advance,
                above: above + self.shift.rise,
                below: below - self.shift.rise,
                rule,
                content: Content::Text {
                    tab,
                    rise: self.shift.rise,
                    start: offset,
                    bytes: scalar.len_utf8() as u8,
                    in_word,
                    glyphs: count,
                    control: boundary.control,
                    emergency: boundary.emergency,
                    hyphen: None,
                },
                source: match (generated, first) {
                    (false, _) => Source::Dom,
                    (true, true) => Source::Starts,
                    (true, false) => Source::Generated,
                },
            };
            self.queue(item, counters, sink)?;
            first = false;
        }
        Ok(())
    }
    pub fn image(
        &mut self,
        image: ImageRun,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        let ImageRun {
            node,
            parent,
            style,
            width,
            height,
            margin,
            baseline,
        } = image;
        counters.step(1)?;
        let [top, right, bottom, left] = margin;
        let advance = round((width + left + right) * 64.0) as i64;
        let computed = self.styled.style(style).ok_or(Error::Invalid)?;
        let soft = white_space(computed).2;
        let edge = self.breaks.atomic(soft, computed);
        self.note(&edge);
        // How far its border box's top rises above the line's baseline:
        // to its own baseline when it has one, else its whole height and
        // bottom margin, its bottom margin edge on the baseline.
        let rise = baseline.unwrap_or(height + bottom);
        let above = round((rise + top) * 64.0) as i64;
        // Signed, as an inline-block's: a negative bottom margin may take
        // it above the baseline, and the line is measured from it.
        let below = round((height + bottom - rise) * 64.0) as i64;
        let shift = self.align_atomic(style, parent, above, below)?;
        self.queue(
            Pending {
                node,
                style,
                display: DisplayText::Source,
                pen: 0,
                leading: 0,
                trailing: 0,
                anchor: shift.anchor,
                advance,
                above: above + shift.rise,
                below: below - shift.rise,
                rule: edges::Item::solid(soft),
                content: Content::Image(width, height, left, rise + shift.rise as f64 / 64.),
                source: Source::Dom,
            },
            counters,
            sink,
        )?;
        self.last_space = false;
        self.in_word = false;
        self.previous_cr = false;
        Ok(())
    }
    /// An inline-block (`node`, `style`), laid apart as `items[index]`: an
    /// item its margin box wide that nothing breaks, its baseline on the
    /// line's, with a wrap opportunity each side where its parent wraps,
    /// as an image has. A line cut, or holding `line_scalars`
    /// items, ends before it, since its box and lines were laid and must
    /// be placed (DESIGN.md §5, "Inline-blocks").
    #[cold]
    #[inline(never)]
    pub fn inline_block(
        &mut self,
        index: usize,
        (node, style, parent_id): (NodeId, StyleId, StyleId),
        parent: &ComputedStyle,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        counters.step(1)?;
        let items = self.items.as_ref().ok_or(Error::Invalid)?;
        let item = *items.get(index).ok_or(Error::Invalid)?;
        let Kind::Inline { baseline } = item.kind else {
            return Err(Error::Invalid);
        };
        // Its border box as drawn, its own relative offset with it, from
        // its margin box's top left: its box is the last it laid.
        let own = item
            .boxes()
            .1
            .checked_sub(1)
            .and_then(|at| self.laid.get(at))
            .filter(|g| g.node == node)
            .ok_or(Error::Invalid)?
            .border;
        let border = [
            own.x - item.laid.0 - self.offset.0,
            own.y - item.laid.1 - self.offset.1,
            own.width,
            own.height,
        ];
        let slot = u32::try_from(index).map_err(|_| Error::Invalid)?;
        self.apart = true;
        let advance = round(item.width * 64.0) as i64;
        // Neither cut nor full once restarted, `queue` lays it.
        let full = self.cut.is_some() || self.pending.len() >= counters.limits.line_scalars;
        let soft = white_space(parent).2;
        let edge = self.breaks.atomic(soft, parent);
        self.note(&edge);
        if full {
            self.finish_or_drop(counters, sink, LineEnd::Wrap)?;
        }
        let above = round(baseline * 64.0) as i64;
        let below = round((item.height - baseline) * 64.0) as i64;
        let shift = self.align_atomic(style, parent_id, above, below)?;
        self.queue(
            Pending {
                node,
                style,
                display: DisplayText::Source,
                pen: 0,
                leading: 0,
                trailing: 0,
                anchor: shift.anchor,
                advance,
                above: above + shift.rise,
                below: below - shift.rise,
                rule: edges::Item::solid(soft),
                content: Content::Apart(slot, border),
                source: Source::Dom,
            },
            counters,
            sink,
        )?;
        self.last_space = false;
        self.in_word = false;
        self.previous_cr = false;
        Ok(())
    }
    /// An inside marker, the first item of its item's first line: laid
    /// whole, a break opportunity after it where the item wraps, as after
    /// the space its text ends with, and collapsible spaces after it
    /// dropped as at a line's start.
    pub fn marker(
        &mut self,
        marker: &Marker,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        counters.step(1)?;
        let style = self.styled.style(marker.style).ok_or(Error::Invalid)?;
        let soft = white_space(style).2;
        self.queue(
            Pending {
                node: marker.item,
                style: marker.style,
                display: DisplayText::Source,
                pen: 0,
                leading: 0,
                trailing: 0,
                anchor: self.shift.anchor,
                advance: marker.advance,
                above: marker.above,
                below: marker.below,
                rule: edges::Item::solid(soft),
                content: Content::Marker(marker.kind, marker.ordinal),
                source: Source::Dom,
            },
            counters,
            sink,
        )?;
        self.breaks.atomic(soft, style);
        self.last_space = true;
        self.previous_cr = false;
        Ok(())
    }
    pub(crate) fn wbr(&mut self, style: StyleId, counters: &mut Counters) -> Result<(), Error> {
        counters.step(1)?;
        let soft = white_space(self.styled.style(style).ok_or(Error::Invalid)?).2;
        if soft {
            if self.cut.is_some() {
                self.cut_opportunity = true;
            } else {
                self.breaks.hint(soft);
            }
            self.previous_cr = false;
        }
        Ok(())
    }
    pub fn hard_break(
        &mut self,
        style: StyleId,
        end: LineEnd,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        let metrics = vertical(
            self.metrics,
            self.styled.style(style).ok_or(Error::Invalid)?,
        )?;
        self.emit(counters, sink, Some(metrics), end)?;
        self.restart();
        self.breaks = Default::default();
        self.last_space = true;
        self.after_newline = true;
        self.in_word = false;
        self.previous_cr = false;
        Ok(())
    }
    fn note(&mut self, decision: &crate::breaks::Decision) {
        if !decision.ordinary || !self.choices.can_split {
            return;
        }
        if let Some(width) = decision.hyphen {
            // Keep the opportunity on its item even when it does not
            // fit here. A break before the word can move it.
            let dash = Dash {
                width,
                optional: decision.optional_dash || decision.emergency,
            };
            if let Some(Content::Text { hyphen, .. }) =
                self.pending.last_mut().map(|p| &mut p.content)
            {
                *hyphen = Some(dash);
            }
            self.choices.dash(
                self.pending.len(),
                self.pen,
                dash,
                self.width,
                self.beside.is_some(),
            );
        } else {
            self.choices.choose(self.pending.len());
        }
    }
    fn queue(
        &mut self,
        mut item: Pending,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        let defer = item.hangs() && item.rule.soft() && self.shift.decorated;
        item.leading = if defer { 0 } else { self.leading };
        let advance = |pen| {
            item.leading
                + if item.content.tab() {
                    tab_advance(pen + item.leading, item.advance)
                } else {
                    item.advance
                }
        };
        let split = matches!(
            item.content,
            Content::Text {
                emergency: true,
                ..
            }
        );
        let needs_fit = item.solid() || item.leading > 0;
        let fit = |flow: &Self| {
            advance(flow.pen)
                - if item.solid() {
                    0
                } else {
                    flow.choices.hanging.width()
                }
        };
        if needs_fit && self.choices.ordinary().is_none() && self.beside.is_some() {
            self.descend(fit(self), counters)?;
        }
        while needs_fit && self.over(self.pen, fit(self)) && self.choices.can_split {
            // Each pass emits or drops a nonempty prefix.
            let (keep, end) = match self.choices.ordinary() {
                Some(keep) => (keep, LineEnd::Wrap),
                None if split => (self.pending.len(), self.soft_end(&item)),
                None => match self.choices.emergency_at {
                    Some(at) => (at, LineEnd::Split),
                    None => break,
                },
            };
            self.break_at(keep, end, counters, sink)?;
            if self.beside.is_some() {
                self.descend(fit(self), counters)?;
            }
        }
        if (self.cut.is_some() || self.pending.len() >= counters.limits.line_scalars)
            && !self.full(&item, counters, sink)?
        {
            return Ok(());
        }
        item.advance = advance(self.pen);
        if defer {
            if let Some(spans) = self.spans.as_mut() {
                edges::skip_space(spans, self.pending.len(), counters)?;
            }
        } else {
            self.leading = 0;
        }
        self.choices.remember(self.pending.len(), &item);
        item.pen = self.pen;
        self.pen = self.pen.checked_add(item.advance).ok_or(Error::Invalid)?;
        if !coordinate(self.pen as f64 / 64.0) {
            return Err(Error::Limit("MAX_COORDINATE"));
        }
        self.pending.try_push(item)?;
        self.after_newline = false;
        Ok(())
    }
    pub fn finish(
        &mut self,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        if !self.pending.is_empty() || self.after_newline {
            self.emit(counters, sink, None, LineEnd::End)?;
        }
        self.restart();
        self.after_newline = false;
        // Floats still waiting go below the last line.
        if self.waiting.as_ref().is_some_and(|w| !w.is_empty()) {
            self.next_line(counters)?;
        }
        Ok(())
    }
    /// At Limits::line_scalars, or past a cut: whether to lay `item`.
    #[cold]
    #[inline(never)]
    fn full(
        &mut self,
        item: &Pending,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<bool, Error> {
        let len = self.pending.len();
        if self.cut.is_none() {
            // A full line breaks at its last wrap opportunity, losing
            // nothing: before a non-space, or before a space past it.
            if let Some(keep) = self.choices.ordinary().filter(|k| (1..=len).contains(k)) {
                if keep < len || !item.hangs() {
                    self.break_at(keep, LineEnd::Wrap, counters, sink)?;
                    // Retaining controls in an indent may free no slot.
                    if self.pending.len() < len {
                        return Ok(true);
                    }
                }
            }
        }
        if !self.drops(item.rule) {
            // A wrap opportunity ends a cut line, or breaks a full one as a
            // word wider than the line is split.
            let end = self.soft_end(item);
            // A forced break must keep source controls even on a line
            // of their own. A text cut here keeps them too.
            self.finish_or_drop(counters, sink, end)?;
            // A leading control has no solid item on this new line.
            if !item.solid() {
                self.breaks = Default::default();
            }
            return Ok(true);
        }
        let place = if item.source.generated() {
            0
        } else {
            item.content.start()
        };
        self.drop_item(item.node, place, item.rule, counters)?;
        Ok(false)
    }
    /// Whether a full or cut line drops an item rather than ending there:
    /// a visible item ends it where it or a dropped gap can wrap.
    fn drops(&self, rule: edges::Item) -> bool {
        rule.hangs() || !self.opportunity(rule.soft())
    }
    /// A soft break before `next`, a non-space: inside a word unless it is
    /// atomic or a space, laid or dropped, comes before it. `emit_prefix`
    /// makes a Split that trims trailing spaces, or follows an atomic, a
    /// Wrap.
    fn soft_end(&self, next: &Pending) -> LineEnd {
        if next.content.atomic() || self.opportunity(false) || self.cut_space {
            LineEnd::Wrap
        } else {
            LineEnd::Split
        }
    }
    /// A break may come before the next item: it wraps itself, or a space
    /// before it, laid or dropped, does.
    fn opportunity(&self, soft: bool) -> bool {
        soft || if self.cut.is_some() {
            self.cut_opportunity
        } else {
            self.choices.wrap_at == Some(self.pending.len())
                || self.choices.kept_at == Some(self.pending.len())
        }
    }
    /// A cut counts once it discards an item that would not hang.
    fn drop_item(
        &mut self,
        node: NodeId,
        offset: usize,
        rule: edges::Item,
        counters: &mut Counters,
    ) -> Result<(), Error> {
        self.cut_opportunity =
            rule.hangs() && (self.breaks.pending() || self.opportunity(rule.soft()));
        // A cut ends at its next opportunity. Moving part of its
        // retained prefix would strand the dropped tail on another line.
        self.choices.emergency_at = None;
        self.breaks = Default::default();
        self.cut_space = rule.hangs();
        let place = self.cut.unwrap_or(Cut { node, offset });
        self.cut = Some(place);
        if !rule.hangs() && !self.cut_counted {
            self.cut_counted = true;
            counters.cuts.lines = counters.cuts.lines.checked_add(1).ok_or(Error::Invalid)?;
            counters.cuts.first = counters.cuts.first.or(Some(place));
        }
        Ok(())
    }
    /// Ends the line after `keep` pending items and moves the rest, the
    /// unbroken word's tail, to the next.
    #[inline(never)]
    fn break_at(
        &mut self,
        keep: usize,
        end: LineEnd,
        counters: &mut Counters,
        sink: &mut impl LineSink,
    ) -> Result<(), Error> {
        let kept_at = self.choices.kept_at;
        self.choices = Choices::default();
        let mut keep = keep.min(self.pending.len());
        let prefix = self.pending.get(..keep).ok_or(Error::Invalid)?;
        if prefix.iter().any(Pending::solid) {
            self.emit_prefix(counters, sink, None, keep, end)?;
        } else {
            // Drop the indent without losing any source controls in it.
            counters.indents = counters.indents.saturating_add(1);
            let from = prefix.iter().take_while(|p| p.hangs()).count();
            for p in self.pending.get_mut(from..keep).ok_or(Error::Invalid)? {
                if let Content::Text { control, tab, .. } = &mut p.content {
                    *control = true;
                    *tab = false;
                    p.advance = p.leading + p.trailing;
                }
            }
            keep = from;
            edges::settle(&mut self.spans, keep, counters)?;
        }
        self.choices.kept_at = kept_at.filter(|&at| at > keep).map(|at| at - keep);
        let remaining = self.pending.len() - keep;
        // Both positions are below the original length: keep <= len,
        // and at < len - keep. Move only the unbroken word's tail.
        for at in 0..remaining {
            self.pending.swap(at, keep + at);
        }
        self.pending.truncate(remaining);
        if self.unsettled.as_ref().is_some_and(|u| !u.is_empty()) {
            self.settle(keep);
        }
        counters.step(self.pending.len())?;
        // From the new line's start: a tab the tail holds (one laid where
        // its run does not wrap) meets its stop again.
        let mut pen = self.start_pen();
        for (at, p) in self.pending.iter_mut().enumerate() {
            p.pen = pen;
            if p.content.tab() {
                p.advance = p.leading
                    + tab_advance(pen + p.leading, self.stops.ok_or(Error::Invalid)?)
                    + p.trailing;
            }
            self.choices.remember(at, p);
            pen = pen.checked_add(p.advance).ok_or(Error::Invalid)?;
            self.choices
                .recheck_dash(at, p, self.width, self.beside.is_some());
        }
        self.pen = pen;
        Ok(())
    }
    /// The tab interval, from the block's space (CSS Text 3 §4.2).
    fn stops(&mut self) -> Result<i64, Error> {
        if let Some(stops) = self.stops {
            return Ok(stops);
        }
        let style = self.styled.style(self.strut).ok_or(Error::Invalid)?;
        let stops = tab_interval(self.metrics, style, letter_spacing(style))?;
        self.stops = Some(stops);
        Ok(stops)
    }
    /// The first `count` pending items leave, laid on the lines emitted
    /// or dropped: a float met after them goes after those lines, before
    /// the next; one met later counts what remains.
    #[cold]
    #[inline(never)]
    fn settle(&mut self, count: usize) {
        let (Some(unsettled), Some(items)) = (self.unsettled.as_mut(), self.items.as_mut()) else {
            return;
        };
        let mut at = 0;
        while let Some(entry) = unsettled.get_mut(at) {
            let (index, before) = *entry;
            if before > count {
                entry.1 = before - count;
                at += 1;
                continue;
            }
            if let Some(item) = items.get_mut(index) {
                item.anchor = self.emitted;
            }
            let last = unsettled.len() - 1;
            unsettled.swap(at, last);
            unsettled.pop();
        }
    }
    /// A new line: nothing pending, no break opportunity, no cut.
    fn finish_or_drop(
        &mut self,
        counters: &mut Counters,
        sink: &mut impl LineSink,
        end: LineEnd,
    ) -> Result<(), Error> {
        if self.pending.iter().any(|p| !p.hangs()) {
            self.emit(counters, sink, None, end)?;
        } else {
            edges::settle(&mut self.spans, self.pending.len(), counters)?;
        }
        self.restart();
        Ok(())
    }
    fn restart(&mut self) {
        if self.unsettled.as_ref().is_some_and(|u| !u.is_empty()) {
            self.settle(usize::MAX);
        }
        self.pending.clear();
        self.pen = self.start_pen();
        self.choices = Choices::default();
        self.cut = None;
        self.cut_counted = false;
        self.cut_opportunity = false;
        self.cut_space = false;
    }
    fn emit(
        &mut self,
        counters: &mut Counters,
        sink: &mut impl LineSink,
        extra: Option<(i64, i64)>,
        end: LineEnd,
    ) -> Result<(), Error> {
        self.emit_prefix(counters, sink, extra, self.pending.len(), end)
    }
    fn emit_prefix(
        &mut self,
        counters: &mut Counters,
        sink: &mut impl LineSink,
        extra: Option<(i64, i64)>,
        count: usize,
        line_end: LineEnd,
    ) -> Result<(), Error> {
        let prefix = self.pending.get_mut(..count).ok_or(Error::Invalid)?;
        let mut hyphen = false;
        if line_end == LineEnd::Wrap {
            if let Some(last) = prefix.last_mut() {
                if let Content::Text {
                    hyphen: Some(dash), ..
                } = last.content
                {
                    if !dash.optional
                        || (last.pen + last.advance + dash.width + 32).div_euclid(64)
                            <= i64::from(self.width)
                    {
                        last.advance += dash.width;
                        hyphen = true;
                    }
                }
            }
        }
        counters.step(prefix.len())?;
        if counters.lines >= counters.limits.lines {
            return Err(Error::Limit("MAX_LINES"));
        }
        counters.lines += 1;
        // Hang whitespace through invisible controls but keep the
        // controls in their original source range for copy and find.
        let end = prefix.iter().rposition(|p| !p.hangs()).map_or(0, |i| i + 1);
        let mut hang = end;
        if !hyphen {
            for (i, p) in prefix.iter_mut().take(end).enumerate().rev() {
                if p.solid() {
                    if matches!(p.rule, edges::Item::Blank) {
                        p.content = Content::Empty;
                        hang = i;
                    }
                    break;
                }
                if p.hangs() {
                    hang = i;
                }
            }
            if let Some(mut pen) = prefix.get(hang).map(|p| p.pen) {
                for p in prefix.iter_mut().take(end).skip(hang) {
                    p.pen = pen;
                    p.advance = p.leading + p.trailing;
                    pen += p.advance;
                }
            }
        }
        let prefix = self.pending.get(..count).ok_or(Error::Invalid)?;
        self.emitted += 1;
        let start = prefix.first().map(|p| p.content.start());
        let pending = self.pending.get_mut(..end).ok_or(Error::Invalid)?;
        edges::position(&mut self.spans, pending, counters)?;
        let groups = edges::align_groups(&mut self.spans, pending, counters)?;
        let pending = &*pending;
        // Spaces and atomic edges are ordinary breaks.
        let line_end = if line_end == LineEnd::Split
            && (end < count
                || pending
                    .last()
                    .is_some_and(|p| p.rule.space() || p.content.atomic()))
        {
            LineEnd::Wrap
        } else {
            line_end
        };
        let (above, below) = extra.map_or((self.above, self.below), |(above, below)| {
            (self.above.max(above), self.below.max(below))
        });
        let (above, below) = edges::dimensions(pending, above, below, groups);
        let height = (above + below).max(0) as f64 / 64.0;
        let width = pending
            .last()
            .map_or(0.0, |p| (p.pen + p.advance) as f64 / 64.0);
        let next_y = self.y + height;
        if !coordinate(next_y) {
            return Err(Error::Limit("MAX_COORDINATE"));
        }
        let mut bounds = LineBounds {
            left: 0.0,
            top: self.y,
            right: 0.0,
            bottom: next_y,
            advance: width,
            y: self.y,
            height,
            baseline: above as f64 / 64.0,
            start,
            band: self.area.as_ref().map(|_| (self.inset, self.room)),
        };
        let band = bounds.band;
        counters.step(pending.len())?;
        for p in pending {
            let x = p.x();
            let end = (p.pen + p.advance) as f64 / 64.0;
            bounds.left = bounds.left.min(x).min(end);
            bounds.right = bounds.right.max(x).max(end);
            if let Content::Image(width, height, left, rise) = p.content {
                let image_x = x + left;
                let image_y = self.y + ((above - p.rise(above, below)) as f64 / 64.0 - rise);
                bounds.left = bounds.left.min(image_x);
                bounds.right = bounds.right.max(image_x + width);
                bounds.top = bounds.top.min(image_y);
                bounds.bottom = bounds.bottom.max(image_y + height);
            }
            if let Content::Apart(_, [left, top, width, height]) = p.content {
                let box_x = x + left;
                let box_y = self.y + (above - p.above - p.rise(above, below)) as f64 / 64.0 + top;
                bounds.left = bounds.left.min(box_x);
                bounds.right = bounds.right.max(box_x + width);
                bounds.top = bounds.top.min(box_y);
                bounds.bottom = bounds.bottom.max(box_y + height);
            }
        }
        let mut fragments = edges::pieces(
            &self.spans,
            pending,
            &mut bounds,
            (above, below),
            self.memory,
            sink.wants(self.y, height),
            counters,
        )?;
        edges::settle(&mut self.spans, count, counters)?;
        for value in [
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
        ] {
            if !coordinate(value) {
                return Err(Error::Limit("MAX_COORDINATE"));
            }
        }
        let origin = sink.measure(bounds, counters)?;
        self.baseline = Some(self.y + above as f64 / 64.0);
        if self.apart {
            self.place_boxes(origin, end, above, below, counters)?;
        }
        let pending = self.pending.get(..end).ok_or(Error::Invalid)?;
        if sink.wants(self.y, height) {
            let mut replaced = Fragments::with(LineTag::new(self.block, line_end)?);
            let mut marker = None;
            // Scalars in the last text fragment.
            let mut run = 0usize;
            for (at, p) in pending.iter().enumerate() {
                if matches!(p.content, Content::Empty) {
                    continue;
                }
                let used_hyphen = hyphen && at + 1 == count;
                if let Content::Marker(kind, ordinal) = p.content {
                    if counters.fragments >= counters.limits.fragments {
                        return Err(Error::Limit("MAX_FRAGMENTS"));
                    }
                    counters.fragments += 1;
                    let measured = Marker {
                        item: p.node,
                        style: p.style,
                        kind,
                        ordinal,
                        advance: p.advance,
                        above: p.above,
                        below: p.below,
                        scalars: 0,
                    };
                    let end = (p.pen + p.advance) as f64 / 64.0;
                    marker = Some(measured.fragment(end, self.y + above as f64 / 64.0, true));
                    continue;
                }
                if let Content::Image(width, height, left, rise) = p.content {
                    if counters.fragments >= counters.limits.fragments {
                        return Err(Error::Limit("MAX_FRAGMENTS"));
                    }
                    counters.fragments += 1;
                    replaced.add(
                        ReplacedFragment {
                            node: p.node,
                            style: p.style,
                            x: p.x() + left,
                            y: (above - p.rise(above, below)) as f64 / 64. - rise,
                            width,
                            height,
                            atomic: false,
                        },
                        self.memory,
                        counters,
                    )?;
                    continue;
                }
                if let Content::Apart(_, [left, top, width, height]) = p.content {
                    if counters.fragments >= counters.limits.fragments {
                        return Err(Error::Limit("MAX_FRAGMENTS"));
                    }
                    counters.fragments += 1;
                    replaced.add(
                        ReplacedFragment {
                            node: p.node,
                            style: p.style,
                            x: p.x() + left,
                            y: (above - p.above - p.rise(above, below)) as f64 / 64.0 + top,
                            width,
                            height,
                            atomic: true,
                        },
                        self.memory,
                        counters,
                    )?;
                    continue;
                }
                let Content::Text {
                    start,
                    bytes,
                    in_word,
                    glyphs,
                    control,
                    ..
                } = p.content
                else {
                    return Err(Error::Invalid);
                };
                let end = start + usize::from(bytes);
                // A collapsed newline is a separate space fragment.
                if p.display == DisplayText::Space && (control || at >= hang) {
                    continue;
                }
                let mut edges = if used_hyphen { HYPHEN } else { 0 };
                if control && p.hangs() {
                    edges |= HANG_START;
                }
                if at >= hang && p.hangs() {
                    edges |= HANG_END;
                }
                if let Some(last) = fragments.last_mut().filter(|f| {
                    f.node == p.node
                        && f.style == p.style
                        && f.generated == p.source.generated()
                        && p.source != Source::Starts
                        && f.display == DisplayText::Source
                        && p.display == DisplayText::Source
                        && f.range.end == start
                        && f.x + f.width == p.x()
                        && run + usize::from(glyphs) <= crate::MAX_FRAGMENT_SCALARS
                }) {
                    last.range.end = end;
                    last.edges |= edges;
                    last.width = p.end() - last.x;
                    run += usize::from(glyphs);
                } else {
                    if counters.fragments >= counters.limits.fragments {
                        return Err(Error::Limit("MAX_FRAGMENTS"));
                    }
                    counters.fragments += 1;
                    if let FragmentStorage::Decorated(d, _) = &mut fragments.0 {
                        let rises = &mut d.first_mut().ok_or(Error::Invalid)?.rises;
                        counters.admit_growth(rises)?;
                        rises.try_push(p.rise(above, below) as f64 / 64.)?;
                    }
                    fragments.add(
                        TextFragment {
                            node: p.node,
                            range: start..end,
                            style: p.style,
                            display: p.display,
                            edges,
                            in_word,
                            x: p.x(),
                            width: p.end() - p.x(),
                            generated: p.source.generated(),
                        },
                        self.memory,
                        counters,
                    )?;
                    run = usize::from(glyphs);
                }
            }
            sink.line(
                Line {
                    y: self.y,
                    height,
                    baseline: above as f64 / 64.0,
                    width,
                    fragments,
                    replaced,
                },
                marker,
                band,
                counters,
            )?;
        }
        self.y = next_y;
        self.next_line(counters)
    }
    /// The inline-blocks among the first `end` pending items, on the line
    /// being emitted at `self.y` whose ascent is `above` and which starts
    /// at `origin` in flow: each placed there, its margin box's top left,
    /// and its lines to follow this line.
    #[cold]
    #[inline(never)]
    fn place_boxes(
        &mut self,
        origin: f64,
        end: usize,
        above: i64,
        below: i64,
        counters: &mut Counters,
    ) -> Result<(), Error> {
        let pending = self.pending.get(..end).ok_or(Error::Invalid)?;
        for p in pending {
            let Content::Apart(index, _) = p.content else {
                continue;
            };
            counters.step(1)?;
            let items = self.items.as_mut().ok_or(Error::Invalid)?;
            let item = items.get_mut(index as usize).ok_or(Error::Invalid)?;
            let x = origin + p.x();
            let y = self.y + (above - p.above - p.rise(above, below)) as f64 / 64.0;
            if !coordinate(x) || !coordinate(y) {
                return Err(Error::Limit("MAX_COORDINATE"));
            }
            item.place((x, y));
            item.anchor = self.emitted;
        }
        Ok(())
    }
}
pub(crate) fn coordinate(n: f64) -> bool {
    n.is_finite() && n.abs() <= MAX_COORDINATE
}
/// Replays a text fragment's scalars through `metrics`, which must be the
/// layout's and measure as they did for it; `block` is the style of the
/// block container that laid the fragment's line, whose space sets the tab
/// interval. A tab's advance follows its line's pen, which a fragment does
/// not keep: the fragment's first tab takes what its width leaves, ending
/// on a stop, and each later tab meets the next stop from there.
/// Err(Invalid) for a fragment of another document, or one whose advances
/// do not sum to its width; an untabbed fragment finds that only at its
/// end, after its scalars were reported.
pub fn replay(
    styled: &StyledDocument<'_>,
    metrics: &mut impl FontMetrics,
    fragment: &TextFragment,
    block: StyleId,
    mut each: impl FnMut(Replayed),
) -> Result<(), Error> {
    replay_until(styled, metrics, fragment, block, |replayed| {
        each(replayed);
        ControlFlow::Continue(())
    })
}
/// `replay`, which stops when `each` breaks: Ok at once, the scalars it
/// did not reach neither measured nor checked against the fragment's
/// width. A painter stops at its clip's edge so; what it was told is
/// what `replay` would have told it so far.
pub fn replay_until(
    styled: &StyledDocument<'_>,
    metrics: &mut (impl FontMetrics + ?Sized),
    fragment: &TextFragment,
    block: StyleId,
    mut each: impl FnMut(Replayed) -> ControlFlow<()>,
) -> Result<(), Error> {
    let text = styled.fragment_text(fragment).ok_or(Error::Invalid)?;
    let style = styled.style(fragment.style).ok_or(Error::Invalid)?;
    let spacing = letter_spacing(style);
    let units = fragment.width * f64::from(UNIT);
    let width = units as i64;
    if !coordinate(fragment.width) || width as f64 != units {
        return Err(Error::Invalid);
    }
    let shown = |scalar: char, end| match fragment.display {
        DisplayText::Source
            if scalar == '\u{ad}' && fragment.edges & HYPHEN != 0 && end == fragment.range.end =>
        {
            '-'
        }
        DisplayText::Source => scalar,
        DisplayText::Space => ' ',
        DisplayText::Replacement => '\u{fffd}',
    };
    let margin = |c| matches!(c, ' ' | '\t') || format_control(c);
    let first = if fragment.edges & HANG_START != 0 {
        text.len() - text.trim_start_matches(margin).len()
    } else {
        0
    };
    let last = if fragment.edges & HANG_END != 0 {
        text.trim_end_matches(margin).len()
    } else {
        text.len()
    };
    let ink = first..last;
    let mode = keyword(style, Property::TextTransform);
    let mapped = || {
        let mut in_word = fragment.in_word;
        text.char_indices()
            .filter(|(at, c)| ink.contains(at) || !matches!(c, ' ' | '\t'))
            .flat_map(move |(at, scalar)| {
                let start = fragment.range.start + at;
                let end = start + scalar.len_utf8();
                transformed(mode, shown(scalar, end), &mut in_word)
                    .map(move |glyph| (start..end, glyph))
            })
    };
    let add = |a: i64, b: i64| a.checked_add(b).ok_or(Error::Invalid);
    let mut interval = 0;
    let mut first_tab = None;
    if fragment.display == DisplayText::Source
        && text.get(first..last).is_some_and(|s| s.contains('\t'))
    {
        let block = styled.style(block).ok_or(Error::Invalid)?;
        interval = tab_interval(metrics, block, letter_spacing(block))?;
        let mut before: i64 = 0;
        let mut after: Option<i64> = None;
        for (_, scalar) in mapped() {
            after = match (scalar, after) {
                ('\t', None) => Some(0),
                ('\t', Some(pen)) => Some(add(pen, tab_advance(pen, interval))?),
                (c, None) => {
                    before = add(before, advance(metrics, style, c, spacing))?;
                    None
                }
                (c, Some(pen)) => Some(add(pen, advance(metrics, style, c, spacing))?),
            };
        }
        let tab = width
            .checked_sub(add(before, after.unwrap_or(0))?)
            .ok_or(Error::Invalid)?;
        if if interval > 0 {
            !(1..=interval).contains(&tab)
        } else {
            tab != 0
        } {
            return Err(Error::Invalid);
        }
        first_tab = Some(tab);
    }
    let mut pen: i64 = 0;
    let mut origin: i64 = 0;
    for (range, shown) in mapped() {
        let advance = if shown != '\t' {
            advance(metrics, style, shown, spacing)
        } else if let Some(tab) = first_tab.take() {
            origin = add(pen, tab)?;
            tab
        } else {
            tab_advance(pen.checked_sub(origin).ok_or(Error::Invalid)?, interval)
        };
        if each(Replayed {
            range,
            shown,
            pen,
            advance,
        })
        .is_break()
        {
            return Ok(());
        }
        pen = add(pen, advance)?;
    }
    if pen != width {
        return Err(Error::Invalid);
    }
    Ok(())
}
/// (preserve spaces, preserve newlines, soft wrap); break-spaces is laid
/// as pre-wrap.
pub(crate) fn white_space(style: &ComputedStyle) -> (bool, bool, bool) {
    let mode = keyword(style, Property::WhiteSpace);
    let preserve = matches!(mode, "pre" | "pre-wrap" | "break-spaces");
    (
        preserve,
        preserve || mode == "pre-line",
        !matches!(mode, "pre" | "nowrap"),
    )
}
pub(crate) fn shown(scalar: char, preserve: bool) -> (char, DisplayText) {
    if preserve && scalar == '\t' {
        ('\t', DisplayText::Source)
    } else if !preserve && matches!(scalar, ' ' | '\t' | '\n' | '\r' | '\x0c') {
        (
            ' ',
            if scalar == ' ' {
                DisplayText::Source
            } else {
                DisplayText::Space
            },
        )
    } else if scalar.is_control() {
        ('\u{fffd}', DisplayText::Replacement)
    } else {
        (scalar, DisplayText::Source)
    }
}
/// Keep a word across inline nodes, fragment splits and soft wraps.
/// Apostrophes and common combining marks continue a preceding word.
pub(crate) fn transformed(mode: &str, c: char, in_word: &mut bool) -> impl Iterator<Item = char> {
    let initial = !*in_word;
    *in_word = c.is_alphanumeric()
        || (!initial && matches!(c, '\'' | '\u{2019}' | '_' | '\u{300}'..='\u{36f}'));
    let upper = mode == "uppercase" || (mode == "capitalize" && initial && c.is_alphabetic());
    let lower = mode == "lowercase";
    (!upper && !lower)
        .then_some(c)
        .into_iter()
        .chain(upper.then(|| char::to_uppercase(c)).into_iter().flatten())
        .chain(lower.then(|| char::to_lowercase(c)).into_iter().flatten())
}

/// letter-spacing in 1/64 CSS px.
pub(crate) fn letter_spacing(style: &ComputedStyle) -> f64 {
    match style.get(Property::LetterSpacing) {
        Some(ComputedValue::Length(Length::Px(n))) => round(*n * f64::from(UNIT)),
        _ => 0.0,
    }
}
/// Invisible discretionary separators and joiners do not take a glyph.
pub fn format_control(c: char) -> bool {
    matches!(
        c,
        '\u{ad}' | '\u{200b}' | '\u{200d}' | '\u{2060}' | '\u{feff}'
    )
}
pub(crate) fn advance(
    metrics: &mut (impl FontMetrics + ?Sized),
    style: &ComputedStyle,
    shown: char,
    spacing: f64,
) -> i64 {
    if format_control(shown) {
        return 0;
    }
    (f64::from(metrics.advance(style, shown)) + spacing).max(0.0) as i64
}
/// A length or a multiple of this block’s space including letter spacing.
pub(crate) fn tab_interval(
    metrics: &mut (impl FontMetrics + ?Sized),
    style: &ComputedStyle,
    spacing: f64,
) -> Result<i64, Error> {
    let n = match style.get(Property::TabSize) {
        Some(ComputedValue::Length(Length::Px(px))) => *px * f64::from(UNIT),
        Some(ComputedValue::Number(n)) => *n * advance(metrics, style, ' ', spacing) as f64,
        _ => {
            return advance(metrics, style, ' ', spacing)
                .checked_mul(TAB_SPACES)
                .ok_or(Error::Invalid)
        }
    };
    Ok(round(n) as i64)
}
/// To the next stop after `pen`, measured from the line's start; a zero
/// interval lays a tab with no advance.
pub(crate) fn tab_advance(pen: i64, interval: i64) -> i64 {
    if interval > 0 {
        interval - pen.rem_euclid(interval)
    } else {
        0
    }
}
pub(crate) fn vertical(
    metrics: &mut impl FontMetrics,
    style: &ComputedStyle,
) -> Result<(i64, i64), Error> {
    let font = metrics.line(style);
    if font.baseline > font.height {
        return Err(Error::Invalid);
    }
    let desired = match style.get(Property::LineHeight) {
        Some(ComputedValue::Number(n)) => n * style.font_size() * 64.0,
        Some(ComputedValue::Length(Length::Px(n))) => n * 64.0,
        _ => f64::from(font.height),
    };
    if !desired.is_finite() || !(0.0..=MAX_COORDINATE * 64.0).contains(&desired) {
        return Err(Error::Invalid);
    }
    let height = round(desired) as i64;
    let above = i64::from(font.baseline) + (height - i64::from(font.height)) / 2;
    Ok((above, height - above))
}
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::{BoxKind, Limits};
    use td_css::{Origin, StyleSet, HTML_UA_CSS};
    struct Metrics(u32);
    impl FontMetrics for Metrics {
        fn advance(&mut self, _: &ComputedStyle, _: char) -> u32 {
            self.0
        }
        fn line(&mut self, _: &ComputedStyle) -> FontLine {
            FontLine {
                height: 20 * UNIT,
                baseline: 15 * UNIT,
            }
        }
    }
    fn sheets(css: &str) -> StyleSet {
        StyleSet::new(&[(Origin::UserAgent, HTML_UA_CSS), (Origin::Author, css)]).unwrap()
    }
    fn runs(styled: &StyledDocument<'_>) -> Vec<TextRun> {
        styled
            .boxes()
            .iter()
            .filter(|b| b.kind == BoxKind::Text)
            .map(|b| TextRun {
                node: b.node,
                style: b.style,
                range: 0..styled
                    .document()
                    .node(b.node)
                    .unwrap()
                    .text()
                    .unwrap()
                    .len(),
            })
            .collect()
    }
    fn shown(styled: &StyledDocument<'_>, line: &Line) -> String {
        let mut out = String::new();
        for f in &line.fragments {
            match f.display {
                DisplayText::Source => out.push_str(
                    &styled.document().node(f.node).unwrap().text().unwrap()[f.range.clone()],
                ),
                DisplayText::Space => out.push(' '),
                DisplayText::Replacement => out.push('\u{fffd}'),
            }
        }
        out
    }
    #[test]
    fn line_breaks_direct_wrapping_respects_normal() {
        assert_eq!(lines_of("<p>abcde", "", &mut Metrics(64), 2), ["abcde"]);
    }
    #[test]
    fn prose_break_cases_and_node_boundaries() {
        for (text, width, want) in [
            ("hello world", 7, vec!["hello", "world"]),
            ("abcdefgh", 3, vec!["abc", "def", "gh"]),
            ("  abc", 3, vec!["  a", "bc"]),
            ("  abc", 6, vec!["  abc"]),
            ("a   b", 3, vec!["a", "b"]),
            ("a\n", 3, vec!["a", ""]),
            ("\n\n", 3, vec!["", "", ""]),
            // A tab is a preserved space to the next stop, eight columns.
            ("a\tb", 3, vec!["a", "b"]),
            ("a\tb", 9, vec!["a\tb"]),
            ("a\u{a0}b", 2, vec!["a\u{a0}", "b"]),
        ] {
            let html = format!("<div>{text}</div>");
            let dom = td_html::document::parse(&html).unwrap();
            let styled = StyledDocument::new(
                &dom,
                &sheets("div{white-space:pre-wrap;overflow-wrap:break-word}"),
                html.len(),
                Limits::default(),
            )
            .unwrap();
            let runs = runs(&styled);
            let result = wrap_text(&styled, &mut Metrics(64), &runs, width, runs[0].style).unwrap();
            let output: Vec<_> = result.lines.iter().map(|l| shown(&styled, l)).collect();
            assert_eq!(output, want, "{text:?}/{width}");
        }
        let html = "<p>hel<b>lo wo</b>rld";
        let dom = td_html::document::parse(html).unwrap();
        let styled = StyledDocument::new(&dom, &sheets(""), html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut Metrics(64), &runs, 7, runs[0].style).unwrap();
        assert_eq!(
            result
                .lines
                .iter()
                .map(|l| shown(&styled, l))
                .collect::<Vec<_>>(),
            ["hello", "world"]
        );
        assert_eq!(result.lines[0].fragments.len(), 2);
    }
    #[test]
    fn collapse_across_nodes_preserves_utf8_sources_and_controls() {
        let html = "<p> é  <b>\t \n界</b>\t&#1;";
        let dom = td_html::document::parse(html).unwrap();
        let styled = StyledDocument::new(&dom, &sheets(""), html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut Metrics(64), &runs, 80, runs[0].style).unwrap();
        assert_eq!(shown(&styled, &result.lines[0]), "é 界 \u{fffd}");
        for f in &result.lines[0].fragments {
            let text = dom.node(f.node).unwrap().text().unwrap();
            assert!(text.get(f.range.clone()).is_some());
            assert!(!f.range.is_empty());
        }
        assert!(result.lines[0]
            .fragments
            .iter()
            .any(|f| f.display == DisplayText::Space));
        assert!(result.lines[0]
            .fragments
            .iter()
            .any(|f| f.display == DisplayText::Replacement));
    }
    #[test]
    fn fractional_advance_rounds_only_accumulated_width() {
        let dom = td_html::document::parse("<p>abcd").unwrap();
        let styled = StyledDocument::new(
            &dom,
            &sheets("p{overflow-wrap:break-word}"),
            7,
            Limits::default(),
        )
        .unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut Metrics(33), &runs, 1, runs[0].style).unwrap();
        assert_eq!(
            result
                .lines
                .iter()
                .map(|l| shown(&styled, l))
                .collect::<Vec<_>>(),
            ["ab", "cd"]
        );
        assert_eq!(result.lines[0].width, 66.0 / 64.0);
        let result = wrap_text(&styled, &mut Metrics(64), &runs, 0, runs[0].style).unwrap();
        assert_eq!(result.lines.len(), 4);
    }
    #[test]
    fn line_tags_pack_and_compare() {
        let ends = [
            LineEnd::Wrap,
            LineEnd::Split,
            LineEnd::Newline,
            LineEnd::Break,
            LineEnd::End,
        ];
        for block in [None, Some(BoxId(0)), Some(BoxId(crate::MAX_BOXES - 1))] {
            for end in ends {
                let tag = LineTag::new(block, end).unwrap();
                assert_eq!((tag.block(), tag.end()), (block, end));
            }
        }
        assert!(LineTag::new(Some(BoxId(1 << 28)), LineEnd::End).is_err());
        // Fragments with equal items but different tags differ.
        let tagged =
            |end| Fragments::<ReplacedFragment, LineTag>::with(LineTag::new(None, end).unwrap());
        assert_ne!(tagged(LineEnd::Wrap), tagged(LineEnd::End));
        assert_eq!(tagged(LineEnd::End), tagged(LineEnd::End));
        assert!(format!("{:?}", tagged(LineEnd::End)).contains("tag"));
    }
    #[test]
    fn whitespace_modes_and_empty_input() {
        let html = "<p>a  b\nc";
        let dom = td_html::document::parse(html).unwrap();
        for (mode, want) in [
            ("normal", vec!["a", "b", "c"]),
            ("nowrap", vec!["a b c"]),
            ("pre", vec!["a  b", "c"]),
            ("pre-wrap", vec!["a", "b", "c"]),
            ("pre-line", vec!["a", "b", "c"]),
        ] {
            let styled = StyledDocument::new(
                &dom,
                &sheets(&format!("p{{white-space:{mode}}}")),
                html.len(),
                Limits::default(),
            )
            .unwrap();
            let runs = runs(&styled);
            let result = wrap_text(&styled, &mut Metrics(64), &runs, 1, runs[0].style).unwrap();
            assert_eq!(
                result
                    .lines
                    .iter()
                    .map(|l| shown(&styled, l))
                    .collect::<Vec<_>>(),
                want,
                "{mode}"
            );
            assert!(wrap_text(&styled, &mut Metrics(64), &[], 10, runs[0].style)
                .unwrap()
                .lines
                .is_empty());
        }
    }
    #[test]
    fn bounds_at_edges_and_bad_metrics() {
        let html = "<p>ab";
        let dom = td_html::document::parse(html).unwrap();
        let sheet = sheets("p{white-space:nowrap}");
        // A line that does not wrap is cut at the bound, not refused.
        for (limit, laid, cut) in [(2, "ab", None), (1, "a", Some(1))] {
            let styled = StyledDocument::new(
                &dom,
                &sheet,
                html.len(),
                Limits {
                    line_scalars: limit,
                    ..Limits::default()
                },
            )
            .unwrap();
            let runs = runs(&styled);
            let result = wrap_text(&styled, &mut Metrics(64), &runs, 10, runs[0].style).unwrap();
            assert_eq!(shown(&styled, &result.lines[0]), laid);
            assert_eq!(result.cuts.lines, usize::from(cut.is_some()));
            assert_eq!(result.cuts.first.map(|c| (c.node, c.offset)), {
                cut.map(|offset| (runs[0].node, offset))
            });
        }
        let styled = StyledDocument::new(&dom, &sheet, html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let measured = wrap_text(&styled, &mut Metrics(64), &runs, 10, runs[0].style).unwrap();
        for (limit, ok) in [(measured.work, true), (measured.work - 1, false)] {
            let styled = StyledDocument::new(
                &dom,
                &sheet,
                html.len(),
                Limits {
                    work: limit,
                    ..Limits::default()
                },
            )
            .unwrap();
            assert_eq!(
                wrap_text(&styled, &mut Metrics(64), &runs, 10, runs[0].style).is_ok(),
                ok
            );
        }
        // Wrapped lines enough that their charge passes construction's
        // index and scratch, so the edge is the wrap's, not construction's.
        let words = format!("<p>{}", "ab ".repeat(100));
        let word_dom = td_html::document::parse(&words).unwrap();
        let word_sheet = sheets("");
        let built =
            StyledDocument::new(&word_dom, &word_sheet, words.len(), Limits::default()).unwrap();
        let word_runs = self::runs(&built);
        let wrapped =
            wrap_text(&built, &mut Metrics(64), &word_runs, 10, word_runs[0].style).unwrap();
        assert!(wrapped.page_bytes > built.charges().construction());
        for (limit, ok) in [(wrapped.page_bytes, true), (wrapped.page_bytes - 1, false)] {
            let styled = StyledDocument::new(
                &word_dom,
                &word_sheet,
                words.len(),
                Limits {
                    bytes: limit,
                    ..Limits::default()
                },
            )
            .unwrap();
            assert_eq!(
                wrap_text(
                    &styled,
                    &mut Metrics(64),
                    &word_runs,
                    10,
                    word_runs[0].style
                )
                .is_ok(),
                ok
            );
        }
        for (lines, fragments, ok) in [(1, 1, true), (0, 1, false), (1, 0, false)] {
            let styled = StyledDocument::new(
                &dom,
                &sheet,
                html.len(),
                Limits {
                    lines,
                    fragments,
                    ..Limits::default()
                },
            )
            .unwrap();
            assert_eq!(
                wrap_text(&styled, &mut Metrics(64), &runs, 10, runs[0].style).is_ok(),
                ok
            );
        }
        struct Bad;
        impl FontMetrics for Bad {
            fn advance(&mut self, _: &ComputedStyle, _: char) -> u32 {
                64
            }
            fn line(&mut self, _: &ComputedStyle) -> FontLine {
                FontLine {
                    height: 0,
                    baseline: 1,
                }
            }
        }
        assert!(matches!(
            wrap_text(&styled, &mut Bad, &runs, 10, runs[0].style),
            Err(Error::Invalid)
        ));
    }
    // Whole-word lookahead oracle: unlike Flow it never moves a partial word.
    // A column is a scalar; a tab runs to the next multiple of eight.
    fn reference(text: &str, width: usize) -> Vec<String> {
        let capacity = width.max(1);
        let mut output = Vec::new();
        for paragraph in text.split('\n') {
            let chars: Vec<_> = paragraph.chars().collect();
            let mut line = String::new();
            let mut column = 0;
            let mut gap = String::new();
            let mut gap_end = 0;
            let mut at = 0;
            while at < chars.len() {
                if matches!(chars[at], ' ' | '\t') {
                    if gap.is_empty() {
                        gap_end = column;
                    }
                    gap_end = if chars[at] == '\t' {
                        (gap_end / 8 + 1) * 8
                    } else {
                        gap_end + 1
                    };
                    gap.push(chars[at]);
                    at += 1;
                    continue;
                }
                let begin = at;
                while at < chars.len() && !matches!(chars[at], ' ' | '\t') {
                    at += 1;
                }
                let word = &chars[begin..at];
                let start = if gap.is_empty() { column } else { gap_end };
                if !line.is_empty() && start + word.len() > width {
                    output.push(std::mem::take(&mut line));
                    column = 0;
                } else {
                    line.push_str(&gap);
                    column = start;
                }
                gap.clear();
                for (i, scalar) in word.iter().enumerate() {
                    if i > 0 && column >= capacity {
                        output.push(std::mem::take(&mut line));
                        column = 0;
                    }
                    line.push(*scalar);
                    column += 1;
                }
            }
            output.push(line);
        }
        output
    }
    #[test]
    fn generated_pre_wrap_matches_whole_word_oracle() {
        let sheet =
            sheets("pre{white-space:pre-wrap;word-break:keep-all;overflow-wrap:break-word}");
        let alphabet = ['a', 'b', ' ', ' ', '\t', '\n', 'é', '界', '\u{a0}'];
        let mut seed = 7u64;
        for _ in 0..160 {
            let mut text = String::from("x");
            for _ in 0..60 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                text.push(alphabet[(seed as usize) % alphabet.len()]);
            }
            let html = format!("<pre>{text}</pre>");
            let dom = td_html::document::parse(&html).unwrap();
            let styled = StyledDocument::new(&dom, &sheet, html.len(), Limits::default()).unwrap();
            let runs = runs(&styled);
            for width in [1, 2, 3, 5, 8, 13, 21, 80] {
                let actual =
                    wrap_text(&styled, &mut Metrics(64), &runs, width, runs[0].style).unwrap();
                assert_eq!(
                    actual
                        .lines
                        .iter()
                        .map(|l| shown(&styled, l))
                        .collect::<Vec<_>>(),
                    reference(&text, width as usize),
                    "{text:?} width {width}"
                );
            }
        }
    }

    #[test]
    fn line_scratch_global_edge_and_invalid_utf8_ranges() {
        let sheet = sheets("p{white-space:nowrap}");
        // Past the bound a line that does not wrap is cut there, the rest
        // of it not laid.
        for (count, cut) in [
            (crate::MAX_LINE_SCALARS, false),
            (crate::MAX_LINE_SCALARS + 1, true),
            (4 * crate::MAX_LINE_SCALARS, true),
        ] {
            let html = format!("<p>{}", "é".repeat(count));
            let dom = td_html::document::parse(&html).unwrap();
            let styled = StyledDocument::new(&dom, &sheet, html.len(), Limits::default()).unwrap();
            let runs = runs(&styled);
            let result = wrap_text(&styled, &mut Metrics(0), &runs, 0, runs[0].style).unwrap();
            assert_eq!(result.lines.len(), 1);
            let laid = 2 * crate::MAX_LINE_SCALARS;
            // Laid as fragments of at most MAX_FRAGMENT_SCALARS, each
            // starting where the last ended.
            let fragments = &result.lines[0].fragments;
            let most = crate::MAX_FRAGMENT_SCALARS;
            assert_eq!(fragments.len(), crate::MAX_LINE_SCALARS / most);
            let mut end = (0, 0.0);
            for f in fragments.iter() {
                assert_eq!((f.range.start, f.x), end);
                assert_eq!(f.range.len(), 2 * most);
                end = (f.range.end, f.x + f.width);
            }
            assert_eq!(end.0, laid);
            assert_eq!(result.cuts.lines, usize::from(cut));
            assert_eq!(
                result.cuts.first,
                cut.then_some(Cut {
                    node: runs[0].node,
                    offset: laid
                })
            );
        }
        let dom = td_html::document::parse("<p>é").unwrap();
        let styled = StyledDocument::new(&dom, &sheet, 5, Limits::default()).unwrap();
        let mut runs = runs(&styled);
        runs[0].range = 1..2;
        assert!(matches!(
            wrap_text(&styled, &mut Metrics(64), &runs, 10, runs[0].style),
            Err(Error::Invalid)
        ));
        assert!(coordinate(MAX_COORDINATE));
        assert!(coordinate(-MAX_COORDINATE));
        assert!(!coordinate(MAX_COORDINATE + 1.0));
        assert!(!coordinate(f64::NAN));
    }
    /// Narrow and wide glyphs: a space 8 px, so stops every 64 px.
    struct Widths;
    impl FontMetrics for Widths {
        fn advance(&mut self, _: &ComputedStyle, c: char) -> u32 {
            match c {
                'i' => 4 * UNIT,
                'm' => 12 * UNIT,
                c if u32::from(c) > 255 => 16 * UNIT,
                _ => 8 * UNIT,
            }
        }
        fn line(&mut self, _: &ComputedStyle) -> FontLine {
            FontLine {
                height: 20 * UNIT,
                baseline: 15 * UNIT,
            }
        }
    }
    fn wrapped(
        html: &str,
        css: &str,
        limits: Limits<'static>,
        metrics: &mut impl FontMetrics,
        width: u32,
    ) -> (td_html::document::Document, WrappedText) {
        let dom = td_html::document::parse(html).unwrap();
        let styled = StyledDocument::new(&dom, &sheets(css), html.len(), limits).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, metrics, &runs, width, runs[0].style).unwrap();
        drop(styled);
        (dom, result)
    }
    /// Each scalar a line lays: its bytes, as shown, x and advance in px.
    fn replayed(
        styled: &StyledDocument<'_>,
        metrics: &mut impl FontMetrics,
        line: &Line,
        block: StyleId,
    ) -> Vec<(Range<usize>, char, f64, f64)> {
        let mut out = Vec::new();
        for f in &line.fragments {
            replay(styled, metrics, f, block, |s| {
                out.push((
                    s.range,
                    s.shown,
                    f.x + s.pen as f64 / 64.0,
                    s.advance as f64 / 64.0,
                ))
            })
            .unwrap();
        }
        out
    }
    fn lines_of(html: &str, css: &str, metrics: &mut impl FontMetrics, width: u32) -> Vec<String> {
        let dom = td_html::document::parse(html).unwrap();
        let styled =
            StyledDocument::new(&dom, &sheets(css), html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, metrics, &runs, width, runs[0].style).unwrap();
        result.lines.iter().map(|l| shown(&styled, l)).collect()
    }
    #[test]
    fn transform_replays_glyphs_at_their_original_bytes() {
        for (css, html, width, want) in [
            ("uppercase", "<p>iße</p>", 16, vec!["I", "SS", "E"]),
            ("lowercase", "<p>Mİ</p>", 100, vec!["mi\u{307}"]),
            (
                "capitalize",
                "<p>dé<b>jà</b> vu don't 'stop' a-b</p>",
                500,
                vec!["Déjà Vu Don't 'Stop' A-B"],
            ),
            (
                "capitalize",
                "<p>helloworld</p>",
                16,
                vec!["He", "ll", "ow", "or", "ld"],
            ),
            (
                "none",
                "<p>a<b style='text-transform:capitalize'>bc def</b></p>",
                500,
                vec!["abc Def"],
            ),
            ("uppercase", "<pre>i\tß</pre>", 500, vec!["I\tSS"]),
        ] {
            let doc = td_html::document::parse(html).unwrap();
            let styled = StyledDocument::new(
                &doc,
                &sheets(&format!(
                    "body{{overflow-wrap:break-word;text-transform:{css}}}"
                )),
                html.len(),
                Limits::default(),
            )
            .unwrap();
            let runs = runs(&styled);
            let style = runs[0].style;
            let out = wrap_text(&styled, &mut Widths, &runs, width, style).unwrap();
            let lines: Vec<_> = out
                .lines
                .iter()
                .map(|line| {
                    replayed(&styled, &mut Widths, line, style)
                        .into_iter()
                        .map(|e| e.1)
                        .collect::<String>()
                })
                .collect();
            assert_eq!(lines, want, "{html}");
            if html == "<p>iße</p>" {
                let line = &out.lines[1];
                assert_eq!(
                    replayed(&styled, &mut Widths, line, style),
                    [(1..3, 'S', 0., 8.), (1..3, 'S', 8., 8.)]
                );
            }
            if html.contains('\t') {
                assert_eq!(out.lines[0].width, 80.);
            }
        }
    }

    #[test]
    fn transform_caps_each_fragments_display_scalars() {
        let html = format!("<p>{}</p>", "ﬃ".repeat(crate::MAX_FRAGMENT_SCALARS));
        let doc = td_html::document::parse(&html).unwrap();
        let styled = StyledDocument::new(
            &doc,
            &sheets("p{text-transform:uppercase}"),
            html.len(),
            Limits::default(),
        )
        .unwrap();
        let runs = runs(&styled);
        let style = runs[0].style;
        let out = wrap_text(&styled, &mut Widths, &runs, 50000, style).unwrap();
        let mut count = 0;
        for f in &out.lines[0].fragments {
            let mut n = 0;
            replay(&styled, &mut Widths, f, style, |_| n += 1).unwrap();
            assert!(n <= crate::MAX_FRAGMENT_SCALARS);
            count += n;
        }
        assert_eq!(count, 3 * crate::MAX_FRAGMENT_SCALARS);
    }

    #[test]
    fn tabs_advance_to_stops_from_the_line_start() {
        for (text, x) in [
            ("\tx", 64.0),
            ("a\tx", 64.0),
            ("abcdefg\tx", 64.0),
            ("abcdefgh\tx", 128.0),
            ("界界界\tx", 64.0),
            ("界界界界\tx", 128.0),
            ("\t\tx", 128.0),
            ("a\t\tx", 128.0),
            ("ab\tcd\tx", 128.0),
            ("iii\tx", 64.0),
            ("mmmmmm\tx", 128.0),
            ("iiiiiiiiiiiiiiii\tx", 128.0),
            ("mi界\tx", 64.0),
        ] {
            let html = format!("<pre>{text}</pre>");
            let dom = td_html::document::parse(&html).unwrap();
            for css in [
                "",
                "pre{white-space:pre-wrap}",
                "pre{white-space:break-spaces}",
            ] {
                let styled =
                    StyledDocument::new(&dom, &sheets(css), html.len(), Limits::default()).unwrap();
                let runs = runs(&styled);
                let result = wrap_text(&styled, &mut Widths, &runs, 1000, runs[0].style).unwrap();
                let line = &result.lines[0];
                // One source fragment, however many tabs.
                assert_eq!(line.fragments.len(), 1, "{text:?}");
                assert_eq!(line.fragments[0].display, DisplayText::Source);
                assert_eq!(line.fragments[0].range, 0..text.len());
                assert_eq!(line.width, x + 8.0, "{text:?} {css}");
                let scalars = replayed(&styled, &mut Widths, line, runs[0].style);
                assert_eq!(scalars.last().unwrap().2, x, "{text:?}");
                for (range, shown, at, advance) in &scalars {
                    assert_eq!(
                        text.get(range.clone()).unwrap().chars().next(),
                        Some(*shown)
                    );
                    if *shown == '\t' {
                        assert!(*advance > 0.0 && *advance <= 64.0);
                        assert_eq!((at + advance) % 64.0, 0.0, "{text:?}");
                    }
                }
            }
        }
        // Trailing tabs, as trailing preserved spaces, are not laid.
        let (_, result) = wrapped(
            "<pre>ab\t\t</pre>",
            "",
            Limits::default(),
            &mut Widths,
            1000,
        );
        assert_eq!(result.lines[0].width, 16.0);
        assert_eq!(result.lines[0].fragments[0].range, 0..2);
    }
    #[test]
    fn tabs_wrap_as_preserved_spaces_only_where_lines_wrap() {
        // A column a pixel, stops every eight.
        for (css, text, width, want) in [
            ("pre-wrap", "ab\tcd\tef", 10, vec!["ab\tcd", "ef"]),
            ("break-spaces", "ab\tcd\tef", 10, vec!["ab\tcd", "ef"]),
            ("pre", "ab\tcd\tef", 10, vec!["ab\tcd\tef"]),
            ("pre-wrap", "\t\t\tab", 10, vec!["\t\t\ta", "b"]),
            (
                "pre-wrap",
                "aaaaaaaaaaaa bb\tc",
                10,
                vec!["aaaaaaaaaa", "aa bb\tc"],
            ),
            ("pre-wrap", "a\tb\nc\td", 100, vec!["a\tb", "c\td"]),
            // Where white space collapses a tab is a collapsed space.
            ("normal", "a\t\tb", 100, vec!["a b"]),
            ("pre-line", "a\t\tb\n\tc", 100, vec!["a b", "c"]),
            ("nowrap", "a\tb", 1, vec!["a b"]),
        ] {
            let html = format!("<pre>{text}</pre>");
            let css = format!("pre{{overflow-wrap:break-word;white-space:{css}}}");
            assert_eq!(
                lines_of(&html, &css, &mut Metrics(64), width),
                want,
                "{css} {text:?}"
            );
        }
        // After a wrap the stops are measured from the new line's start.
        let html = "<pre>aaaaaaaaaaaa bb\tc</pre>";
        let dom = td_html::document::parse(html).unwrap();
        let css = sheets("pre{white-space:pre-wrap;overflow-wrap:break-word}");
        let styled = StyledDocument::new(&dom, &css, html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut Metrics(64), &runs, 10, runs[0].style).unwrap();
        let scalars = replayed(&styled, &mut Metrics(64), &result.lines[1], runs[0].style);
        assert_eq!(scalars[5], (15..16, '\t', 5.0, 3.0));
        assert_eq!(scalars[6], (16..17, 'c', 8.0, 1.0));
        // A collapsed tab is a space fragment a space wide, as before.
        let (dom, result) = wrapped("<p>a\tb", "", Limits::default(), &mut Metrics(64), 100);
        let text = dom
            .node(result.lines[0].fragments[1].node)
            .unwrap()
            .text()
            .unwrap();
        let fragment = &result.lines[0].fragments[1];
        assert_eq!(fragment.display, DisplayText::Space);
        assert_eq!(&text[fragment.range.clone()], "\t");
        assert_eq!((fragment.x, fragment.width), (1.0, 1.0));
        assert_eq!(result.lines[0].fragments.len(), 3);
    }
    #[test]
    fn a_tab_a_run_that_does_not_wrap_moves_meets_its_stop_again() {
        // The pre run's tab is laid from x 3 to 8; when the run moves to a
        // new line it is laid from 1 to 8, so the line is 9 wide.
        let lines = lines_of(
            "<p>a <span>b\tc</span>d",
            "p{overflow-wrap:break-word}span{white-space:pre}",
            &mut Metrics(64),
            9,
        );
        assert_eq!(lines, ["a", "b\tc", "d"]);
        let (_, result) = wrapped(
            "<p>a <span>b\tc</span>d",
            "p{overflow-wrap:break-word}span{white-space:pre}",
            Limits::default(),
            &mut Metrics(64),
            9,
        );
        assert_eq!(result.lines[1].width, 9.0);
        assert_eq!(result.lines[1].fragments[0].width, 9.0);
    }
    #[test]
    fn a_line_holds_one_fragment_however_many_tabs_and_each_maps_to_its_byte() {
        let css = sheets("pre{white-space:pre-wrap}");
        for tabs in [0, 1, 2, 4, 9, 40] {
            let mut text = String::from("a");
            for _ in 0..tabs {
                text.push_str("\tb");
            }
            let html = format!("<pre>{text}\n{text}</pre>");
            let dom = td_html::document::parse(&html).unwrap();
            let styled = StyledDocument::new(&dom, &css, html.len(), Limits::default()).unwrap();
            let runs = runs(&styled);
            let source = dom.node(runs[0].node).unwrap().text().unwrap();
            let result = wrap_text(&styled, &mut Widths, &runs, 100_000, runs[0].style).unwrap();
            assert_eq!(result.lines.len(), 2);
            for line in &result.lines {
                assert_eq!(line.fragments.len(), 1, "{tabs} tabs");
                let scalars = replayed(&styled, &mut Widths, line, runs[0].style);
                assert_eq!(scalars.len(), 1 + 2 * tabs);
                // Hit-testing: every x of the line falls on one scalar,
                // a tab's on the tab's own byte.
                let mut x = 0.0;
                while x < line.width {
                    let (range, shown, _, _) = scalars
                        .iter()
                        .find(|(_, _, at, advance)| *at <= x && x < at + advance)
                        .unwrap();
                    assert_eq!(source.as_bytes()[range.start] == b'\t', *shown == '\t');
                    assert_eq!(range.len(), 1);
                    x += 4.0;
                }
            }
        }
        // Another run, another fragment: one a node, not one a tab.
        let (_, result) = wrapped(
            "<pre>a\t<b>b\tb</b>\tc\td",
            "",
            Limits::default(),
            &mut Widths,
            1000,
        );
        assert_eq!(result.lines[0].fragments.len(), 3);
    }
    /// `replay_until` tells what `replay` does up to where it breaks, and
    /// stops there: the scalars after it, which would not sum to the
    /// width, are neither measured nor checked.
    #[test]
    fn replay_until_stops_where_it_is_told() {
        let html = "<pre>abcd</pre>";
        let dom = td_html::document::parse(html).unwrap();
        let styled = StyledDocument::new(&dom, &sheets(""), html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut Metrics(64), &runs, 100, runs[0].style).unwrap();
        let fragment = &result.lines[0].fragments[0];
        let mut all = Vec::new();
        replay(&styled, &mut Metrics(64), fragment, runs[0].style, |r| {
            all.push((r.range, r.pen))
        })
        .unwrap();
        let mut told = Vec::new();
        replay_until(&styled, &mut Metrics(64), fragment, runs[0].style, |r| {
            told.push((r.range, r.pen));
            if told.len() == 2 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
        assert_eq!(told, all[..2]);
        // Metrics that would be refused at the end are not, stopped first.
        assert!(
            replay_until(&styled, &mut Metrics(32), fragment, runs[0].style, |_| {
                ControlFlow::Break(())
            })
            .is_ok()
        );
        assert!(replay(&styled, &mut Metrics(32), fragment, runs[0].style, |_| {}).is_err());
    }
    #[test]
    fn replay_refuses_other_metrics_and_other_documents() {
        let html = "<pre>ab\tc</pre>";
        let dom = td_html::document::parse(html).unwrap();
        let styled = StyledDocument::new(&dom, &sheets(""), html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut Metrics(64), &runs, 100, runs[0].style).unwrap();
        let fragment = &result.lines[0].fragments[0];
        assert_eq!(
            replayed(&styled, &mut Metrics(64), &result.lines[0], runs[0].style),
            [
                (0..1, 'a', 0.0, 1.0),
                (1..2, 'b', 1.0, 1.0),
                (2..3, '\t', 2.0, 6.0),
                (3..4, 'c', 8.0, 1.0)
            ]
        );
        // Advances that cannot sum to the width are refused; a first tab
        // takes up what it can, so a tab can hide wider ones.
        assert!(matches!(
            replay(&styled, &mut Metrics(32), fragment, runs[0].style, |_| {}),
            Err(Error::Invalid)
        ));
        let (dom, plain) = wrapped("<pre>ab", "", Limits::default(), &mut Metrics(64), 100);
        let plain_styled = StyledDocument::new(&dom, &sheets(""), 7, Limits::default()).unwrap();
        assert!(matches!(
            replay(
                &plain_styled,
                &mut Metrics(128),
                &plain.lines[0].fragments[0],
                plain.lines[0].fragments[0].style,
                |_| {}
            ),
            Err(Error::Invalid)
        ));
        let mut other = fragment.clone();
        other.range = 0..9;
        assert!(matches!(
            replay(&styled, &mut Metrics(64), &other, runs[0].style, |_| {}),
            Err(Error::Invalid)
        ));
        // A width that leaves the first tab nothing, or more than an
        // interval, is no layout's.
        for width in [3.0, 12.0] {
            let mut other = fragment.clone();
            other.width = width;
            assert!(matches!(
                replay(&styled, &mut Metrics(64), &other, runs[0].style, |_| {}),
                Err(Error::Invalid)
            ));
        }
        let mut other = fragment.clone();
        other.width = 11.0;
        assert!(replay(&styled, &mut Metrics(64), &other, runs[0].style, |_| {}).is_ok());
    }
    #[test]
    fn lines_past_the_scalar_bound_are_cut_or_broken_never_refused() {
        let four = Limits {
            line_scalars: 4,
            ..Limits::default()
        };
        // (html, css, lines, cut lines, the first cut's byte)
        for (html, css, want, cut, first) in [
            // A line that does not wrap is cut to its end.
            ("<pre>aaaaaa\nbb", "", vec!["aaaa", "bb"], 1, Some(4)),
            ("<pre>a\taaaa\tb", "", vec!["a\taa"], 1, Some(4)),
            (
                "<p>aaaaaa bb",
                "p{white-space:nowrap}",
                vec!["aaaa"],
                1,
                Some(4),
            ),
            // Spaces alone would have hung: dropped, not counted a cut.
            ("<pre>aaaa  \t\nb", "", vec!["aaaa", "b"], 0, None),
            ("<pre>aaaa  b\nc", "", vec!["aaaa", "c"], 1, Some(4)),
            // A line that wraps breaks at the bound instead.
            (
                "<pre>aaaaaaaaaa",
                "pre{white-space:pre-wrap}",
                vec!["aaaa", "aaaa", "aa"],
                0,
                None,
            ),
            ("<p>aaaaaaaaaa", "", vec!["aaaa", "aaaa", "aa"], 0, None),
            (
                "<pre>          x",
                "pre{white-space:pre-wrap}",
                vec!["x"],
                0,
                None,
            ),
            // A wrap opportunity ends a cut line.
            (
                "<p><span>aaaaaa</span> bb",
                "span{white-space:nowrap}",
                vec!["aaaa", "bb"],
                1,
                Some(4),
            ),
        ] {
            let (dom, result) = wrapped(html, css, four, &mut Metrics(0), 100);
            let styled = StyledDocument::new(&dom, &sheets(css), html.len(), four).unwrap();
            let lines: Vec<_> = result.lines.iter().map(|l| shown(&styled, l)).collect();
            assert_eq!(lines, want, "{html}");
            assert_eq!(result.cuts.lines, cut, "{html}");
            assert_eq!(result.cuts.first.map(|c| c.offset), first, "{html}");
            if let Some(cut) = result.cuts.first {
                let text = dom.node(cut.node).unwrap().text().unwrap();
                // The cut's place is the first scalar no fragment holds.
                assert!(text.is_char_boundary(cut.offset));
                for line in &result.lines {
                    for f in &line.fragments {
                        assert!(f.node != cut.node || !f.range.contains(&cut.offset));
                    }
                }
            }
        }
        // At the default bound: pre cuts both lines; pre-wrap wraps the
        // first, and its run of spaces past the bound hangs, unrefused.
        let html = format!("<pre>{}\n{}x", "a".repeat(70_000), " ".repeat(70_000));
        for (css, cut, last) in [("", 2, ""), ("pre{white-space:pre-wrap}", 0, "x")] {
            let (dom, result) = wrapped(&html, css, Limits::default(), &mut Metrics(64), 1000);
            assert_eq!(result.cuts.lines, cut);
            let styled =
                StyledDocument::new(&dom, &sheets(css), html.len(), Limits::default()).unwrap();
            let shown = shown(&styled, result.lines.last().unwrap());
            assert_eq!(shown.trim_start_matches(' '), last);
        }
    }
    /// One pixel a scalar, but `m`, three.
    struct Glyphs;
    impl FontMetrics for Glyphs {
        fn advance(&mut self, _: &ComputedStyle, c: char) -> u32 {
            if c == 'm' {
                3 * UNIT
            } else {
                UNIT
            }
        }
        fn line(&mut self, _: &ComputedStyle) -> FontLine {
            FontLine {
                height: 20 * UNIT,
                baseline: 15 * UNIT,
            }
        }
    }
    #[test]
    fn a_full_or_cut_line_ends_at_a_wrap_opportunity_rather_than_dropping() {
        let four = Limits {
            line_scalars: 4,
            ..Limits::default()
        };
        // (html, css, width, lines, cut lines, the first cut's byte)
        for (html, css, width, want, cut, first) in [
            // A space dropped past a cut is a wrap opportunity: the runs
            // that do not wrap after it start a new line, not lost.
            (
                "<p><i>aaaaaa</i> <i>bb</i> <i>cc</i> dd</p>",
                "i{white-space:nowrap}",
                400,
                vec!["aaaa", "bb", "cc", "dd"],
                1,
                Some(4),
            ),
            // A full line's trailing preserved spaces hang; the run that
            // does not wrap after them starts the next line, uncut.
            (
                "<div>a     <i>XYZ</i> end</div>",
                "div{white-space:pre-wrap}i{white-space:nowrap}",
                40,
                vec!["a", "XYZ", "end"],
                0,
                None,
            ),
            // A full line breaks at its last opportunity, so the tail
            // that moves keeps its room and is cut only when full again.
            (
                "<p>x <i>aaaam</i>",
                "i{white-space:nowrap}",
                5,
                vec!["x", "aaaa"],
                1,
                Some(4),
            ),
            // The same before a space: the space follows the tail.
            (
                "<p>x <i>aa</i><b> a</b>",
                "i{white-space:nowrap}b{white-space:pre}",
                100,
                vec!["x", "aa a"],
                0,
                None,
            ),
        ] {
            let (dom, result) = wrapped(html, css, four, &mut Glyphs, width);
            let styled = StyledDocument::new(&dom, &sheets(css), html.len(), four).unwrap();
            let lines: Vec<_> = result.lines.iter().map(|l| shown(&styled, l)).collect();
            assert_eq!(lines, want, "{html}");
            assert_eq!(result.cuts.lines, cut, "{html}");
            assert_eq!(result.cuts.first.map(|c| c.offset), first, "{html}");
            // A counted cut names a place in a line it did not lay.
            if let Some(cut) = result.cuts.first {
                for line in &result.lines {
                    for f in &line.fragments {
                        assert!(f.node != cut.node || f.range.end <= cut.offset);
                    }
                }
            }
        }
        // At the default bound, a preserved run of spaces past it, then a
        // run that does not wrap.
        let html = format!("<div>a{}<i>XYZ</i>", " ".repeat(65_540));
        let css = "div{white-space:pre-wrap}i{white-space:nowrap}";
        let (dom, result) = wrapped(&html, css, Limits::default(), &mut Glyphs, 1280);
        let styled =
            StyledDocument::new(&dom, &sheets(css), html.len(), Limits::default()).unwrap();
        let lines: Vec<_> = result.lines.iter().map(|l| shown(&styled, l)).collect();
        assert_eq!(lines, ["a", "XYZ"]);
        assert_eq!(result.cuts, Cuts::default());
        // A bound of zero is clamped to one: every line makes progress.
        let zero = Limits {
            line_scalars: 0,
            ..Limits::default()
        };
        let (dom, result) = wrapped("<p>ab", "p{white-space:nowrap}", zero, &mut Glyphs, 10);
        let styled = StyledDocument::new(&dom, &sheets(""), 5, zero).unwrap();
        assert_eq!(styled.limits().line_scalars, 1);
        assert_eq!(shown(&styled, &result.lines[0]), "a");
        assert_eq!(result.cuts.lines, 1);
    }
    #[test]
    fn the_block_sets_the_tab_interval_with_its_letter_spacing() {
        // Each scalar 1 px and 1 px apart: a space 2 px, stops every 16.
        let css = "pre{letter-spacing:1px}";
        let (_, result) = wrapped("<pre>a\tb", css, Limits::default(), &mut Metrics(64), 100);
        assert_eq!(result.lines[0].width, 18.0);
        // The tab a moved tail holds meets the same stops again.
        let css = "p{overflow-wrap:break-word;letter-spacing:1px}span{white-space:pre}";
        let html = "<p>a <span>b\tc</span>d";
        let (_, result) = wrapped(html, css, Limits::default(), &mut Metrics(64), 18);
        assert_eq!(result.lines.len(), 3);
        assert_eq!(result.lines[1].width, 18.0);
    }
    #[test]
    fn replay_finds_a_stop_for_a_fragment_starting_off_one() {
        let html = "<pre>a<b>b\tc\td</b></pre>";
        let dom = td_html::document::parse(html).unwrap();
        let styled = StyledDocument::new(&dom, &sheets(""), html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut Widths, &runs, 1000, runs[0].style).unwrap();
        let line = &result.lines[0];
        assert_eq!(line.fragments.len(), 2);
        let scalars = replayed(&styled, &mut Widths, line, runs[0].style);
        let at: Vec<_> = scalars.iter().map(|s| (s.1, s.2, s.3)).collect();
        assert_eq!(
            at,
            [
                ('a', 0.0, 8.0),
                ('b', 8.0, 8.0),
                ('\t', 16.0, 48.0),
                ('c', 64.0, 8.0),
                ('\t', 72.0, 56.0),
                ('d', 128.0, 8.0)
            ]
        );
    }
    /// Source past MAX_FRAGMENT_SCALARS starts another fragment, which
    /// replays as one would have: a tab that starts it meets its stop.
    #[test]
    fn a_long_run_is_laid_as_fragments_that_replay_as_one() {
        let most = crate::MAX_FRAGMENT_SCALARS;
        let html = format!("<pre>{}\tb\tc</pre>", "a".repeat(most));
        let dom = td_html::document::parse(&html).unwrap();
        let styled = StyledDocument::new(&dom, &sheets(""), html.len(), Limits::default()).unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut Widths, &runs, 100_000, runs[0].style).unwrap();
        let line = &result.lines[0];
        assert_eq!(line.fragments.len(), 2);
        assert_eq!(
            line.fragments[1].range.start - line.fragments[0].range.start,
            most
        );
        let scalars = replayed(&styled, &mut Widths, line, runs[0].style);
        let at: Vec<_> = scalars.iter().skip(most).map(|s| (s.1, s.2, s.3)).collect();
        let pen = 8.0 * most as f64;
        assert_eq!(
            at,
            [
                ('\t', pen, 64.0),
                ('b', pen + 64.0, 8.0),
                ('\t', pen + 72.0, 56.0),
                ('c', pen + 128.0, 8.0)
            ]
        );
    }
    #[test]
    fn mixed_modes_preserve_break_eligibility_and_space_identity() {
        for (html, css, width, want) in [
            (
                "<p><span>a b</span>c",
                "p{overflow-wrap:break-word}span{white-space:nowrap}",
                2,
                vec!["a b", "c"],
            ),
            (
                "<p>a <span>b c</span>d",
                "p{overflow-wrap:break-word}span{white-space:nowrap}",
                3,
                vec!["a", "b c", "d"],
            ),
            (
                "<p>a <span>bcd</span>",
                "span{white-space:nowrap}",
                4,
                vec!["a", "bcd"],
            ),
            (
                "<p><span>a b</span>c",
                "p{overflow-wrap:break-word}span{white-space:pre}",
                2,
                vec!["a b", "c"],
            ),
            (
                "<p><span>  </span> b",
                "span{white-space:pre-wrap}",
                10,
                vec!["   b"],
            ),
        ] {
            let dom = td_html::document::parse(html).unwrap();
            let styled =
                StyledDocument::new(&dom, &sheets(css), html.len(), Limits::default()).unwrap();
            let runs = runs(&styled);
            let result = wrap_text(&styled, &mut Metrics(64), &runs, width, runs[0].style).unwrap();
            assert_eq!(
                result
                    .lines
                    .iter()
                    .map(|l| shown(&styled, l))
                    .collect::<Vec<_>>(),
                want,
                "{html}"
            );
        }
    }
    #[test]
    fn preserved_newline_contributes_its_own_font_metrics() {
        struct SizedMetrics;
        impl FontMetrics for SizedMetrics {
            fn advance(&mut self, s: &ComputedStyle, _: char) -> u32 {
                (s.font_size() * 32.0) as u32
            }
            fn line(&mut self, s: &ComputedStyle) -> FontLine {
                FontLine {
                    height: (s.font_size() * 64.0) as u32,
                    baseline: (s.font_size() * 48.0) as u32,
                }
            }
        }
        let html = "<p>x<span>&#10;</span>y";
        let dom = td_html::document::parse(html).unwrap();
        let styled = StyledDocument::new(
            &dom,
            &sheets("span{white-space:pre;font-size:100px}"),
            html.len(),
            Limits::default(),
        )
        .unwrap();
        let runs = runs(&styled);
        let result = wrap_text(&styled, &mut SizedMetrics, &runs, 1000, runs[0].style).unwrap();
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.lines[0].height, 100.0);
        assert_eq!(result.lines[1].height, 16.0);
        assert_eq!(result.lines[1].y, 100.0);
    }
}
