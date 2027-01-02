//! A page's styled document and its layouts (td-web/DESIGN.md §10, "Pipeline and
//! threads", "Painting" and "Places"): td-layout's styled document over a
//! tree, with td-web's per-box tables, and a layout with what td-web
//! indexes over it. Each is immutable once made and shared between the
//! window thread and the render thread. A view can carry private
//! positions for inner scroll bars over the shared layout.

mod scroll;
mod scroll_target;
use core::sync::atomic::{AtomicBool, Ordering};
pub use scroll::{BoxPosition, ScrollPort};
use td_math::f64 as math;

use crate::backdrop;
use crate::faces::PageFonts;
use crate::fonts::Measure;
use crate::inline::{Blank, FitCopy, Inline, Set};
use crate::sheets::{Bases, Omitted, SheetBase};
use crate::stack::keyword;
use crate::tree::{Tree, NONE};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetVec};
use td_css::fonts::FontFace;
use td_css::selectors::PseudoElement;
use td_css::values::{ComputedValue, Property};
use td_css::{ComputedStyle, StyleSet};
use td_font::prose::TextFamily;
use td_html::document::NodeId;
use td_layout::block::{layout_with_budget, BoxGeometry, IntrinsicSize, Layout, Rect, Request};
use td_layout::inline::{FontMetrics, Line, UNIT};
use td_layout::{BoxKind, BoxNode, Error, Limits, StyleId, StyledDocument, TableRole};
use td_pixels::Fitted;

/// Lines, boxes and markers an index by height spans together.
pub const CHUNK: usize = 64;
/// The most scalars of an image's `alt` text measured for its size.
pub const MAX_ALT_SCALARS: usize = 256;

pub const UNDERLINE: u8 = 1;
pub const OVERLINE: u8 = 2;
pub const LINE_THROUGH: u8 = 4;
const SELECT_NONE: u8 = 8;
const SELECT_ALL: u8 = 16;
const SELECT_MASK: u8 = SELECT_NONE | SELECT_ALL;

/// What a layout is made for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Want {
    /// The viewport in CSS px.
    pub width: f64,
    pub height: f64,
    /// The window scale and independent magnification of the page.
    pub scale: u8,
    pub zoom: td_layout::viewport::Zoom,
    pub body: TextFamily,
    /// With the page's own sheets and `style` attributes; `F9` clears it.
    pub styles: bool,
    /// The host palette's preferred CSS colour scheme.
    pub dark: bool,
    /// The page's inline pictures come by its last settle, which it lays
    /// at their size (td-web/DESIGN.md §10, "Subresources").
    pub pictures: u32,
}

impl Want {
    pub fn density(self) -> f64 {
        self.zoom.density(i64::from(self.scale.max(1)))
    }

    pub fn environment(self) -> td_css::conditions::Environment {
        td_css::conditions::Environment {
            resolution_dppx: self.density(),
            color_scheme: if self.dark {
                td_css::conditions::ColorScheme::Dark
            } else {
                td_css::conditions::ColorScheme::Light
            },
            ..crate::sheets::environment(self.width, self.height, u32::from(self.scale))
        }
    }
}

/// A tree styled: td-layout's styled document, its environment, and
/// td-web's tables over its boxes.
pub struct Styled {
    tree: BudgetShared<Tree>,
    styled: BudgetShared<StyledDocument<'static>>,
    cascade: BudgetShared<Cascade>,
    /// The viewport used at cascade time. A height-only relayout
    /// can have a newer viewport than its shared style set.
    pub(crate) cascade_for: Option<Want>,
    /// Laid with the page's own sheets and attributes.
    pub own: bool,
    pub omitted: Omitted,
    /// The page's own sheets or attributes set a colour.
    pub coloured: bool,
    /// Some box is less than opaque (`opacity`), so paint composes every
    /// colour through the groups it lies in.
    pub translucent: bool,
}

struct Cascade {
    hover: bool,
    active: bool,
    within: bool,
    placeholder: bool,
    target: bool,
    focus: bool,
    /// Each node's first box, by node index; `NONE` for none.
    node_box: BudgetVec<u32>,
    /// Each box's propagated decorations and used selection policy.
    decorations: BudgetVec<u8>,
    /// Each sheet of its style set's base, by index, for the URLs its
    /// background images name.
    bases: BudgetVec<SheetBase>,
    /// The `@font-face` rules of its sheets with a source td reads, at
    /// most `faces::MAX_RULES`, in cascade order; none without its own
    /// styles.
    rules: BudgetVec<FontFace>,
    omitted_fonts: (usize, Option<td_alloc::BudgetString>),
}

/// A style's `opacity` as an alpha: 255 opaque, 0 clear.
pub(crate) fn opacity(style: &ComputedStyle) -> u8 {
    match style.get(Property::Opacity) {
        Some(ComputedValue::Number(n)) => math::round(n.clamp(0.0, 1.0) * 255.0) as u8,
        _ => 255,
    }
}

/// How far a box's outer shadows that show reach above and below its
/// border box, in CSS px: each offset and spread, three deviations of
/// its blur and a device pixel's coverage more.
pub(crate) fn shadow_reach(style: &ComputedStyle) -> (f64, f64) {
    let Some(ComputedValue::Shadows(shadows)) = style.get(Property::BoxShadow) else {
        return (0.0, 0.0);
    };
    shadows
        .iter()
        .filter(|s| !s.inset && s.color.alpha > 0)
        .fold((0.0f64, 0.0f64), |(above, below), s| {
            let reach = 1.5 * s.blur + s.spread.max(0.0) + 1.0;
            (above.max(reach - s.y), below.max(reach + s.y))
        })
}

/// Whether `style` is laid but not shown: `visibility: hidden` or
/// `collapse`.
pub(crate) fn invisible(styled: &Styled, style: StyleId) -> bool {
    matches!(
        styled
            .style(style)
            .and_then(|s| s.get(Property::Visibility)),
        Some(ComputedValue::Keyword("hidden" | "collapse"))
    )
}

/// Whether `style`'s background colour draws anything.
fn background_shown(style: &ComputedStyle) -> bool {
    match style.get(Property::BackgroundColor) {
        Some(ComputedValue::Color(c)) => c.alpha != 0,
        Some(ComputedValue::Keyword(k)) if k.eq_ignore_ascii_case("currentcolor") => {
            style.color().alpha != 0
        }
        _ => false,
    }
}

/// Whether `style`'s background image lists a gradient, which paints
/// over its padding box. Its URL layers do not count: a picture may be
/// translucent, lie in a corner, or not have come.
fn background_gradient(style: &ComputedStyle) -> bool {
    matches!(
        style.get(Property::BackgroundImage),
        Some(ComputedValue::Images(images)) if crate::paint::lists_gradient(images)
    )
}

/// Whether box `g` is a control's pointed at and shown by its box: a
/// block-level replaced control's, or a `button` element's own, not one
/// its `::before` or `::after` lays, whose geometry names it too.
pub(crate) fn boxed_control(tree: &Tree, g: &BoxGeometry) -> bool {
    let document = tree.document();
    if g.pseudo.is_some() {
        false
    } else if g.replaced {
        crate::controls::is_control(document, g.node)
    } else {
        crate::controls::is_button(document, g.node) || tree.is_summary(g.node)
    }
}

fn decorations_of(style: Option<&ComputedStyle>) -> u8 {
    match style.and_then(|style| style.get(Property::TextDecoration)) {
        Some(ComputedValue::Decoration(d)) => {
            (u8::from(d.underline) * UNDERLINE)
                | (u8::from(d.overline) * OVERLINE)
                | (u8::from(d.line_through) * LINE_THROUGH)
        }
        _ => 0,
    }
}

impl Styled {
    /// `tree` cascaded with `set` under `limits`, its tables in `page`;
    /// `bases` the set's sheets' (`sheets::compile`).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tree: BudgetShared<Tree>,
        set: &StyleSet,
        bases: &Bases,
        input_bytes: usize,
        limits: Limits<'_>,
        omitted: Omitted,
        coloured: bool,
        page: &Budget,
    ) -> Result<Self, Error> {
        let own = limits.style_attributes;
        let mut kept = td_alloc::BudgetVec::with_capacity(page, bases.len())?;
        for at in 0..bases.len() {
            kept.try_push(bases.of(Some(at)))?;
        }
        let bases = kept;
        let mut rules = BudgetVec::new(page)?;
        let mut omitted_fonts = (0, None);
        if own {
            let (count, name) = set.omitted_fonts();
            omitted_fonts = (
                count,
                name.map(|s| td_alloc::BudgetString::copy(page, s))
                    .transpose()?,
            );
            let readable = set.font_faces().iter().filter(|face| {
                face.sources()
                    .iter()
                    .any(|source| crate::faces::readable(source.format()))
            });
            for face in readable {
                rules.try_push(face.try_clone()?)?;
            }
        }
        let limits = Limits {
            canvas: tree.canvases.is_some(),
            ..limits
        };
        use td_css::selectors::State;
        let markup = tree.source() == crate::tree::Source::Markup;
        let hover = markup && set.uses_state(State::Hover);
        let active = markup && set.uses_state(State::Active);
        let within = markup && set.uses_state(State::FocusWithin);
        let placeholder = markup && set.uses_state(State::PlaceholderShown);
        let focus = within
            || markup && (set.uses_state(State::Focus) || set.uses_state(State::FocusVisible));
        let target = markup && !tree.scripting && set.uses_state(State::Target);
        let state = (tree.disclosures() || hover || active || focus || target || placeholder)
            .then_some(&*tree as &dyn td_layout::StateProvider);
        let styled = StyledDocument::shared_with_state(
            tree.shared()?,
            set,
            input_bytes,
            limits,
            state,
            page,
        )?;
        let mut node_box = BudgetVec::filled(page, tree.document().len(), NONE)?;
        let boxes = styled.boxes();
        let mut decorations = td_alloc::BudgetVec::with_capacity(page, boxes.len())?;
        let mut translucent = false;
        for (index, b) in boxes.iter().enumerate() {
            if let Some(slot) = node_box.get_mut(b.node.index()) {
                if *slot == NONE {
                    *slot = u32::try_from(index).unwrap_or(NONE);
                }
            }
            let inherited = b
                .parent
                .and_then(|parent| decorations.get(parent.index()).copied())
                .unwrap_or(0);
            let style = styled.style(b.style);
            translucent |= style.is_some_and(|s| opacity(s) < 255);
            let selection = match style.and_then(|s| s.get(Property::UserSelect)) {
                Some(ComputedValue::Keyword("none")) => SELECT_NONE,
                Some(ComputedValue::Keyword("all")) => SELECT_ALL,
                Some(ComputedValue::Keyword("text")) => 0,
                _ => inherited & SELECT_MASK,
            };
            decorations.try_push((inherited & !SELECT_MASK) | decorations_of(style) | selection)?;
        }
        Ok(Self {
            tree,
            cascade_for: None,
            styled: BudgetShared::new(page, styled)?,
            cascade: BudgetShared::new(
                page,
                Cascade {
                    hover,
                    active,
                    within,
                    placeholder,
                    target,
                    focus,
                    node_box,
                    decorations,
                    bases,
                    rules,
                    omitted_fonts,
                },
            )?,
            own,
            omitted,
            coloured,
            translucent,
        })
    }

    pub fn omitted_fonts(&self) -> (usize, Option<&str>) {
        (
            self.cascade.omitted_fonts.0,
            self.cascade.omitted_fonts.1.as_deref(),
        )
    }

    /// The `@font-face` rules of its sheets with a source td reads.
    pub fn font_rules(&self) -> &[FontFace] {
        &self.cascade.rules
    }

    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    pub fn styled(&self) -> &StyledDocument<'static> {
        &self.styled
    }

    pub fn style(&self, id: StyleId) -> Option<&ComputedStyle> {
        self.styled.style(id)
    }

    pub fn uses_target(&self) -> bool {
        self.cascade.target
    }

    pub fn scroll_margin_top(&self, node: NodeId) -> f64 {
        let margin = self
            .box_of(node)
            .and_then(|at| self.node_of(at))
            .and_then(|b| self.style(b.style))
            .and_then(|style| style.get(Property::ScrollMarginTop));
        match margin {
            Some(ComputedValue::Length(length)) => length.resolve(0.0).unwrap_or(0.0),
            _ => 0.0,
        }
    }

    pub fn uses_hover(&self) -> bool {
        self.cascade.hover
    }
    pub fn uses_active(&self) -> bool {
        self.cascade.active
    }
    pub fn uses_focus_within(&self) -> bool {
        self.cascade.within
    }
    pub fn uses_placeholder(&self) -> bool {
        self.cascade.placeholder
    }
    pub fn uses_focus(&self) -> bool {
        self.cascade.focus
    }

    /// A box by its index.
    pub fn node_of(&self, index: usize) -> Option<&BoxNode> {
        self.styled.boxes().get(index)
    }

    /// `node`'s first box's index.
    pub fn box_of(&self, node: NodeId) -> Option<usize> {
        self.tree().document().node(node)?;
        let at = *self.cascade.node_box.get(node.index())?;
        (at != NONE).then_some(at as usize)
    }

    /// The decorations a box's text draws.
    pub fn decorations(&self, index: usize) -> u8 {
        self.cascade.decorations.get(index).copied().unwrap_or(0) & !SELECT_MASK
    }

    pub(crate) fn selectable(&self, node: NodeId) -> bool {
        self.box_of(node)
            .and_then(|b| self.cascade.decorations.get(b))
            .is_none_or(|v| v & SELECT_NONE == 0)
    }

    pub(crate) fn atomic_selection(&self, node: NodeId) -> Option<NodeId> {
        let mut at = self.box_of(node)?;
        let mut root = None;
        while self
            .cascade
            .decorations
            .get(at)
            .is_some_and(|v| v & SELECT_ALL != 0)
        {
            let b = self.node_of(at)?;
            root = Some(b.node);
            let Some(parent) = b.parent else { break };
            at = parent.index();
        }
        root
    }

    /// A box's part in a table: a block whose display names one.
    pub fn table_role(&self, index: usize) -> Option<TableRole> {
        let b = self.node_of(index)?;
        if b.kind != BoxKind::Block {
            return None;
        }
        match self.style(b.style)?.get(Property::Display) {
            Some(ComputedValue::Keyword(display)) => TableRole::of(display),
            _ => None,
        }
    }

    /// The declared styled charge and td-web's own tables beside it.
    pub fn bytes(&self) -> usize {
        self.styled.charges().styled.saturating_add(
            (self.cascade.node_box.capacity() * 4)
                .saturating_add(self.cascade.decorations.capacity())
                .saturating_add(self.cascade.bases.capacity() * core::mem::size_of::<SheetBase>()),
        )
    }

    /// What the URLs sheet `sheet` of its style set declares are joined
    /// against (td-css's `Images::sheet`; none, a `style` attribute's, is
    /// the document's).
    pub fn sheet_base(&self, sheet: Option<usize>) -> SheetBase {
        sheet
            .and_then(|at| self.cascade.bases.get(at).copied())
            .unwrap_or(SheetBase::Document)
    }
}

/// A span of CSS px down the page a run of index entries' ink covers,
/// and how far any one's ink reaches above and below its own box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub top: f64,
    pub bottom: f64,
    pub above: f64,
    pub below: f64,
}

impl Span {
    const EMPTY: Self = Self {
        top: f64::INFINITY,
        bottom: f64::NEG_INFINITY,
        above: 0.0,
        below: 0.0,
    };
    fn with(self, ink: Extent) -> Self {
        Self {
            top: self.top.min(ink.top),
            bottom: self.bottom.max(ink.bottom),
            above: self.above.max(ink.above),
            below: self.below.max(ink.below),
        }
    }
    pub fn meets(self, top: f64, bottom: f64) -> bool {
        self.top < bottom && self.bottom > top
    }
    /// Whether the ink of an entry of this run whose box is `from..to`
    /// can meet `top..bottom`.
    pub fn reaches(self, from: f64, to: f64, top: f64, bottom: f64) -> bool {
        from - self.above < bottom && to + self.below > top
    }
}

/// One index entry's ink down the page, and how far it passes its box.
struct Extent {
    top: f64,
    bottom: f64,
    above: f64,
    below: f64,
}

impl Extent {
    /// Ink from `top` to `bottom` over a box from `from` to `to`.
    fn over(top: f64, bottom: f64, from: f64, to: f64) -> Self {
        Self {
            top,
            bottom,
            above: (from - top).max(0.0),
            below: (bottom - to).max(0.0),
        }
    }
}

pub use td_layout::viewport::Clip;

/// Spans of `CHUNK` entries' ink, each from `span`.
fn chunks<T>(
    items: &[T],
    memory: &Budget,
    mut span: impl FnMut(&T) -> Option<Extent>,
) -> Result<BudgetVec<Span>, BudgetError> {
    let mut out = td_alloc::BudgetVec::with_capacity(memory, items.len().div_ceil(CHUNK))?;
    for group in items.chunks(CHUNK) {
        let covered = group
            .iter()
            .filter_map(&mut span)
            .fold(Span::EMPTY, Span::with);
        out.try_push(covered)?;
    }
    Ok(out)
}

pub(crate) fn underline_offset(style: &ComputedStyle) -> Option<f64> {
    match style.get(Property::TextUnderlineOffset) {
        Some(ComputedValue::Length(value)) => value.resolve(style.font_size()),
        _ => None,
    }
}

/// A line's box, where its fills fall, and its glyphs' ink.
fn line_extent(styled: &Styled, measure: &mut Measure, scale: f64, line: &Line) -> Extent {
    let (mut top, mut bottom) = (line.y, line.y + line.height);
    for piece in line.inlines() {
        let y = line.y + piece.border.y;
        top = top.min(y);
        bottom = bottom.max(y + piece.border.height);
    }
    for (index, fragment) in line.fragments.iter().enumerate() {
        let baseline = line.y + line.text_baseline(index);
        if let Some(style) = styled.style(fragment.style) {
            let (above, below) = measure.glyph_ink(style, baseline, scale);
            top = top.min(above);
            bottom = bottom.max(below);
            if let Some(offset) = underline_offset(style) {
                let at = if fragment.generated {
                    styled.styled().generated_box(fragment).map(|id| id.index())
                } else {
                    styled.box_of(fragment.node)
                };
                if at.is_some_and(|at| styled.decorations(at) & UNDERLINE != 0) {
                    // Baseline and offset round separately, then a stroke.
                    let y = baseline + offset;
                    top = top.min(y - 2.0 / scale);
                    bottom = bottom.max(y + 1.0 + 3.0 / scale);
                }
            }
        }
    }
    for replaced in line.replaced.iter() {
        top = top.min(replaced.y);
        bottom = bottom.max(replaced.y + replaced.height);
    }
    Extent::over(top, bottom, line.y, line.y + line.height)
}

/// A marker's box and its glyphs' ink.
fn marker_extent(
    styled: &Styled,
    measure: &mut Measure,
    scale: f64,
    marker: &td_layout::list::MarkerFragment,
) -> Extent {
    let (from, to) = marker_box(marker);
    let (mut top, mut bottom) = (from, to);
    if let Some(style) = styled.style(marker.style) {
        let (above, below) = measure.glyph_ink(style, marker.baseline, scale);
        top = top.min(above);
        bottom = bottom.max(below);
    }
    Extent::over(top, bottom, from, to)
}

/// A marker's box down the page, its ink's span widened from it.
pub fn marker_box(marker: &td_layout::list::MarkerFragment) -> (f64, f64) {
    (marker.y, marker.y + marker.height.max(1.0))
}

/// The indexes of chunks of `spans` meeting `top..bottom`.
pub fn meeting(spans: &[Span], top: f64, bottom: f64) -> impl Iterator<Item = usize> + '_ {
    spans
        .iter()
        .enumerate()
        .filter(move |(_, span)| span.meets(top, bottom))
        .map(|(at, _)| at)
}

/// Element geometry in CSS pixels relative to the viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClientBox {
    pub border: Rect,
    pub client_width: f64,
    pub client_height: f64,
}

#[derive(Default)]
struct Bounds {
    first: Option<((u32, u32), Rect)>,
    span: Option<Rect>,
    area: bool,
}

fn last_rank<E>(
    tree: &Tree,
    mut last: NodeId,
    visit: &mut impl FnMut() -> Result<(), E>,
) -> Result<u32, E> {
    while let Some(child) = tree.document().node(last).and_then(|n| n.last_child()) {
        visit()?;
        last = child;
    }
    Ok(tree.rank(last))
}

impl Bounds {
    // If every box is empty the first one wins. An ::after follows
    // the last descendant, with the innermost ::after first.
    fn order<E>(
        &self,
        tree: &Tree,
        target: (NodeId, u32),
        id: NodeId,
        pseudo: Option<PseudoElement>,
        visit: &mut impl FnMut() -> Result<(), E>,
    ) -> Result<(u32, u32), E> {
        let rank = tree.rank(id);
        if !self.area && pseudo == Some(PseudoElement::After) {
            let end = if id == target.0 {
                target.1
            } else {
                last_rank(tree, id, visit)?
            };
            Ok((end, u32::MAX - rank))
        } else {
            Ok((rank, 0))
        }
    }

    fn include(&mut self, rank: (u32, u32), rect: Rect) {
        if self.first.is_none_or(|(old, _)| rank < old) {
            self.first = Some((rank, rect));
        }
        if rect.width == 0.0 && rect.height == 0.0 {
            return;
        }
        self.area |= rect.width != 0.0 && rect.height != 0.0;
        let Some(old) = &mut self.span else {
            self.span = Some(rect);
            return;
        };
        let right = (old.x + old.width).max(rect.x + rect.width);
        let bottom = (old.y + old.height).max(rect.y + rect.height);
        old.x = old.x.min(rect.x);
        old.y = old.y.min(rect.y);
        old.width = right - old.x;
        old.height = bottom - old.y;
    }

    fn rect(self) -> Rect {
        if self.area {
            self.span
        } else {
            self.first.map(|(_, r)| r)
        }
        .unwrap_or_default()
    }
}

/// A layout and what td-web indexes over it.
pub struct Laid {
    styled: BudgetShared<Styled>,
    geometry: BudgetShared<Geometry>,
    /// The containing lines and paragraph joins for nested lines.
    nesting: Option<BudgetShared<crate::text::Nesting>>,
    /// Its paint layers by stacking, on a page with a positioned or
    /// translucent box (`stack`).
    stacked: Option<BudgetShared<Stacked>>,
    pictures: BudgetShared<Pictures>,
    scroll: Option<scroll::Scrolls>,
}

struct Pictures {
    /// Each inline picture laid, fitted to its box, by node index.
    fits: BudgetVec<Fit>,
    /// The pictures whose copy was refused, for room or for `FIT_WORK`,
    /// by node index: each node's index, its box's size in device pixels
    /// and in CSS px. Each keeps its placeholder.
    short: BudgetVec<Short>,
    /// Its background pictures' layers laid, by geometry and layer, and
    /// the copies they are drawn from, for a later layout to share.
    tiles: BudgetVec<backdrop::Tile>,
    made: BudgetVec<backdrop::Made>,
}

/// Immutable layout and indices shared across paint-only updates.
pub struct Geometry {
    pub layout: Layout,
    pub want: Want,
    other_pictures: bool,
    /// Spans of the lines' ink, `CHUNK` lines each.
    line_spans: BudgetVec<Span>,
    /// Geometry in tree order, a parent before its children, with floats
    /// and inline-blocks after the boxes around them (`floats_last`).
    painted: BudgetVec<u32>,
    box_spans: BudgetVec<Span>,
    marker_spans: BudgetVec<Span>,
    /// Each geometry's clip for its content, and the geometry its
    /// nearest ancestor with one has (`NONE` for the root).
    clips: BudgetVec<Clip>,
    parents: BudgetVec<u32>,
    /// Each positioned geometry's clipping ancestor (NONE for fixed).
    outer_clips: BudgetVec<(u32, u32)>,
    /// Each node's geometry, by node index.
    node_geometry: BudgetVec<u32>,
    /// Each block-level pseudo-element's geometry, sorted by its element
    /// and which.
    pseudo_geometry: BudgetVec<PseudoGeometry>,
    /// Links that laid a fragment or replaced box, in tree order, each
    /// with the line its first lies on.
    links: BudgetVec<(NodeId, u32)>,
    /// Inline scroll targets by containing geometry and tree rank, on scripted pages only.
    scroll_pieces: BudgetVec<scroll_target::Piece>,
    /// Its links and its laid form controls, in tree order, each with
    /// its first line: td-web's focus ring.
    focusables: BudgetVec<(NodeId, u32)>,
    /// The box whose background the canvas takes, by computed values.
    canvas: Option<backdrop::Canvas>,
    /// The page's own fonts it was measured with (td-web/DESIGN.md,
    /// "Web fonts"), which a paint of it draws with.
    fonts: Option<BudgetShared<PageFonts>>,
}

impl core::ops::Deref for Laid {
    type Target = Geometry;

    fn deref(&self) -> &Geometry {
        &self.geometry
    }
}

/// Where layer `layer` starts in `starts`, past the last its end.
fn start(starts: &[u32], layer: usize) -> usize {
    starts.get(layer).map_or(0, |&at| at as usize)
}

/// A layered page's paint order: each geometry's layer and fading, where
/// each layer starts in `painted`, and the lines and markers by layer,
/// with their spans and where each layer starts among them.
struct Stacked {
    layers: crate::stack::Layers,
    boxes: BudgetVec<u32>,
    lines: BudgetVec<u32>,
    line_starts: BudgetVec<u32>,
    line_spans: BudgetVec<Span>,
    markers: BudgetVec<u32>,
    marker_starts: BudgetVec<u32>,
    marker_spans: BudgetVec<Span>,
}

impl Stacked {
    fn new(
        laid: &Laid,
        layers: crate::stack::Layers,
        measure: &mut Measure,
        scale: f64,
        memory: &Budget,
    ) -> Result<Self, BudgetError> {
        let count = layers.count;
        let layer = |at: Option<u32>| {
            at.and_then(|at| layers.layer.get(at as usize))
                .copied()
                .unwrap_or(0)
        };
        let inner = |at: Option<u32>| {
            at.and_then(|at| layers.inner.get(at as usize))
                .copied()
                .unwrap_or(0)
        };
        let boxes = crate::stack::starts(&laid.painted, count, memory, |&at| layer(Some(at)))?;
        let lines = &laid.layout.lines;
        let (line_order, line_starts) = crate::stack::by_layer(lines.len(), count, memory, |i| {
            inner(lines.get(i).and_then(|line| laid.line_geometry(line)))
        })?;
        let styled = laid.styled();
        let line_spans = chunks(&line_order, memory, |&i| {
            let line = lines.get(i as usize)?;
            Some(line_extent(styled, measure, scale, line))
        })?;
        let markers = &laid.layout.markers;
        let (marker_order, marker_starts) =
            crate::stack::by_layer(markers.len(), count, memory, |i| {
                inner(markers.get(i).and_then(|m| laid.geometry_of(m.item)))
            })?;
        let marker_spans = chunks(&marker_order, memory, |&i| {
            let marker = markers.get(i as usize)?;
            Some(marker_extent(styled, measure, scale, marker))
        })?;
        Ok(Self {
            layers,
            boxes,
            lines: line_order,
            line_starts,
            line_spans,
            markers: marker_order,
            marker_starts,
            marker_spans,
        })
    }
    fn bytes(&self) -> usize {
        (self.layers.layer.capacity()
            + self.layers.inner.capacity()
            + self.boxes.capacity()
            + self.lines.capacity()
            + self.line_starts.capacity()
            + self.markers.capacity()
            + self.marker_starts.capacity())
            * core::mem::size_of::<u32>()
            + (self.layers.faded.capacity() + self.layers.pinned.capacity())
                * core::mem::size_of::<bool>()
            + (self.line_spans.capacity() + self.marker_spans.capacity())
                * core::mem::size_of::<Span>()
    }
}

/// A run of an index painted in a layer: the entries' order (None for
/// the index's own), the spans of its chunks of `CHUNK`, and the range
/// of that order the layer holds.
pub struct Run<'l> {
    pub order: Option<&'l [u32]>,
    pub spans: &'l [Span],
    pub range: core::ops::Range<usize>,
    motion: Option<(&'l scroll::Scrolls, &'l [scroll::Band])>,
}

impl Run<'_> {
    /// The ranges of the run's chunks meeting `top..bottom`.
    pub fn meeting(&self, top: f64, bottom: f64) -> impl Iterator<Item = (usize, Span)> + '_ {
        let (from, to) = (self.range.start, self.range.end);
        let first = from / CHUNK;
        let last = to.div_ceil(CHUNK);
        (first..last).filter_map(move |chunk| {
            let span = *self.spans.get(chunk)?;
            let span = self
                .motion
                .map_or(span, |(s, bands)| s.span(bands, chunk, span));
            span.meets(top, bottom).then_some((chunk, span))
        })
    }
    /// The entries of chunk `chunk` the run holds, as indexes.
    pub fn entries(&self, chunk: usize) -> impl Iterator<Item = usize> + '_ {
        let from = (chunk * CHUNK).max(self.range.start);
        let to = ((chunk + 1) * CHUNK).min(self.range.end);
        (from..to).map(move |at| match self.order {
            Some(order) => order.get(at).map_or(usize::MAX, |&i| i as usize),
            None => at,
        })
    }
}

/// A refused copy still has a repaint target unless the object itself
/// is outside the representable range.
type Short = (usize, Option<((usize, usize), (f32, f32))>);

/// `painted`, in tree order with `parents` worked out over it, ordered
/// by how many floats, inline-blocks and flex and grid items each box
/// lies in, the box's own counted, then by tree order: floats and
/// inline-blocks after the in-flow boxes around them, and one within
/// another after it (CSS 2.2 appendix E paints an inline-block as an
/// inline, after the blocks' backgrounds; Flexbox 1 §5.4 and Grid 2 §9
/// paint a flex or grid item as an inline-block). A parent stays before
/// its children, as it lies in no more of them than they. With `layers`,
/// each geometry's paint layer (`stack`) orders first.
fn floats_last(
    layout: &Layout,
    styled: &StyledDocument<'static>,
    keys: &[TreeKey],
    parents: &[u32],
    layers: Option<&[u32]>,
    painted: &mut [u32],
    memory: &Budget,
) -> Result<(), BudgetError> {
    let mut depth = BudgetVec::filled(memory, layout.boxes.len(), 0u32)?;
    for &at in painted.iter() {
        let Some(geometry) = layout.boxes.get(at as usize) else {
            continue;
        };
        let parent = parents
            .get(at as usize)
            .and_then(|&up| depth.get(up as usize))
            .copied()
            .unwrap_or(0);
        let item = (styled.has_flex() || styled.has_grid())
            && parents
                .get(at as usize)
                .and_then(|&up| layout.boxes.get(up as usize))
                .is_some_and(|up| styled.is_flex_container(up) || styled.is_grid_container(up));
        if let Some(slot) = depth.get_mut(at as usize) {
            let apart = item || styled.is_float(geometry) || styled.is_inline_block(geometry);
            *slot = parent.saturating_add(u32::from(apart));
        }
    }
    painted.sort_unstable_by_key(|&at| {
        let key = keys.get(at as usize).copied().unwrap_or((NONE, 0, 0));
        let depth = depth.get(at as usize).copied().unwrap_or(0);
        let layer = layers
            .and_then(|l| l.get(at as usize))
            .copied()
            .unwrap_or(0);
        (layer, depth, key)
    });
    Ok(())
}

/// A geometry's place in tree order: its node's rank, then 0 for its own,
/// 1 for its `::before`'s and 2 for its `::after`'s, then which first.
type TreeKey = (u32, u8, u32);

/// Each geometry's `TreeKey`. An element's own geometry comes at its
/// rank, of one node's the outermost (last in postorder) first; its
/// `::before`'s just after it, before its children's, and its
/// `::after`'s after its last descendant's, the innermost of those
/// ending there first, as the pseudo-elements are its first and last
/// children (td-layout/DESIGN.md, "Generated content").
fn tree_keys(
    layout: &Layout,
    tree: &Tree,
    memory: &Budget,
) -> Result<BudgetVec<TreeKey>, BudgetError> {
    let mut keys = td_alloc::BudgetVec::with_capacity(memory, layout.boxes.len())?;
    for (at, g) in layout.boxes.iter().enumerate() {
        let at = u32::try_from(at).unwrap_or(NONE);
        keys.try_push(match g.pseudo {
            None => (tree.rank(g.node), 0, u32::MAX - at),
            Some(PseudoElement::Before) => (tree.rank(g.node), 1, u32::MAX - at),
            Some(PseudoElement::After) => (tree.rank(tree.last_within(g.node)), 2, at),
        })?;
    }
    Ok(keys)
}

/// An inline picture fitted to the box a layout lays it in: its node's
/// index, its size in device pixels and in CSS px (`Laid::laid_size`), and
/// what is drawn there.
pub struct Fit {
    node: usize,
    width: usize,
    height: usize,
    // The fitted bitmap may be larger or smaller than the laid box.
    object: (f64, f64),
    pixels: (usize, usize),
    copy: Drawn,
}

/// What a picture's box draws: the picture itself at a whole multiple of
/// its size, each pixel a square that many device pixels on a side; else
/// a copy fitted to the box, shared with a later layout that lays the
/// same picture at the same size, drawn so at the multiple `within`
/// gives, 1 for any box within td-ui's bounds.
enum Drawn {
    Scaled(BudgetShared<Inline>, usize),
    Copy(BudgetShared<FitCopy>, usize),
    /// A clear pixel (`Inline::blank`): its box is laid, nothing drawn
    /// in it and no copy of the pixel made.
    Blank(Blank),
}

/// The share of the pictures term a copy past td-ui's bounds may hold, as
/// its denominator: a quarter, so one box laid huge leaves the rest for
/// the pictures beside it (td-web/DESIGN.md §10, "Subresources").
pub const SOFT_COPY_SHARE: usize = 4;

/// The factor `within` gives a box `width` by `height` device pixels laid
/// with pictures charged to `term`: its pixels held to `SOFT_COPY_SHARE`
/// of it. A caller painting a picture again for its box paints it at the
/// box over this, or twice, four or eight times it, each side rounded up,
/// which a layout draws at that with no copy (`fit`).
pub fn copy_factor(width: usize, height: usize, term: &Budget) -> usize {
    within(width, height, term.limit() / SOFT_COPY_SHARE / 4)
}

/// The whole `factor` a copy of a box `width` by `height` device pixels,
/// each side divided by it and rounded up, is made at: 1 for a box within
/// td-ui's axis and pixel bounds; else the least that holds the copy
/// within them and to `most` pixels (a box past them is drawn from such
/// a copy, cut at its edge, each of its pixels `factor` on a side: soft,
/// where its room is had, rather than its placeholder).
fn within(width: usize, height: usize, most: usize) -> usize {
    use td_pixels::{MAX_PICTURE_AXIS, MAX_PICTURE_PIXELS};
    let pixels = |k: usize| width.div_ceil(k).saturating_mul(height.div_ceil(k));
    if width <= MAX_PICTURE_AXIS && height <= MAX_PICTURE_AXIS && pixels(1) <= MAX_PICTURE_PIXELS {
        return 1;
    }
    let most = most.clamp(1, MAX_PICTURE_PIXELS);
    // A cover fit may be much wider than its box. The number of
    // probes must not depend linearly on either side.
    let mut low = width.max(height).div_ceil(MAX_PICTURE_AXIS).max(1);
    let mut high = width.max(height).max(low);
    while low < high {
        let mid = low.midpoint(high);
        if pixels(mid) > most {
            low = mid + 1
        } else {
            high = mid
        }
    }
    low
}

/// A box's device pixels across, as a paint at `scale` places its edges:
/// each edge rounded on its own.
fn device(at: f64, size: f64, scale: f64) -> usize {
    let from = math::round(at * scale);
    let to = math::round((at + size) * scale);
    if to > from && to - from < usize::MAX as f64 {
        (to - from) as usize
    } else {
        0
    }
}

/// Concrete object size, in CSS px. A ratio-only SVG with no natural
/// dimensions uses contain sizing for the default object size.
fn object_size(mode: &str, size: (f64, f64), intrinsic: IntrinsicSize) -> (f64, f64) {
    let (w, h) = size;
    let Some(r) = intrinsic.ratio.and_then(td_layout::block::ratio_of) else {
        return size;
    };
    let contain = if w / h > r { (h * r, h) } else { (w, w / r) };
    let natural = intrinsic
        .width
        .zip(intrinsic.height)
        .map(|(x, y)| (f64::from(x) / 64.0, f64::from(y) / 64.0))
        .unwrap_or(contain);
    match mode {
        "contain" => contain,
        "cover" if w / h > r => (w, w / r),
        "cover" => (h * r, h),
        "none" => natural,
        "scale-down" if natural.0 <= w && natural.1 <= h => natural,
        "scale-down" => contain,
        _ => size,
    }
}

/// Each picture of `pictures` that `layout` lays fitted to its box, in
/// device pixels at `scale`, its inline boxes and then its block-level
/// ones: drawn scaled when the box is a whole multiple of its size, else
/// a copy `reuse` made of that picture at that size shared, else one made
/// and charged to the pictures term within `FIT_WORK` steps a layout, a
/// box past td-ui's bounds by a copy within them drawn at a multiple
/// (`within`); one refused, for room or work, left out and counted, its
/// placeholder drawn. By node index, and the steps it left.
fn fit(
    layout: &Layout,
    styled: &Styled,
    sources: (&Set, Option<&Set>),
    reuse: Option<&Laid>,
    scale: f64,
    cancel: &AtomicBool,
    memory: &Budget,
) -> Result<(BudgetVec<Fit>, BudgetVec<Short>, u64), Error> {
    let mut fits = BudgetVec::new(memory)?;
    let mut short = BudgetVec::new(memory)?;
    let (first, extra) = sources;
    let mut work = first.work().min(extra.map_or(u64::MAX, Set::work));
    // An inline-block's placeholder is no picture.
    let inline = layout
        .lines
        .iter()
        .flat_map(|line| line.replaced.iter())
        .filter(|r| !r.atomic)
        .map(|r| (r.node, r.style, r.x, r.y, r.width, r.height));
    let blocks = layout.boxes.iter().filter(|g| g.replaced).map(|g| {
        (
            g.node,
            g.style,
            g.content.x,
            g.content.y,
            g.content.width,
            g.content.height,
        )
    });
    for (node, style, x, y, w, h) in inline.chain(blocks) {
        let Some((pictures, picture)) = [Some(first), extra]
            .into_iter()
            .flatten()
            .find_map(|set| set.get(node).map(|p| (set, p)))
        else {
            continue;
        };
        if cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let index = node.index();
        if fits.iter().any(|fit: &Fit| fit.node == index)
            || short.iter().any(|&(node, ..): &Short| node == index)
        {
            continue;
        }
        let (width, height) = (device(x, w, scale), device(y, h, scale));
        if width == 0 || height == 0 {
            continue;
        }
        let outer = (width, height);
        let mode = styled
            .style(style)
            .map_or("fill", |s| keyword(s, Property::ObjectFit));
        let object = if mode == "fill" {
            (w, h)
        } else {
            object_size(mode, (w, h), pictures.intrinsic(node).unwrap_or_default())
        };
        let (ow, oh) = object;
        let (width, height) = (
            device(x + (w - ow) * 0.5, ow, scale),
            device(y + (h - oh) * 0.5, oh, scale),
        );
        // A device rectangle cannot describe a larger object. Report the
        // same missing copy as when a fit exhausts its pixel budget.
        if width == 0 || height == 0 || width > u32::MAX as usize || height > u32::MAX as usize {
            short.try_push((index, None))?;
            continue;
        }
        // Even a measured SVG needs its concrete object size on repaint.
        if let Some(blank) = picture.blank() {
            fits.try_push(Fit {
                node: index,
                width: outer.0,
                height: outer.1,
                object,
                pixels: (width, height),
                copy: Drawn::Blank(blank),
            })?;
            continue;
        }
        // A picture painted for this very box, in its pixels over a whole
        // factor rounded up, the copy's or its halvings short of work or
        // room, twice, four or eight times it, holds the box stretched
        // onto them: drawn at that factor with no copy, it is cut at the
        // box's edge by less than one of its pixels. Any other is copied.
        let factor = copy_factor(width, height, pictures.term());
        let exact = |k: usize| {
            picture.painted_for() == Some((width, height))
                && picture.picture().width == width.div_ceil(k)
                && picture.picture().height == height.div_ceil(k)
        };
        let scaled = picture.factor(width, height).or_else(|| {
            [1, 2, 4, 8]
                .into_iter()
                .filter_map(|k: usize| factor.checked_mul(k))
                .find(|&k| exact(k))
        });
        let copy = match scaled {
            Some(factor) => Drawn::Scaled(picture.try_clone()?, factor),
            None => {
                let kept = reuse
                    .and_then(|old| old.fit_of(node))
                    .filter(|old| old.pixels == (width, height))
                    .and_then(|old| match &old.copy {
                        // Another picture laid in the box, a candidate
                        // switched or one painted again, is copied anew.
                        Drawn::Copy(copy, _) if copy.from() == picture.serial() => {
                            Some(copy.try_clone())
                        }
                        Drawn::Copy(..) | Drawn::Scaled(..) | Drawn::Blank(_) => None,
                    })
                    .transpose()?;
                let made = match kept {
                    Some(copy) => Some(copy),
                    None => picture
                        .fit(
                            width.div_ceil(factor),
                            height.div_ceil(factor),
                            pictures.term(),
                            &mut work,
                            cancel,
                        )
                        .and_then(|copy| BudgetShared::new(pictures.term(), copy).ok()),
                };
                if cancel.load(Ordering::SeqCst) {
                    return Err(Error::Cancelled);
                }
                let Some(copy) = made else {
                    short.try_push((index, Some(((width, height), (ow as f32, oh as f32)))))?;
                    continue;
                };
                Drawn::Copy(copy, factor)
            }
        };
        fits.try_push(Fit {
            node: index,
            width: outer.0,
            height: outer.1,
            object,
            pixels: (width, height),
            copy,
        })?;
    }
    fits.sort_unstable_by_key(|fit| fit.node);
    short.sort_unstable_by_key(|&(node, ..)| node);
    Ok((fits, short, work))
}

/// Each image's intrinsic size: its picture's, its pixels over its
/// density in CSS px (`Inline::intrinsic`), once it has come; else its
/// `alt` text's line in its own font, none without one
/// (td-web/DESIGN.md §10, "Subresources"); a form control's, its
/// attributes' and its font's (`controls::intrinsic`). Sorted by node
/// index.
fn alt_sizes(
    styled: &Styled,
    measure: &mut impl FontMetrics,
    pictures: Option<&Set>,
    memory: &Budget,
) -> Result<BudgetVec<(usize, IntrinsicSize, Option<u32>)>, BudgetError> {
    let mut out = BudgetVec::new(memory)?;
    for b in styled.styled().boxes() {
        if b.kind != BoxKind::Image {
            continue;
        }
        let Some(style) = styled.style(b.style) else {
            continue;
        };
        let document = styled.tree().document();
        if let Some(control) = crate::controls::control(document, b.node) {
            let size = crate::controls::intrinsic(&control, document, b.node, measure, style);
            let baseline = crate::controls::own_baseline(&control, measure, style);
            out.try_push((b.node.index(), size, baseline))?;
            continue;
        }
        if let Some(size) = styled
            .tree()
            .canvases
            .as_ref()
            .and_then(|c| c.size(b.node))
            .or_else(|| pictures.and_then(|set| set.intrinsic(b.node)))
        {
            out.try_push((b.node.index(), size, None))?;
            continue;
        }
        let alt = styled.tree().alt(b.node).unwrap_or("");
        let size = if alt.is_empty() {
            IntrinsicSize {
                width: Some(0),
                height: Some(0),
                ratio: None,
            }
        } else {
            let width = alt
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_ALT_SCALARS)
                .fold(0u32, |sum, c| sum.saturating_add(measure.advance(style, c)));
            IntrinsicSize {
                width: Some(width),
                height: Some(measure.line(style).height),
                ratio: None,
            }
        };
        out.try_push((b.node.index(), size, None))?;
    }
    out.sort_unstable_by_key(|(node, ..)| *node);
    Ok(out)
}

/// The sizes `alt_sizes` gave, sorted by node, and a control's baseline,
/// as td-layout asks for them.
struct Sizes<'a>(&'a [(usize, IntrinsicSize, Option<u32>)]);

impl Sizes<'_> {
    fn of(&self, node: NodeId) -> Option<&(usize, IntrinsicSize, Option<u32>)> {
        let at = self
            .0
            .binary_search_by_key(&node.index(), |(at, ..)| *at)
            .ok()?;
        self.0.get(at)
    }
}

impl td_layout::block::IntrinsicSizes for Sizes<'_> {
    fn intrinsic(&self, node: NodeId, _: StyleId) -> Option<IntrinsicSize> {
        self.of(node).map(|&(_, size, _)| size)
    }

    fn baseline(&self, node: NodeId, _: StyleId) -> Option<u32> {
        self.of(node).and_then(|&(.., baseline)| baseline)
    }
}

/// CSS px of `units` of 1/64.
pub fn px(units: u32) -> f64 {
    f64::from(units) / f64::from(UNIT)
}

fn overflow_clips(style: &ComputedStyle) -> bool {
    [Property::OverflowX, Property::OverflowY].iter().any(|&p| {
        matches!(
            style.get(p),
            Some(ComputedValue::Keyword("hidden" | "clip"))
        )
    })
}

/// Steps of the walk up to a geometry's nearest ancestor with one between
/// reads of the cancel flag: a deep nest of elements without geometry over
/// many boxes makes the walk long.
const WALK_INTERVAL: usize = 4096;

/// Each node's geometry, and each geometry's clip and nearest ancestor
/// geometry.
struct Ancestry {
    node_geometry: BudgetVec<u32>,
    pseudo_geometry: BudgetVec<PseudoGeometry>,
    clips: BudgetVec<Clip>,
    parents: BudgetVec<u32>,
    outer_clips: BudgetVec<(u32, u32)>,
}

/// A pseudo-element's geometry: its element's node index, 0 for
/// `::before` and 1 for `::after`, and the geometry's index.
type PseudoGeometry = (u32, u8, u32);

fn pseudo_key(node: NodeId, pseudo: PseudoElement) -> (u32, u8) {
    let node = u32::try_from(node.index()).unwrap_or(NONE);
    (node, u8::from(pseudo == PseudoElement::After))
}

/// `Ancestry` over `layout`, its geometry visited in tree order
/// (`painted`), reading `cancelled` at the first step of the walk and
/// every `WALK_INTERVAL` after.
fn ancestry(
    layout: &Layout,
    styled: &Styled,
    painted: &[u32],
    mut cancelled: impl FnMut() -> bool,
    memory: &Budget,
) -> Result<Ancestry, Error> {
    let tree = styled.tree();
    let count = layout.boxes.len();
    let mut node_geometry = BudgetVec::filled(memory, tree.document().len(), NONE)?;
    let mut pseudo_geometry = BudgetVec::new(memory)?;
    let mut clips = BudgetVec::filled(memory, count, Clip::NONE)?;
    let mut parents = BudgetVec::filled(memory, count, NONE)?;
    let mut outer_clips = BudgetVec::new(memory)?;
    let mut steps = 0usize;
    let mut tick = || {
        let read = steps.is_multiple_of(WALK_INTERVAL);
        steps = steps.wrapping_add(1);
        if read && cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    };
    for &at in painted {
        tick()?;
        let Some(geometry) = layout.boxes.get(at as usize) else {
            continue;
        };
        // The nearest ancestor element with geometry, already visited: a
        // pseudo-element's own element's first, which it lies in.
        let mut parent = NONE;
        let mut up = if geometry.pseudo.is_some() {
            Some(geometry.node)
        } else {
            tree.document().node(geometry.node).and_then(|n| n.parent())
        };
        while let Some(node) = up {
            tick()?;
            let found = node_geometry.get(node.index()).copied().unwrap_or(NONE);
            if found != NONE {
                parent = found;
                break;
            }
            up = tree.document().node(node).and_then(|n| n.parent());
        }
        // A node's geometry is its own; a pseudo-element's is kept apart,
        // where a line its box lays finds its clip and ground.
        match geometry.pseudo {
            None => {
                if let Some(slot) = node_geometry.get_mut(geometry.node.index()) {
                    if *slot == NONE {
                        *slot = at;
                    }
                }
            }
            Some(pseudo) => {
                let (node, which) = pseudo_key(geometry.node, pseudo);
                pseudo_geometry.try_push((node, which, at))?;
            }
        }
        // An absolutely positioned box is clipped as its containing
        // block's content, not by the boxes between (CSS 2.2 §11.1.1); a
        // fixed one by none (td-layout/DESIGN.md §5, "Positioning").
        let position = styled
            .style(geometry.style)
            .map_or("static", |s| keyword(s, Property::Position));
        let ancestor = match position {
            "fixed" => NONE,
            "absolute" => {
                let mut up = if geometry.pseudo.is_some() {
                    Some(geometry.node)
                } else {
                    tree.document().node(geometry.node).and_then(|n| n.parent())
                };
                let mut inline = false;
                let mut found = NONE;
                while let Some(node) = up {
                    tick()?;
                    let at = node_geometry.get(node.index()).copied().unwrap_or(NONE);
                    let style = match at {
                        NONE => styled
                            .box_of(node)
                            .and_then(|b| styled.node_of(b))
                            .and_then(|b| styled.style(b.style)),
                        at => layout
                            .boxes
                            .get(at as usize)
                            .and_then(|g| styled.style(g.style)),
                    };
                    // A table cell, row or group is no containing block
                    // in td-layout, which takes the next.
                    let part = styled
                        .box_of(node)
                        .and_then(|b| styled.table_role(b))
                        .is_some_and(|r| {
                            matches!(r, TableRole::Cell | TableRole::Row | TableRole::RowGroup)
                        });
                    let positioned =
                        !part && style.is_some_and(|s| keyword(s, Property::Position) != "static");
                    if at != NONE && (positioned || inline) {
                        found = at;
                        break;
                    }
                    inline |= at == NONE && positioned;
                    up = tree.document().node(node).and_then(|n| n.parent());
                }
                found
            }
            _ => parent,
        };
        if matches!(position, "absolute" | "fixed") {
            outer_clips.try_push((at, ancestor))?;
        }
        let outer = clips.get(ancestor as usize).copied().unwrap_or(Clip::NONE);
        let own = styled
            .style(geometry.style)
            .is_some_and(overflow_clips)
            .then(|| {
                let b = geometry.border;
                let w = geometry.border_widths;
                Clip {
                    left: (b.x + w.left) as f32,
                    top: (b.y + w.top) as f32,
                    right: (b.x + b.width - w.right) as f32,
                    bottom: (b.y + b.height - w.bottom) as f32,
                }
            });
        if let Some(slot) = clips.get_mut(at as usize) {
            *slot = own.map_or(outer, |own| outer.meet(own));
        }
        if let Some(slot) = parents.get_mut(at as usize) {
            *slot = parent;
        }
    }
    pseudo_geometry.sort_unstable();
    outer_clips.sort_unstable_by_key(|&(at, _)| at);
    Ok(Ancestry {
        node_geometry,
        pseudo_geometry,
        clips,
        parents,
        outer_clips,
    })
}

impl Laid {
    /// Restrict refreshes to author layouts with no ordinary picture
    /// candidates or host-supplied picture set.
    fn can_refresh(&self) -> bool {
        self.tree().scripting
            && self.styled.own
            && self.want.styles
            && self.tree().pictures().is_empty()
            && !self.other_pictures
            && self.want.pictures == 0
    }

    pub fn can_refit_canvases(&self) -> bool {
        self.can_refresh() && self.tree().canvases.is_some()
    }

    pub fn can_refresh_text(&self) -> bool {
        self.can_refresh()
            && !self.styled.uses_placeholder()
            && self.tree().canvases.is_none()
            && self.styled.cascade_for == Some(self.want)
    }

    pub fn can_refresh_controls(&self) -> bool {
        self.can_refresh()
            && !self.styled.uses_placeholder()
            && self.tree().canvases.is_none()
            && self.tree().has_public_inputs()
    }

    pub(crate) fn refresh_controls<'a>(
        &self,
        page: &Budget,
        read: impl FnMut(NodeId) -> Option<(crate::controls::Public<'a>, bool)>,
    ) -> Result<Self, Error> {
        if !self.can_refresh_controls() {
            return Err(Error::Invalid);
        }
        let tree = self.tree().refresh_controls(page, read)?;
        self.with_geometry(page, tree, BudgetVec::new(page)?)
    }

    /// Only the bitmap set changes. Keep all fits within this frame's
    /// own term, including copies for canvases that did not change.
    pub(crate) fn refit_canvases<'a>(
        &self,
        page: &Budget,
        cancel: &AtomicBool,
        work: u64,
        read: impl FnMut(NodeId) -> Option<crate::canvas::Canvas<'a>>,
    ) -> Result<Self, Error> {
        if !self.can_refit_canvases() {
            return Err(Error::Invalid);
        }
        let tree = self.tree().refresh_pixels(page, work, read)?;
        let surfaces = tree.canvases.as_ref().ok_or(Error::Invalid)?;
        let scale = self.want.density();
        let (fits, short, _) = match surfaces.painted.as_ref() {
            Some(set) => fit(
                &self.layout,
                self.styled(),
                (set, None),
                None,
                scale,
                cancel,
                page,
            )?,
            None => (BudgetVec::new(page)?, BudgetVec::new(page)?, 0),
        };
        if !short.is_empty() {
            return Err(Error::Limit("canvas fit"));
        }
        self.with_geometry(page, tree, fits)
    }

    fn with_geometry(
        &self,
        page: &Budget,
        tree: Tree,
        fits: BudgetVec<Fit>,
    ) -> Result<Self, Error> {
        let styled = self.with_tree(
            page,
            BudgetShared::new(page, tree)?,
            self.styled.styled.try_clone()?,
        )?;
        self.reuse_layout(page, styled, fits)
    }

    fn with_tree(
        &self,
        page: &Budget,
        tree: BudgetShared<Tree>,
        styled: BudgetShared<StyledDocument<'static>>,
    ) -> Result<BudgetShared<Styled>, Error> {
        let styled = Styled {
            tree,
            styled,
            cascade: self.styled.cascade.try_clone()?,
            cascade_for: self.styled.cascade_for,
            own: self.styled.own,
            omitted: self.styled.omitted,
            coloured: self.styled.coloured,
            translucent: self.styled.translucent,
        };
        Ok(BudgetShared::new(page, styled)?)
    }

    fn reuse_layout(
        &self,
        page: &Budget,
        styled: BudgetShared<Styled>,
        fits: BudgetVec<Fit>,
    ) -> Result<Self, Error> {
        Ok(Self {
            styled,
            geometry: self.geometry.try_clone()?,
            nesting: self
                .nesting
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            stacked: self
                .stacked
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            pictures: BudgetShared::new(
                page,
                Pictures {
                    fits,
                    short: BudgetVec::new(page)?,
                    tiles: BudgetVec::new(page)?,
                    made: BudgetVec::new(page)?,
                },
            )?,
            scroll: None,
        })
    }

    /// A narrow proof that all original line breaks and source ranges
    /// still apply. Text is measured one scalar at a time, with ink
    /// bounds taken from the style. Never compare cached widths alone.
    fn same_metrics(
        &self,
        measure: &mut Measure,
        id: NodeId,
        before: &str,
        after: &str,
        changes: &mut usize,
    ) -> bool {
        let Some(text) = self
            .styled
            .box_of(id)
            .and_then(|index| self.styled.node_of(index))
        else {
            return false;
        };
        if text.kind != BoxKind::Text
            || text.pseudo.is_some()
            || text.node != id
            || before.len() != after.len()
        {
            return false;
        }
        let Some(style) = self.styled.style(text.style) else {
            return false;
        };
        // Equal raw advances need not survive case conversion.
        if keyword(style, Property::TextTransform) != "none" {
            return false;
        }
        before.bytes().zip(after.bytes()).all(|(a, b)| {
            if a == b {
                return true;
            }
            let Some(next) = changes.checked_sub(1) else {
                return false;
            };
            *changes = next;
            // UAX #14 distinguishes numeric runs (e.g. 1/2) from words.
            ((a.is_ascii_alphabetic() && b.is_ascii_alphabetic())
                || (a.is_ascii_digit() && b.is_ascii_digit()))
                && measure.advance(style, char::from(a)) == measure.advance(style, char::from(b))
        })
    }

    pub(crate) fn refresh_text(
        &self,
        page: &Budget,
        tree: &BudgetShared<Tree>,
        measure: &mut Measure,
        cancel: &AtomicBool,
    ) -> Result<Option<Self>, Error> {
        if !self.can_refresh_text()
            || !tree.scripting
            || self.tree().interaction() != tree.interaction()
            || tree.canvases.is_some()
            || !tree.pictures().is_empty()
            || !crate::gather::Sheets::same_sources(self.tree(), tree)
        {
            return Ok(None);
        }
        measure.set_zoom(self.want.zoom);
        measure.forget();
        // Only the immutable cascade is common to both snapshots. The
        // previous layout's admission may itself include a predecessor.
        let retained = self
            .layout
            .output_bytes
            .saturating_add(self.styled.styled.charges().tree);
        let mut keep = tree.document().charged_bytes() == self.tree().document().charged_bytes();
        // Comparing unchanged bytes is cheap beside measuring new glyphs.
        let mut scan = 64 * 1024usize;
        let mut changes = 4096usize;
        let Some(updated) = self.styled.styled.with_text_changes(
            tree.shared()?,
            Some(td_layout::MAX_PAGE_BYTES.saturating_sub(retained)),
            cancel,
            |id, before, after| {
                keep = keep
                    && before.len() <= scan
                    && self.same_metrics(measure, id, before, after, &mut changes);
                scan = scan.saturating_sub(before.len());
            },
        )?
        else {
            return Ok(None);
        };
        let styled = self.with_tree(page, tree.try_clone()?, BudgetShared::new(page, updated)?)?;
        if keep {
            self.reuse_layout(page, styled, BudgetVec::new(page)?)
                .map(Some)
        } else {
            Self::new(
                styled, measure, self.want, retained, cancel, page, None, None,
            )
            .map(Some)
        }
    }

    /// The displayed snapshot's own declared charge beside a fresh
    /// projection. Exclude predecessors it no longer owns.
    pub fn snapshot_bytes(&self) -> usize {
        self.layout
            .output_bytes
            .saturating_add(self.styled.styled.charges().held())
    }

    pub(crate) fn tree_ref(&self) -> &BudgetShared<Tree> {
        &self.styled.tree
    }

    /// `styled` laid out for `want` with `measure`, its output charged to
    /// `memory` beside `retained` bytes of output kept; `pictures` laid at
    /// their size and fitted to their boxes, the copies `reuse` made of
    /// the same pictures at the same size shared.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        styled: BudgetShared<Styled>,
        measure: &mut Measure,
        want: Want,
        retained: usize,
        cancel: &AtomicBool,
        memory: &Budget,
        pictures: Option<&Set>,
        reuse: Option<&Laid>,
    ) -> Result<Self, Error> {
        measure.set_zoom(want.zoom);
        measure.forget();
        let sizes = alt_sizes(&styled, measure, pictures, memory)?;
        let intrinsic = Sizes(&sizes);
        let request = Request {
            // A previous cascade's construction headroom belonged to
            // that overlap only. Charge this admission from scratch.
            bytes: styled.cascade_for.map(|_| td_layout::MAX_PAGE_BYTES),
            intrinsic: Some(&intrinsic),
            retained_output_bytes: retained,
            cancel: Some(cancel),
            ..Request::new(want.width, want.height)
        };
        let layout = layout_with_budget(styled.styled(), measure, &request, memory)?;
        drop(sizes);
        let scale = want.density();
        let surfaces = styled
            .tree()
            .canvases
            .as_ref()
            .and_then(|c| c.painted.as_ref());
        let (fits, short, mut work) = match (pictures, surfaces) {
            (Some(set), extra) => {
                fit(&layout, &styled, (set, extra), reuse, scale, cancel, memory)?
            }
            (None, Some(set)) => fit(&layout, &styled, (set, None), reuse, scale, cancel, memory)?,
            (None, None) => (BudgetVec::new(memory)?, BudgetVec::new(memory)?, 0),
        };
        // Its background pictures' tiles, fitted within what the inline
        // pictures left of the layout's steps.
        let canvas = backdrop::canvas_source(&layout, &styled);
        let (tiles, made) = match pictures {
            Some(pictures) => {
                let reused = reuse.map_or(&[][..], |old| old.pictures.made.as_slice());
                backdrop::lay(
                    &layout, &styled, pictures, canvas, reused, scale, &mut work, cancel, memory,
                )?
            }
            None => (BudgetVec::new(memory)?, BudgetVec::new(memory)?),
        };
        if cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let line_spans = chunks(&layout.lines, memory, |line: &Line| {
            Some(line_extent(&styled, measure, scale, line))
        })?;
        let marker_spans = chunks(&layout.markers, memory, |marker| {
            Some(marker_extent(&styled, measure, scale, marker))
        })?;
        let tree = styled.tree();
        let count = layout.boxes.len();
        let keys = tree_keys(&layout, tree, memory)?;
        let key = |at: u32| keys.get(at as usize).copied().unwrap_or((NONE, 0, 0));
        let mut painted = td_alloc::BudgetVec::with_capacity(memory, count)?;
        for at in 0..count {
            painted.try_push(u32::try_from(at).unwrap_or(NONE))?;
        }
        painted.sort_unstable_by_key(|&at| key(at));
        #[cfg(test)]
        tests::before_walk(cancel);
        let Ancestry {
            node_geometry,
            pseudo_geometry,
            clips,
            parents,
            outer_clips,
        } = ancestry(
            &layout,
            &styled,
            &painted,
            || cancel.load(Ordering::SeqCst),
            memory,
        )?;
        let layers = crate::stack::layers(&layout, &styled, &painted, &parents, memory)?;
        if styled.styled().has_nested_lines()
            || styled.styled().has_flex()
            || styled.styled().has_grid()
            || layers.is_some()
        {
            floats_last(
                &layout,
                styled.styled(),
                &keys,
                &parents,
                layers.as_ref().map(|l| l.layer.as_slice()),
                &mut painted,
                memory,
            )?;
        }
        // A box's ink is its border box and its outer shadows' reach.
        let box_spans = chunks(painted.as_slice(), memory, |&at| {
            let g = layout.boxes.get(at as usize)?;
            let (top, bottom) = (g.border.y, g.border.y + g.border.height);
            let (above, below) = styled.style(g.style).map_or((0.0, 0.0), shadow_reach);
            Some(Extent::over(top - above, bottom + below, top, bottom))
        })?;
        let mut links: BudgetVec<(NodeId, u32)> = BudgetVec::new(memory)?;
        for (index, line) in layout.lines.iter().enumerate() {
            let index = u32::try_from(index).unwrap_or(NONE);
            let nodes = line
                .fragments
                .iter()
                .map(|f| f.node)
                .chain(line.replaced.iter().map(|r| r.node))
                .chain(
                    line.inlines()
                        .iter()
                        .filter_map(|p| styled.styled().box_node(p.id).map(|b| b.node)),
                );
            for node in nodes {
                if let Some(link) = tree.link(node) {
                    if links.last().is_some_and(|(last, _)| *last == link) {
                        continue;
                    }
                    links.try_push((link, index))?;
                }
            }
        }
        links.sort_unstable_by_key(|&(link, line)| (tree.rank(link), line));
        let mut kept = 0usize;
        for at in 0..links.len() {
            let Some(here) = links.get(at).copied() else {
                break;
            };
            let previous = kept.checked_sub(1).and_then(|last| links.get(last));
            if previous.is_some_and(|(link, _)| *link == here.0) {
                continue;
            }
            if let Some(slot) = links.get_mut(kept) {
                *slot = here;
            }
            kept += 1;
        }
        links.truncate(kept);
        // The focus ring of a page with forms: its links and its laid
        // controls a person can use, in tree order, each with its first
        // line; a block-level control with the line at or below its top,
        // only where to step from with none focused, and its box kept to
        // be pointed at and shown. A page with none keeps no ring but
        // its links.
        let document = tree.document();
        let usable = |node: NodeId, style: StyleId| {
            (tree.is_summary(node) || !crate::controls::disabled(tree, node))
                && !invisible(&styled, style)
        };
        let mut controls: BudgetVec<(NodeId, u32)> = BudgetVec::new(memory)?;
        for (index, line) in layout.lines.iter().enumerate() {
            let index = u32::try_from(index).unwrap_or(NONE);
            for r in line.replaced.iter().filter(|r| !r.atomic) {
                if crate::controls::is_control(document, r.node) && usable(r.node, r.style) {
                    controls.try_push((r.node, index))?;
                }
            }
        }
        // A `button` element is pointed at and shown by its box, as a
        // block-level control is.
        for g in layout.boxes.iter() {
            if boxed_control(tree, g) && usable(g.node, g.style) {
                let below = layout.lines.partition_point(|line| line.y < g.border.y);
                let index = u32::try_from(below).unwrap_or(NONE);
                controls.try_push((g.node, index))?;
            }
        }
        let mut focusables: BudgetVec<(NodeId, u32)> = BudgetVec::new(memory)?;
        if !controls.is_empty() {
            let count = links.len().saturating_add(controls.len());
            focusables = td_alloc::BudgetVec::with_capacity(memory, count)?;
            for &entry in links.iter().chain(controls.iter()) {
                focusables.try_push(entry)?;
            }
        }
        drop(controls);
        focusables.sort_unstable_by_key(|&(node, line)| (tree.rank(node), line));
        let mut kept = 0usize;
        for at in 0..focusables.len() {
            let Some(here) = focusables.get(at).copied() else {
                break;
            };
            let previous = kept.checked_sub(1).and_then(|last| focusables.get(last));
            if previous.is_some_and(|(node, _)| *node == here.0) {
                continue;
            }
            if let Some(slot) = focusables.get_mut(kept) {
                *slot = here;
            }
            kept += 1;
        }
        focusables.truncate(kept);
        let scroll_pieces =
            scroll_target::index(&styled, &layout, &node_geometry, &parents, memory, cancel)?;
        let geometry = Geometry {
            scroll_pieces,
            layout,
            want,
            other_pictures: pictures.is_some(),
            line_spans,
            painted,
            box_spans,
            marker_spans,
            clips,
            parents,
            outer_clips,
            node_geometry,
            pseudo_geometry,
            links,
            focusables,
            canvas,
            fonts: measure.fonts().map(BudgetShared::try_clone).transpose()?,
        };
        let mut laid = Self {
            styled,
            geometry: BudgetShared::new(memory, geometry)?,
            nesting: None,
            stacked: None,
            pictures: BudgetShared::new(
                memory,
                Pictures {
                    fits,
                    short,
                    tiles,
                    made,
                },
            )?,
            scroll: None,
        };
        if laid.styled.styled().has_nested_lines() {
            laid.nesting = Some(BudgetShared::new(
                memory,
                crate::text::nesting(&laid, memory)?,
            )?);
        }
        if let Some(layers) = layers {
            laid.stacked = Some(BudgetShared::new(
                memory,
                Stacked::new(&laid, layers, measure, scale, memory)?,
            )?);
        }
        Ok(laid)
    }

    /// Line `line`'s lines before and after it in its paragraph, where
    /// the page keeps them (one with floats or inline-blocks).
    pub fn joins(&self, line: usize) -> Option<(Option<usize>, Option<usize>)> {
        let &(before, after) = self.nesting.as_ref()?.1.get(line)?;
        let line = |at: u32| (at != NONE).then_some(at as usize);
        Some((line(before), line(after)))
    }

    /// The line `line` lies within, if any: the one a float whose line
    /// it is was met in, or the one holding an inline-block whose line it
    /// is.
    pub fn outer(&self, line: usize) -> Option<usize> {
        self.nesting
            .as_ref()?
            .0
            .get(line)
            .filter(|&&at| at != NONE)
            .map(|&at| at as usize)
    }

    /// The fitted copy of `node`'s picture, if it was laid with one.
    fn fit_of(&self, node: NodeId) -> Option<&Fit> {
        self.tree().document().node(node)?;
        let at = self
            .pictures
            .fits
            .binary_search_by_key(&node.index(), |fit| fit.node)
            .ok()?;
        self.pictures.fits.get(at)
    }

    /// How many pictures' copies were refused.
    pub fn short(&self) -> usize {
        self.pictures.short.len()
    }

    /// Whether `node`'s picture was settled but its copy refused: its
    /// placeholder is drawn.
    pub fn refused(&self, node: NodeId) -> bool {
        self.short_of(node).is_some()
    }

    fn short_of(&self, node: NodeId) -> Option<&Short> {
        self.tree().document().node(node)?;
        let at = self
            .pictures
            .short
            .binary_search_by_key(&node.index(), |&(node, ..)| node)
            .ok()?;
        self.pictures.short.get(at)
    }

    /// Repaint target in device pixels, also for a missing copy. A box
    /// whose concrete object cannot be drawn has no repaint target.
    pub fn laid_box(&self, node: NodeId) -> Option<(usize, usize)> {
        self.fit_of(node)
            .map(|f| f.pixels)
            .or_else(|| Some(self.short_of(node)?.1?.0))
    }

    /// The color of `node`'s box, red, green, blue and alpha: what an
    /// inline drawing's `currentColor` is painted as; none with no box.
    pub fn color(&self, node: NodeId) -> Option<[u8; 4]> {
        let styled = self.styled();
        let style = styled.node_of(styled.box_of(node)?)?.style;
        let color = styled.style(style)?.color();
        Some([color.red, color.green, color.blue, color.alpha])
    }

    fn variable_style(&self, node: NodeId) -> Option<&ComputedStyle> {
        if !self.tree().drawing_uses_variables(node) {
            return None;
        }
        let styled = self.styled();
        styled.style(styled.node_of(styled.box_of(node)?)?.style)
    }

    /// Track custom properties across refits and fresh cascades.
    pub fn drawing_revision(&self, node: NodeId) -> [u64; 2] {
        self.variable_style(node)
            .map_or([0; 2], ComputedStyle::custom_fingerprint)
    }

    /// Share only the drawing root's computed variables with its painter.
    pub fn drawing_properties(
        &self,
        node: NodeId,
    ) -> Result<Option<td_css::variables::CustomProperties>, BudgetError> {
        self.variable_style(node)
            .map(ComputedStyle::custom_properties)
            .transpose()
    }

    /// The same target in CSS px for an inline drawing's viewport.
    pub fn laid_size(&self, node: NodeId) -> Option<(f32, f32)> {
        self.fit_of(node)
            .map(|f| (f.object.0 as f32, f.object.1 as f32))
            .or_else(|| Some(self.short_of(node)?.1?.1))
    }

    /// How many pictures it draws from copies of their own.
    pub fn copies(&self) -> usize {
        self.pictures
            .fits
            .iter()
            .filter(|fit| matches!(fit.copy, Drawn::Copy(..)))
            .count()
    }

    pub(crate) fn object_size(&self, id: u64) -> Option<(f64, f64)> {
        self.pictures
            .fits
            .get(usize::try_from(id).ok()?)
            .map(|f| f.object)
    }
    /// The id a paint names `node`'s picture by, if it was laid with one.
    pub fn fitted(&self, node: NodeId) -> Option<u64> {
        self.tree().document().node(node)?;
        let at = self
            .pictures
            .fits
            .binary_search_by_key(&node.index(), |fit| fit.node)
            .ok()?;
        let blank = matches!(self.pictures.fits.get(at)?.copy, Drawn::Blank(_));
        (!blank).then_some(at as u64)
    }

    /// What `node`'s picture is laid as, if a clear pixel
    /// (`Inline::blank`): its box drawn with nothing in it.
    pub fn blank(&self, node: NodeId) -> Option<Blank> {
        match self.fit_of(node)?.copy {
            Drawn::Blank(blank) => Some(blank),
            Drawn::Scaled(..) | Drawn::Copy(..) => None,
        }
    }

    /// Whether `node`'s picture is laid `Blank::Measured`: a drawing not
    /// yet painted at its box, which it is to be.
    pub fn measured(&self, node: NodeId) -> bool {
        self.blank(node) == Some(Blank::Measured)
    }

    /// Whether the picture a paint names by `id` is opaque throughout.
    pub fn opaque(&self, id: u64) -> bool {
        let at = usize::try_from(id).ok();
        if let Some(tile) = at.and_then(|at| self.tile_by(at)) {
            return tile.drawn.opaque();
        }
        let fit = at.and_then(|at| self.pictures.fits.get(at));
        match fit.map(|fit| &fit.copy) {
            Some(Drawn::Scaled(inline, _)) => inline.opaque(),
            Some(Drawn::Copy(copy, _)) => copy.opaque(),
            Some(Drawn::Blank(_)) | None => false,
        }
    }

    /// Each picture the layout lays, in node order: its node's index and
    /// its box's size in device pixels. For tests and measurements;
    /// `fit_box` finds one.
    pub fn fits(&self) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
        self.pictures
            .fits
            .iter()
            .map(|fit| (fit.node, fit.width, fit.height))
    }

    /// The size in device pixels of the box the picture of `node` is laid
    /// in, if it is drawn.
    pub fn fit_box(&self, node: NodeId) -> Option<(usize, usize)> {
        self.fit_of(node).map(|fit| (fit.width, fit.height))
    }

    /// The copy fitted to its box for the picture of the node of index
    /// `node`, when it is drawn from one. For tests and measurements.
    pub fn fit_copy(&self, node: usize) -> Option<&BudgetShared<FitCopy>> {
        match &self.pictures.fits.iter().find(|fit| fit.node == node)?.copy {
            Drawn::Copy(copy, _) => Some(copy),
            Drawn::Scaled(..) | Drawn::Blank(_) => None,
        }
    }

    /// The whole multiple of its size the picture of the node of index
    /// `node` is drawn at, when it is drawn with no copy. For tests and
    /// measurements.
    pub fn factor(&self, node: usize) -> Option<usize> {
        match &self.pictures.fits.iter().find(|fit| fit.node == node)?.copy {
            Drawn::Scaled(_, factor) => Some(*factor),
            Drawn::Copy(..) | Drawn::Blank(_) => None,
        }
    }

    /// The picture a paint names by `id` and the whole multiple of its
    /// size it is drawn at.
    pub fn fitted_by(&self, id: u64) -> Option<(&Fitted, usize)> {
        let at = usize::try_from(id).ok()?;
        let Some(fit) = self.pictures.fits.get(at) else {
            return self.tile_by(at).map(|tile| tile.drawn.fitted());
        };
        match &fit.copy {
            Drawn::Scaled(inline, factor) => Some((inline.picture(), *factor)),
            Drawn::Copy(copy, factor) => Some((copy.fitted(), *factor)),
            Drawn::Blank(_) => None,
        }
    }

    /// The background tile a paint names by an id past the inline
    /// pictures' (`tile_id`).
    fn tile_by(&self, id: usize) -> Option<&backdrop::Tile> {
        self.pictures
            .tiles
            .get(id.checked_sub(self.pictures.fits.len())?)
    }

    /// The id a paint names background tile `at` by: after the inline
    /// pictures'.
    pub(crate) fn tile_id(&self, at: usize) -> u64 {
        u64::try_from(self.pictures.fits.len().saturating_add(at)).unwrap_or(u64::MAX)
    }

    /// The background tiles laid for geometry `at`, by layer, with their
    /// indexes among all the tiles.
    pub(crate) fn tiles_of(&self, at: u32) -> (usize, &[backdrop::Tile]) {
        let from = self.pictures.tiles.partition_point(|tile| tile.at < at);
        let to = self.pictures.tiles.partition_point(|tile| tile.at <= at);
        (from, self.pictures.tiles.get(from..to).unwrap_or(&[]))
    }

    /// Each background picture URL its boxes name, as their styles write
    /// it, given to `visit` with the index of the sheet that names it
    /// and that sheet's base, layer by layer down the boxes, until
    /// `visit` answers false. A box whose `background-image` value is one
    /// met lately (`backdrop::Lately`) names nothing again, so boxes
    /// sharing a style are read once; others may name a URL again. A box
    /// laid but not shown (`visibility: hidden`), of no area, or a form
    /// control that draws itself names none; one `display: none` lays no
    /// box. The canvas's box names its URLs whatever its area.
    pub fn background_urls(&self, visit: impl FnMut(Option<usize>, SheetBase, &str) -> bool) {
        self.background_urls_in(f64::NEG_INFINITY, f64::INFINITY, visit);
    }

    /// As `background_urls`, for a band in page CSS px. Always include
    /// the canvas and pinned boxes. Filter before deduplicating styles.
    pub fn background_urls_in(
        &self,
        top: f64,
        bottom: f64,
        mut visit: impl FnMut(Option<usize>, SheetBase, &str) -> bool,
    ) {
        let styled = self.styled();
        let document = self.tree().document();
        let mut lately = backdrop::Lately::new();
        for (at, g) in self.layout.boxes.iter().enumerate() {
            let canvas = self.canvas.is_some_and(|c| c.from as usize == at);
            let unseen = g.border.width <= 0.0
                || g.border.height <= 0.0
                || invisible(styled, g.style)
                || backdrop::draws_itself(document, g);
            if !canvas {
                if unseen {
                    continue;
                }
                let y = g.border.y - self.border_motion(at as u32).1;
                if (y > bottom || y + g.border.height < top) && !self.pinned(at as u32) {
                    continue;
                }
            }
            let Some(ComputedValue::Images(images)) = styled
                .style(g.style)
                .and_then(|style| style.get(Property::BackgroundImage))
            else {
                continue;
            };
            let key = (backdrop::address(images), 0);
            if lately.get(key).is_some() {
                continue;
            }
            lately.put(key, ());
            let base = styled.sheet_base(images.sheet());
            for layer in images.layers() {
                if let Some(url) = images.url(layer) {
                    if !visit(images.sheet(), base, url) {
                        return;
                    }
                }
            }
        }
    }

    /// The geometry whose background the canvas takes (CSS 2.2 §14.2,
    /// Backgrounds 3 §2.11.2): the root's where its computed background
    /// colour is not transparent or its image not `none`, else the HTML
    /// body's (`backdrop::canvas_source`). Its box paints no colour,
    /// gradients or pictures of its own: the canvas, under every layer,
    /// shows them; it draws its shadows and borders alone.
    pub(crate) fn canvas(&self) -> Option<u32> {
        self.canvas.map(|canvas| canvas.from)
    }

    /// How many background tiles it lays.
    #[cfg(test)]
    pub(crate) fn tile_count(&self) -> usize {
        self.pictures.tiles.len()
    }

    /// How many copies its background tiles are drawn from.
    #[cfg(test)]
    pub(crate) fn tile_copies(&self) -> usize {
        self.pictures.made.len()
    }

    /// The page's own fonts it was measured with, which a paint draws
    /// with: a paint takes them into its measure itself
    /// (`Measure::follow`); a caller placing or hit-testing through
    /// `text` or `view` follows them first, and gives them its raster
    /// (td-ui's `Raster::set_page`) before it draws a paint.
    pub fn fonts(&self) -> Option<&BudgetShared<PageFonts>> {
        self.fonts.as_ref()
    }

    pub fn styled(&self) -> &Styled {
        &self.styled
    }

    pub fn styled_ref(&self) -> &BudgetShared<Styled> {
        &self.styled
    }

    pub fn tree(&self) -> &Tree {
        self.styled.tree()
    }

    pub fn lines(&self) -> &[Line] {
        &self.layout.lines
    }

    /// Each replaced box it lays, by node, its width and height in CSS
    /// px: those in lines, their fragments' border boxes, then those laid
    /// as blocks, their content boxes; an inline-block's placeholder is
    /// none.
    pub fn replaced(&self) -> impl Iterator<Item = (NodeId, f64, f64)> + '_ {
        self.replaced_rects()
            .map(|(node, rect, _)| (node, rect.width, rect.height))
    }

    /// As `replaced`, with each box's position after inner scrolling
    /// and whether its coordinates are fixed to the viewport.
    pub fn replaced_rects(&self) -> impl Iterator<Item = (NodeId, Rect, bool)> + '_ {
        let inline = self
            .layout
            .lines
            .iter()
            .filter(|line| !line.replaced.is_empty())
            .flat_map(|line| {
                let at = self.line_geometry(line);
                let pinned = at.is_some_and(|a| self.layer_pinned(self.inner_layer(a)));
                let (dx, dy) = self.motion(at);
                line.replaced.iter().filter(|r| !r.atomic).map(move |r| {
                    (
                        r.node,
                        Rect {
                            x: r.x - dx,
                            y: r.y - dy,
                            width: r.width,
                            height: r.height,
                        },
                        pinned,
                    )
                })
            });
        let blocks = self
            .layout
            .boxes
            .iter()
            .enumerate()
            .filter(|(_, g)| g.replaced)
            .map(|(at, g)| {
                let mut rect = g.content;
                let (dx, dy) = self.border_motion(at as u32);
                rect.x -= dx;
                rect.y -= dy;
                (g.node, rect, self.pinned(at as u32))
            });
        inline.chain(blocks)
    }

    /// The box in CSS px each of `nodes`, `(node index, slot)` pairs,
    /// is first laid in, into `boxes[slot]`, found in one pass over what
    /// it replaced: `nodes` is sorted here, and a slot with no box is left
    /// as it was. Callers supply both, so nothing is allocated.
    pub fn replaced_boxes(&self, nodes: &mut [(usize, usize)], boxes: &mut [Option<(f64, f64)>]) {
        nodes.sort_unstable();
        for (node, width, height) in self.replaced() {
            let Ok(found) = nodes.binary_search_by_key(&node.index(), |&(node, _)| node) else {
                continue;
            };
            let slot = nodes.get(found).and_then(|&(_, at)| boxes.get_mut(at));
            if let Some(slot) = slot {
                slot.get_or_insert((width, height));
            }
        }
    }

    pub fn line_spans(&self) -> &[Span] {
        &self.line_spans
    }

    pub fn marker_spans(&self) -> &[Span] {
        &self.marker_spans
    }

    pub fn box_spans(&self) -> &[Span] {
        &self.box_spans
    }

    /// Geometry indexes in paint order: tree order, floats after the
    /// boxes of their context.
    pub fn painted(&self) -> &[u32] {
        &self.painted
    }

    pub fn geometry(&self, at: u32) -> Option<&BoxGeometry> {
        self.layout.boxes.get(at as usize)
    }

    /// How many paint layers it has: one, but on a page with a
    /// positioned or translucent box (td-web/DESIGN.md §10, "Painting").
    pub fn layer_count(&self) -> usize {
        self.stacked.as_ref().map_or(1, |s| s.layers.count as usize)
    }

    /// Layer `layer`'s geometry, in `painted` order.
    pub fn layer_boxes(&self, layer: usize) -> Run<'_> {
        let range = match &self.stacked {
            Some(s) => start(&s.boxes, layer)..start(&s.boxes, layer + 1),
            None => 0..self.painted.len(),
        };
        Run {
            order: Some(&self.painted),
            spans: &self.box_spans,
            motion: self.scroll.as_ref().map(|m| (m, m.boxes.as_slice())),
            range,
        }
    }

    /// Layer `layer`'s lines, by line index.
    pub fn layer_lines(&self, layer: usize) -> Run<'_> {
        match &self.stacked {
            Some(s) => Run {
                order: Some(&s.lines),
                spans: &s.line_spans,
                motion: self.scroll.as_ref().map(|m| (m, m.layered.as_slice())),
                range: start(&s.line_starts, layer)..start(&s.line_starts, layer + 1),
            },
            None => Run {
                order: None,
                spans: &self.line_spans,
                motion: self.scroll.as_ref().map(|m| (m, m.lines.as_slice())),
                range: 0..self.layout.lines.len(),
            },
        }
    }

    /// Layer `layer`'s markers, by marker index.
    pub fn layer_markers(&self, layer: usize) -> Run<'_> {
        match &self.stacked {
            Some(s) => Run {
                order: Some(&s.markers),
                spans: &s.marker_spans,
                motion: self.scroll.as_ref().map(|m| (m, m.markers.as_slice())),
                range: start(&s.marker_starts, layer)..start(&s.marker_starts, layer + 1),
            },
            None => Run {
                order: None,
                spans: &self.marker_spans,
                motion: self.scroll.as_ref().map(|m| (m, m.markers.as_slice())),
                range: 0..self.layout.markers.len(),
            },
        }
    }

    /// A geometry's paint layer.
    pub fn layer(&self, at: u32) -> usize {
        self.stacked
            .as_ref()
            .and_then(|s| s.layers.layer.get(at as usize))
            .map_or(0, |&l| l as usize)
    }

    /// Whether paint layer `layer` is a fixed box's, or within one: drawn
    /// and pointed at where the page lies unscrolled.
    pub fn layer_pinned(&self, layer: usize) -> bool {
        self.stacked
            .as_ref()
            .and_then(|s| s.layers.pinned.get(layer))
            .copied()
            .unwrap_or(false)
    }

    /// Whether a geometry is a fixed box or lies in one.
    pub fn pinned(&self, at: u32) -> bool {
        self.layer_pinned(self.layer(at))
    }

    /// A point on the page, `scroll` (CSS px) scrolled, where geometry
    /// `at` would meet it: a fixed box's unscrolled.
    pub fn point_for(&self, at: u32, (x, y): (f64, f64), scroll: (f64, f64)) -> (f64, f64) {
        let pos = self.border_motion(at);
        let (x, y) = (x + pos.0, y + pos.1);
        if self.pinned(at) {
            (x - scroll.0, y - scroll.1)
        } else {
            (x, y)
        }
    }

    /// The paint layer of the lines and markers a geometry lays: a
    /// stacking context's content lies over its own box.
    pub fn inner_layer(&self, at: u32) -> usize {
        self.stacked
            .as_ref()
            .and_then(|s| s.layers.inner.get(at as usize))
            .map_or(0, |&l| l as usize)
    }

    /// Whether `opacity: 0` on a geometry or an ancestor hides it.
    pub fn faded(&self, at: u32) -> bool {
        self.stacked
            .as_ref()
            .and_then(|s| s.layers.faded.get(at as usize))
            .copied()
            .unwrap_or(false)
    }

    /// Whether a chunk of `box_spans` may hold a box at height `y` of a
    /// page `scroll` scrolled, a fixed one's unscrolled: its top edge
    /// included, as a box's is.
    fn chunk_meets(&self, chunk: usize, y: f64, scroll: (f64, f64)) -> bool {
        let holds = |span: &Span, y: f64| span.top <= y && y < span.bottom;
        self.box_spans.get(chunk).is_some_and(|&raw| {
            let span = self
                .scroll
                .as_ref()
                .map_or(raw, |s| s.span(&s.boxes, chunk, raw));
            holds(&span, y) || (scroll.1 != 0.0 && holds(&span, y - scroll.1))
        })
    }

    /// The topmost pseudo-element box under a point in CSS px of the page
    /// `scroll` scrolled that no box painted over it covers there, shown
    /// and not inert, a fixed one's met unscrolled: a hit on a `::before`
    /// or `::after` box is its element's, as a link stretched over its
    /// card by an empty `::after` is pointed at anywhere on the card, its
    /// text included where the box lies in a layer above it.
    pub fn pseudo_at(&self, x: f64, y: f64, scroll: (f64, f64)) -> Option<u32> {
        self.pointed_box(x, y, scroll, true)
    }

    /// Reverse paint order, stopping at the first ground for a
    /// pseudo-element lookup. A DOM hit also takes a transparent box.
    pub(crate) fn pointed_box(
        &self,
        x: f64,
        y: f64,
        scroll: (f64, f64),
        pseudo_only: bool,
    ) -> Option<u32> {
        let chunks = self.box_spans.len();
        for chunk in (0..chunks).rev() {
            if !self.chunk_meets(chunk, y, scroll) {
                continue;
            }
            let from = chunk * CHUNK;
            let to = (from + CHUNK).min(self.painted.len());
            for &at in self.painted.get(from..to).unwrap_or(&[]).iter().rev() {
                let Some(g) = self.geometry(at) else {
                    continue;
                };
                let (px, py) = self.point_for(at, (x, y), scroll);
                let b = g.border;
                let inside = px >= b.x && px < b.x + b.width && py >= b.y && py < b.y + b.height;
                let shown = self
                    .styled
                    .style(g.style)
                    .is_some_and(|s| !crate::stack::hidden(s));
                if (!pseudo_only || g.pseudo.is_some()) && inside && shown && !self.inert(at) {
                    let clip = self.outer_clip(at);
                    if px >= f64::from(clip.left)
                        && px < f64::from(clip.right)
                        && py >= f64::from(clip.top)
                        && py < f64::from(clip.bottom)
                    {
                        return Some(at);
                    }
                }
                if pseudo_only && self.covers(at, x, y, scroll, false) {
                    return None;
                }
            }
        }
        None
    }

    /// The pseudo-element box under a point in CSS px of the page
    /// `scroll` scrolled (`pseudo_at`) lying in a layer above `line`'s:
    /// it takes the point from the line's pieces, as a link stretched
    /// over its card from the card's text.
    pub fn pseudo_over(&self, line: &Line, x: f64, y: f64, scroll: (f64, f64)) -> Option<u32> {
        if self.layer_count() < 2 {
            return None;
        }
        let under = self
            .line_geometry(line)
            .map_or(0, |at| self.inner_layer(at));
        self.pseudo_at(x, y, scroll)
            .filter(|&at| self.layer(at) > under)
    }

    /// The link holding geometry `at`'s element, a pseudo-element's its
    /// originating element's.
    pub fn link_of(&self, at: u32) -> Option<NodeId> {
        self.tree().link(self.geometry(at)?.node)
    }

    /// Whether a geometry's `pointer-events` is `none`: points pass
    /// through it and its lines to what lies under them.
    pub fn inert(&self, at: u32) -> bool {
        self.geometry(at).is_some_and(|g| self.inert_style(g.style))
    }

    /// Whether a style's `pointer-events` is `none`: a line's piece of it
    /// takes no point.
    pub fn inert_style(&self, style: StyleId) -> bool {
        self.styled
            .style(style)
            .is_some_and(|s| crate::stack::keyword(s, Property::PointerEvents) == "none")
    }

    /// Whether a line's piece of `node` in `style` takes a point, for the
    /// link holding it: where it is not of `pointer-events: none`, or the
    /// link's own box is not, as a link's inline box takes a point on a
    /// `span` of `none` in it.
    pub fn takes_point(&self, node: NodeId, style: StyleId) -> bool {
        if !self.inert_style(style) {
            return true;
        }
        self.tree()
            .link(node)
            .and_then(|link| self.styled.box_of(link))
            .and_then(|at| self.styled.node_of(at))
            .is_some_and(|b| !self.inert_style(b.style))
    }

    /// Whether geometry `at` paints a ground at a point in CSS px of the
    /// page `scroll` scrolled, for a pointer: shown, not inert
    /// (`opacity: 0` hides it but takes the point, as CSS has it), its
    /// background colour drawn, its gradients drawn with the point within
    /// its padding box, or the point on a border side drawn, and the
    /// point within its border box and the clip it is drawn in, a fixed
    /// box's unscrolled. The canvas's box draws neither its colour nor
    /// its gradients, which are the canvas's; no box's background
    /// pictures count (`background_gradient`).
    fn covers(&self, at: u32, x: f64, y: f64, scroll: (f64, f64), reading: bool) -> bool {
        let Some(g) = self.geometry(at) else {
            return false;
        };
        let Some(style) = self.styled.style(g.style) else {
            return false;
        };
        let (x, y) = self.point_for(at, (x, y), scroll);
        let b = g.border;
        let c = self.outer_clip(at);
        let inside = x >= b.x && x < b.x + b.width && y >= b.y && y < b.y + b.height;
        let clipped = x < f64::from(c.left)
            || x >= f64::from(c.right)
            || y < f64::from(c.top)
            || y >= f64::from(c.bottom);
        // Readback conservatively excludes text behind higher boxes,
        // even where a transparent background or pointer-events allows a hit.
        if reading {
            return inside && !clipped && !self.faded(at) && !crate::stack::hidden(style);
        }
        let colour = |p| match style.get(p) {
            Some(ComputedValue::Color(c)) => c.alpha != 0,
            _ => false,
        };
        // A border covers its own band alone, not the box it rings.
        let w = g.border_widths;
        let bordered = (y < b.y + w.top && colour(Property::BorderTopColor))
            || (x >= b.x + b.width - w.right && colour(Property::BorderRightColor))
            || (y >= b.y + b.height - w.bottom && colour(Property::BorderBottomColor))
            || (x < b.x + w.left && colour(Property::BorderLeftColor));
        // The canvas's box's colour and gradients are the canvas's.
        let own = self.canvas() != Some(at);
        // Its gradients are painted within its padding edge alone.
        let padded = x >= b.x + w.left
            && x < b.x + b.width - w.right
            && y >= b.y + w.top
            && y < b.y + b.height - w.bottom;
        inside
            && !clipped
            && !self.inert(at)
            && !crate::stack::hidden(style)
            && ((own && background_shown(style))
                || (own && padded && background_gradient(style))
                || bordered)
    }

    /// The layer of the topmost box painting a ground under a point in
    /// CSS px of the page `scroll` scrolled (`covers`): what lies in a
    /// lower layer is covered there. A box drawing nothing, as a link
    /// stretched by an empty pseudo-element over its card, covers
    /// nothing. 0 on a page of one layer.
    pub fn layer_at(&self, x: f64, y: f64, scroll: (f64, f64)) -> usize {
        self.layer_over(x, y, scroll, None, false)
    }

    pub(crate) fn reading_layer(&self, x: f64, y: f64, scroll: (f64, f64)) -> usize {
        self.layer_over(x, y, scroll, None, true)
    }

    /// `layer_at` among the boxes not within geometry `own`, if given:
    /// what covers a box but for its own descendants.
    fn layer_over(
        &self,
        x: f64,
        y: f64,
        scroll: (f64, f64),
        own: Option<u32>,
        reading: bool,
    ) -> usize {
        if self.stacked.is_none() {
            return 0;
        }
        let mut top = 0;
        for chunk in 0..self.box_spans.len() {
            if !self.chunk_meets(chunk, y, scroll) {
                continue;
            }
            let from = chunk * CHUNK;
            let to = (from + CHUNK).min(self.painted.len());
            for &at in self.painted.get(from..to).unwrap_or(&[]) {
                let layer = self.layer(at);
                if layer > top
                    && self.covers(at, x, y, scroll, reading)
                    && !own.is_some_and(|own| self.lies_in(at, own))
                {
                    top = layer;
                }
            }
        }
        top
    }

    /// Whether geometry `at` is `outer` or lies within it.
    fn lies_in(&self, mut at: u32, outer: u32) -> bool {
        loop {
            if at == outer {
                return true;
            }
            match self.parent(at) {
                Some(up) => at = up,
                None => return false,
            }
        }
    }

    /// The clip a geometry's content is drawn in.
    pub fn clip(&self, at: u32) -> Clip {
        if let Some(scroll) = &self.scroll {
            return scroll.project(at).clip;
        }
        self.clips.get(at as usize).copied().unwrap_or(Clip::NONE)
    }

    /// The clip a geometry itself is drawn in: its parent's for its
    /// content, but an absolutely or fixed positioned one's, its
    /// containing block's (none for a fixed one).
    pub fn outer_clip(&self, at: u32) -> Clip {
        if let Some(scroll) = &self.scroll {
            return scroll.border(self, at).clip;
        }
        self.clip_parent(at)
            .map_or(Clip::NONE, |parent| self.clip(parent))
    }

    pub(crate) fn clip_parent(&self, at: u32) -> Option<u32> {
        let found = self.outer_clips.binary_search_by_key(&at, |&(g, _)| g);
        match found.ok().and_then(|i| self.outer_clips.get(i)) {
            Some(&(_, parent)) => (parent != NONE).then_some(parent),
            None => self.parent(at),
        }
    }

    /// Unrounded overflow edges for CSS intersection thresholds.
    /// A cached f32 paint clip cannot distinguish a fractional tie.
    pub fn outer_edges<E>(
        &self,
        mut at: u32,
        mut visit: impl FnMut() -> Result<(), E>,
    ) -> Result<[f64; 4], E> {
        let (mut l, mut t, mut r, mut b) = (
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::INFINITY,
        );
        while let Some(parent) = self.clip_parent(at) {
            if self.clip(parent) == Clip::NONE {
                break;
            }
            visit()?;
            let Some(g) = self.geometry(parent) else {
                break;
            };
            if self.styled.style(g.style).is_some_and(overflow_clips)
                || self
                    .scroll
                    .as_ref()
                    .is_some_and(|s| s.own(parent).is_some())
            {
                let (dx, dy) = self.border_motion(parent);
                let w = g.border_widths;
                l = l.max(g.border.x + w.left - dx);
                t = t.max(g.border.y + w.top - dy);
                r = r.min(g.border.x + g.border.width - w.right - dx);
                b = b.min(g.border.y + g.border.height - w.bottom - dy);
            }
            at = parent;
        }
        Ok([l, t, r, b])
    }

    /// The geometry of the nearest ancestor that has one.
    pub fn parent(&self, at: u32) -> Option<u32> {
        let parent = *self.parents.get(at as usize)?;
        (parent != NONE).then_some(parent)
    }

    /// A node's geometry.
    pub fn geometry_of(&self, node: NodeId) -> Option<u32> {
        self.tree().document().node(node)?;
        let at = *self.node_geometry.get(node.index())?;
        (at != NONE).then_some(at)
    }

    /// The geometry a box laid: a pseudo-element's box's its own, never
    /// its element's, which a node's geometry is.
    pub fn box_geometry(&self, b: &BoxNode) -> Option<u32> {
        self.node_box(b.node, b.pseudo)
    }

    fn node_box(&self, node: NodeId, pseudo: Option<PseudoElement>) -> Option<u32> {
        let Some(pseudo) = pseudo else {
            return self.geometry_of(node);
        };
        self.tree().document().node(node)?;
        let key = pseudo_key(node, pseudo);
        // The first of the key's, should a pseudo-element lay two.
        let at = self
            .pseudo_geometry
            .partition_point(|&(node, which, _)| (node, which) < key);
        self.pseudo_geometry
            .get(at)
            .filter(|&&(node, which, _)| (node, which) == key)
            .map(|&(_, _, geometry)| geometry)
    }

    /// The geometry of the block that laid a line.
    pub fn line_geometry(&self, line: &Line) -> Option<u32> {
        line.block()
            .and_then(|block| self.styled.node_of(block.index()))
            .and_then(|b| self.box_geometry(b))
    }

    /// The clip a line's content is drawn in: its block's.
    pub fn line_clip(&self, line: &Line) -> Clip {
        self.line_geometry(line)
            .map_or(Clip::NONE, |at| self.clip(at))
    }

    /// The links laid, in tree order, each with its first line.
    pub fn links(&self) -> &[(NodeId, u32)] {
        &self.links
    }

    /// The links and the form controls laid, in tree order, each with its
    /// first line: the focus ring of a view that takes controls.
    pub fn focusables(&self) -> &[(NodeId, u32)] {
        if self.focusables.is_empty() {
            &self.links
        } else {
            &self.focusables
        }
    }

    /// Border bounds and padding size at the caller's scroll position.
    /// Inline text has the height of its line. Charge each box, line,
    /// fragment and tree step and abandon the result on interruption.
    pub fn client_box<E>(
        &self,
        node: NodeId,
        scroll: (f64, f64),
        mut visit: impl FnMut() -> Result<(), E>,
    ) -> Result<ClientBox, E> {
        visit()?;
        if let Some(at) = self.geometry_of(node) {
            if let Some(g) = self.geometry(at) {
                let mut border = g.border;
                let (dx, dy) = self.border_motion(at);
                border.x -= dx;
                border.y -= dy;
                if !self.pinned(at) {
                    border.x -= scroll.0;
                    border.y -= scroll.1;
                }
                return Ok(ClientBox {
                    border,
                    client_width: g.content.width + g.padding.left + g.padding.right,
                    client_height: g.content.height + g.padding.top + g.padding.bottom,
                });
            }
        }
        let tree = self.tree();
        let first = tree.rank(node);
        if first == NONE || self.styled.box_of(node).is_none() {
            return Ok(ClientBox::default());
        }
        let end = last_rank(tree, node, &mut visit)?;
        let range = first..=end;
        let inside = |id| range.contains(&tree.rank(id));
        let mut bounds = Bounds::default();
        let mut client = ClientBox::default();
        // A block interrupting an inline contributes its own box.
        // Skip nested geometry and out-of-flow children.
        let styled = self.styled.styled();
        for (index, g) in self.layout.boxes.iter().enumerate() {
            visit()?;
            if !inside(g.node) || styled.is_float(g) {
                continue;
            }
            let Ok(at) = u32::try_from(index) else {
                continue;
            };
            if self
                .parent(at)
                .and_then(|p| self.geometry(p))
                .is_some_and(|parent| inside(parent.node))
                || self
                    .styled
                    .style(g.style)
                    .is_some_and(|s| matches!(keyword(s, Property::Position), "absolute" | "fixed"))
            {
                continue;
            }
            let mut rect = g.border;
            let (dx, dy) = self.border_motion(at);
            rect.x -= dx;
            rect.y -= dy;
            if !self.pinned(at) {
                rect.x -= scroll.0;
                rect.y -= scroll.1;
            }
            bounds.include(
                bounds.order(tree, (node, end), g.node, g.pseudo, &mut visit)?,
                rect,
            );
        }
        for line in self.lines() {
            visit()?;
            let at = self.line_geometry(line);
            // An inline-block already contributed its border. Its own
            // lines can overflow that border.
            if at
                .and_then(|a| self.geometry(a))
                .is_some_and(|g| inside(g.node))
            {
                continue;
            }
            let (dx, dy) = if at.is_some_and(|a| self.pinned(a)) {
                (0.0, 0.0)
            } else {
                scroll
            };
            let inner = self.motion(at);
            let (dx, dy) = (dx + inner.0, dy + inner.1);
            for piece in line.inlines() {
                visit()?;
                let Some(b) = styled.box_node(piece.id) else {
                    continue;
                };
                if inside(b.node) {
                    let mut rect = piece.border;
                    rect.x -= dx;
                    rect.y += line.y - dy;
                    bounds.include(
                        bounds.order(tree, (node, end), b.node, b.pseudo, &mut visit)?,
                        rect,
                    );
                }
            }
            for text in line.fragments.iter() {
                visit()?;
                if inside(text.node) {
                    let pseudo = styled
                        .generated_box(text)
                        .and_then(|id| styled.box_node(id))
                        .and_then(|b| b.pseudo);
                    bounds.include(
                        bounds.order(tree, (node, end), text.node, pseudo, &mut visit)?,
                        Rect {
                            x: text.x - dx,
                            y: line.y - dy,
                            width: text.width,
                            height: line.height,
                        },
                    );
                }
            }
            for item in line.replaced.iter() {
                visit()?;
                if item.node == node && !item.atomic {
                    let border = |p| match self.styled.style(item.style).and_then(|s| s.get(p)) {
                        Some(ComputedValue::Length(td_css::values::Length::Px(n))) => *n,
                        _ => 0.0,
                    };
                    client.client_width = (item.width
                        - border(Property::BorderLeftWidth)
                        - border(Property::BorderRightWidth))
                    .max(0.0);
                    client.client_height = (item.height
                        - border(Property::BorderTopWidth)
                        - border(Property::BorderBottomWidth))
                    .max(0.0);
                }
                if !item.atomic && inside(item.node) {
                    bounds.include(
                        (tree.rank(item.node), 0),
                        Rect {
                            x: item.x - dx,
                            y: item.y - dy,
                            width: item.width,
                            height: item.height,
                        },
                    );
                }
            }
        }
        client.border = bounds.rect();
        Ok(client)
    }

    /// The border box of block-level control or `button` element `node`,
    /// in the layout's pixels.
    pub fn control_box(&self, node: NodeId) -> Option<Rect> {
        let at = self.geometry_of(node)?;
        let g = self.geometry(at)?;
        let (dx, dy) = self.border_motion(at);
        boxed_control(self.tree(), g).then_some(Rect {
            x: g.border.x - dx,
            y: g.border.y - dy,
            ..g.border
        })
    }

    /// A control's style and its box's width and height, in CSS px, laid
    /// block-level or inline (the first box laid for it), for measuring
    /// its text as paint does; a walk of the lines for an inline one.
    pub fn control_extent(&self, node: NodeId) -> Option<(StyleId, f64, f64)> {
        let block = self
            .geometry_of(node)
            .and_then(|g| self.geometry(g))
            .filter(|g| g.replaced);
        if let Some(g) = block {
            return Some((g.style, g.border.width, g.border.height));
        }
        self.lines()
            .iter()
            .find_map(|line| line.replaced.iter().find(|r| r.node == node))
            .map(|r| (r.style, r.width, r.height))
    }

    /// The block-level control or `button` element drawn at a point in
    /// CSS px of the page `scroll` scrolled, a fixed one's met
    /// unscrolled: its border box, within the clip paint draws it in,
    /// holds the point; the last painted where they overlap, none of
    /// `pointer-events: none`, and none under a box of a higher layer
    /// painting a ground there (`layer_over`) but its own, as a badge
    /// positioned in a button. Only the chunks of boxes reaching the
    /// point's row are looked through.
    pub fn control_box_at(&self, x: f64, y: f64, scroll: (f64, f64)) -> Option<NodeId> {
        let holds = |at: u32| {
            let g = self.geometry(at)?;
            // Drawn: a box not shown takes no point from what is under it.
            if !boxed_control(self.tree(), g) || invisible(&self.styled, g.style) || self.inert(at)
            {
                return None;
            }
            let (px, py) = self.point_for(at, (x, y), scroll);
            let b = g.border;
            let clip = self.outer_clip(at);
            let inside = px >= b.x
                && px < b.x + b.width
                && py >= b.y
                && py < b.y + b.height
                && px >= f64::from(clip.left)
                && px < f64::from(clip.right)
                && py >= f64::from(clip.top)
                && py < f64::from(clip.bottom);
            let shown = inside && self.layer(at) >= self.layer_over(x, y, scroll, Some(at), false);
            shown.then_some(g.node)
        };
        let mut found = None;
        for chunk in 0..self.box_spans.len() {
            if !self.chunk_meets(chunk, y, scroll) {
                continue;
            }
            let start = chunk.saturating_mul(CHUNK);
            let end = start.saturating_add(CHUNK).min(self.painted.len());
            for &at in self.painted.get(start..end).unwrap_or(&[]) {
                if let Some(node) = holds(at) {
                    found = Some(node);
                }
            }
        }
        found
    }

    /// The output's charge and td-web's indexes beside it.
    pub fn bytes(&self) -> usize {
        let spans =
            (self.line_spans.capacity() + self.box_spans.capacity() + self.marker_spans.capacity())
                * core::mem::size_of::<Span>();
        self.layout
            .output_bytes
            .saturating_add(spans)
            .saturating_add(
                self.scroll_pieces.capacity() * core::mem::size_of::<scroll_target::Piece>(),
            )
            .saturating_add(self.scroll.as_ref().map_or(0, scroll::Scrolls::bytes))
            .saturating_add(
                (self.painted.capacity() + self.parents.capacity() + self.node_geometry.capacity())
                    * 4
                    + self.clips.capacity() * core::mem::size_of::<Clip>()
                    + self.outer_clips.capacity() * core::mem::size_of::<(u32, u32)>()
                    + self.pseudo_geometry.capacity() * core::mem::size_of::<PseudoGeometry>()
                    + (self.links.capacity() + self.focusables.capacity())
                        * core::mem::size_of::<(NodeId, u32)>()
                    + self.nesting.as_deref().map_or(0, |(outer, joins)| {
                        outer.capacity() * 4 + joins.capacity() * 8
                    })
                    + self.pictures.fits.capacity() * core::mem::size_of::<Fit>()
                    + self.pictures.short.capacity() * core::mem::size_of::<Short>()
                    + self.pictures.tiles.capacity() * core::mem::size_of::<backdrop::Tile>()
                    + self.pictures.made.capacity() * core::mem::size_of::<backdrop::Made>()
                    + self.stacked.as_deref().map_or(0, Stacked::bytes),
            )
    }
}

// The window thread paints and the render thread lays out from these.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Laid>();
    shared::<Styled>();
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use crate::sheets;
    use crate::tree::Source;
    use std::cell::Cell;
    use td_font::prose::Scale;

    impl Laid {
        /// The bytes `bytes` counts for its refused pictures.
        pub(crate) fn short_bytes(&self) -> usize {
            self.pictures.short.capacity() * core::mem::size_of::<Short>()
        }
    }

    thread_local! {
        /// Whether `Laid::new` sets its flag once laid out, before the walk.
        static SET_BEFORE_WALK: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn before_walk(cancel: &AtomicBool) {
        if SET_BEFORE_WALK.with(Cell::take) {
            cancel.store(true, Ordering::SeqCst);
        }
    }

    pub(crate) const WANT: Want = Want {
        width: 400.0,
        height: 300.0,
        scale: 1,
        zoom: td_layout::viewport::Zoom::NORMAL,
        body: TextFamily::Sans,
        styles: true,
        dark: false,
        pictures: 0,
    };

    /// `markup` parsed, styled and laid for `want` on the cell.
    pub(crate) fn laid_for(markup: &str, source: Source, want: Want) -> Laid {
        laid_with(markup, source, want, None, None)
    }

    /// `laid_for`, with `pictures`, the copies of `reuse` shared.
    pub(crate) fn laid_with(
        markup: &str,
        source: Source,
        want: Want,
        pictures: Option<&Set>,
        reuse: Option<&Laid>,
    ) -> Laid {
        let scale = Scale::new(want.scale).unwrap();
        let cache = Budget::new(1 << 20).unwrap();
        let mut measure = Measure::from_data(None, scale, want.body, &cache);
        laid_measured(
            markup,
            source,
            want,
            &mut measure,
            |_, _| None,
            pictures,
            reuse,
        )
    }

    /// `laid_with`, measured by `measure` with the page fonts `fonts`
    /// makes of the styled page, if any.
    pub(crate) fn laid_measured(
        markup: &str,
        source: Source,
        want: Want,
        measure: &mut Measure,
        fonts: impl FnOnce(&Styled, &Budget) -> Option<crate::faces::PageFonts>,
        pictures: Option<&Set>,
        reuse: Option<&Laid>,
    ) -> Laid {
        let page = Budget::new(256 << 20).unwrap();
        let tree = Tree::parse(markup, source, &page).unwrap();
        laid_tree(
            (page, tree),
            markup.len(),
            want,
            measure,
            fonts,
            pictures,
            reuse,
        )
    }

    pub(crate) fn laid_tree(
        (page, tree): (Budget, Tree),
        input_bytes: usize,
        want: Want,
        measure: &mut Measure,
        fonts: impl FnOnce(&Styled, &Budget) -> Option<crate::faces::PageFonts>,
        pictures: Option<&Set>,
        reuse: Option<&Laid>,
    ) -> Laid {
        let tree = BudgetShared::new(&page, tree).unwrap();
        let environment = want.environment();
        let (set, omitted, bases) =
            sheets::compile(&tree, None, want.styles, &environment, &page).unwrap();
        let limits = Limits {
            input: td_layout::MAX_INPUT,
            style_attributes: want.styles,
            ..Limits::default()
        };
        let coloured = sheets::coloured(&tree, None);
        let styled = Styled::new(
            tree,
            &set,
            &bases,
            input_bytes,
            limits,
            omitted,
            coloured,
            &page,
        )
        .unwrap();
        if let Some(fonts) = fonts(&styled, &page) {
            measure.set_fonts(Some(BudgetShared::new(&page, fonts).unwrap()));
        }
        let styled = BudgetShared::new(&page, styled).unwrap();
        Laid::new(
            styled,
            measure,
            want,
            0,
            &AtomicBool::new(false),
            &page,
            pictures,
            reuse,
        )
        .unwrap()
    }

    #[test]
    fn drawing_revision_tracks_variables_across_refits_and_fresh_cascades() {
        let render = |series: &str, unrelated: &str| {
            laid(&format!(
                "<body style='--series:{series}'>\
                 <span style='color:{unrelated}'>links</span>\
                 <svg width=12 height=12><rect fill='var(--series)'/></svg>\
                 <svg width=12 height=12><rect fill='red'/></svg>"
            ))
        };
        let keys = |laid: &Laid| {
            let pictures = laid.tree().pictures();
            (
                laid.drawing_revision(pictures[0]),
                laid.drawing_revision(pictures[1]),
            )
        };
        let page = render("blue", "green");
        let memory = Budget::new(16 << 20).unwrap();
        let want = Want {
            width: 415.,
            ..WANT
        };
        let refit = Laid::new(
            page.styled_ref().try_clone().unwrap(),
            &mut crate::pipeline::tests::measure(want),
            want,
            0,
            &AtomicBool::new(false),
            &memory,
            None,
            Some(&page),
        )
        .unwrap();
        let original = keys(&page);
        assert_eq!(keys(&refit), original);
        assert_eq!(keys(&render("blue", "red")), original);
        let changed = keys(&render("red", "red"));
        assert_ne!(changed.0, original.0);
        assert_eq!(changed.1, original.1);
    }

    #[test]
    fn line_breaks_live_text_keeps_its_numeric_class() {
        let page = laid("<body style='margin:0'>1/2");
        let id = page.lines()[0].fragments[0].node;
        let mut m = crate::pipeline::tests::measure(WANT);
        assert!(page.same_metrics(&mut m, id, "1/2", "3/2", &mut 3));
        assert!(!page.same_metrics(&mut m, id, "1/2", "a/2", &mut 3));
    }

    pub(crate) fn laid(markup: &str) -> Laid {
        laid_for(markup, Source::Markup, WANT)
    }

    #[test]
    fn client_boxes_include_padding_and_leave_fixed_boxes_in_place() {
        let page = laid("<body style='margin:0'><div id=b style='width:30px;height:20px;padding:4px;border:2px solid'></div>\
                        <div style='position:fixed;left:12px;top:14px'><div id=f style='height:8px;width:9px'></div></div>\
                        <i id=h style='display:none'>absent</i>");
        let query = |id| {
            let node = page.tree().target(id).unwrap();
            page.client_box(node, (5.0, 9.0), || Ok::<_, ()>(()))
                .unwrap()
        };
        let b = query("b");
        assert_eq!(
            b.border,
            Rect {
                x: -5.0,
                y: -9.0,
                width: 42.0,
                height: 32.0
            }
        );
        assert_eq!((b.client_width, b.client_height), (38.0, 28.0));
        assert_eq!(
            query("f").border,
            Rect {
                x: 12.0,
                y: 14.0,
                width: 9.0,
                height: 8.0
            }
        );
        assert_eq!(query("h"), ClientBox::default());
    }

    #[test]
    fn client_boxes_union_inline_runs_and_charge_visits() {
        let page = laid(
            "<body style='margin:0'><p style='margin:0'><span id=s>one<br>two</span> outside</p>",
        );
        let node = page.tree().target("s").unwrap();
        let mut count = 0;
        let b = page
            .client_box(node, (0.0, 4.0), || {
                count += 1;
                Ok::<_, ()>(())
            })
            .unwrap();
        assert!(count >= 4);
        let [first, second] = page.lines() else {
            panic!()
        };
        assert_eq!(b.border.y, first.y - 4.0);
        assert_eq!(b.border.height, second.y + second.height - first.y);
        assert!(b.border.width >= first.width && b.border.width < second.width);
        assert_eq!(b.client_width, 0.0);
        assert_eq!(page.client_box(node, (0.0, 0.0), || Err(42)), Err(42));
    }

    #[test]
    fn a_degenerate_fragment_extends_a_box_with_area() {
        let mut bounds = Bounds::default();
        let first = Rect {
            x: 2.0,
            y: 5.0,
            width: 12.0,
            height: 0.0,
        };
        bounds.include((10, 0), Rect::default());
        bounds.include((1, 0), first);
        bounds.include(
            (2, 0),
            Rect {
                x: 18.0,
                y: 4.0,
                width: 0.0,
                height: 7.0,
            },
        );
        assert_eq!(bounds.rect(), first);
        let mut bounds = Bounds::default();
        bounds.include((0, 0), Rect::default());
        bounds.include((1, 0), first);
        bounds.include(
            (2, 0),
            Rect {
                x: 18.0,
                y: 4.0,
                width: 2.0,
                height: 7.0,
            },
        );
        assert_eq!(
            bounds.rect(),
            Rect {
                x: 2.0,
                y: 4.0,
                width: 18.0,
                height: 7.0
            }
        );
    }

    #[test]
    fn a_zero_area_after_block_follows_ordinary_children() {
        for markup in [
            "<style>a::after {display:block;content:'';width:29px;height:0}</style>\
             <a id=a href='/x'><div style='width:17px;height:0'></div></a>",
            "<style>a::after {display:inline-block;content:'';width:29px;height:0}</style>\
             <a id=a href='/x'><div style='width:17px;height:0'></div></a>",
        ] {
            let page = laid(markup);
            let a = page.tree().target("a").unwrap();
            let rect = page
                .client_box(a, (0.0, 0.0), || Ok::<_, ()>(()))
                .unwrap()
                .border;
            assert_eq!((rect.width, rect.height), (17.0, 0.0), "{markup}");
        }
    }

    #[test]
    fn client_boxes_cover_block_children_and_inline_replacements() {
        let page = laid("<body style='margin:0'><a id=a href='/p'><div style='width:140px;height:31px'><div style='width:500px'>Title</div></div>\
          <span style='position:absolute;width:400px'>abs</span>\
          <span style='position:fixed;width:400px'>fixed</span>\
          <span style='float:left;width:230px'>float</span></a>\
          <span id=b><span style='display:inline-block;width:8px;height:6px;white-space:nowrap'>overflowing text</span></span>\
          <img id=i style='width:45px;height:7px;border:2px solid' src='i'>\
          <div style='position:fixed;left:9px;top:17px'><span id=f>fixed</span></div>");
        let query = |id, scroll| {
            let node = page.tree().target(id).unwrap();
            page.client_box(node, scroll, || Ok::<_, ()>(())).unwrap()
        };
        let block = query("a", (0.0, 0.0)).border;
        assert_eq!((block.width, block.height), (140.0, 31.0));
        let atomic = query("b", (0.0, 0.0)).border;
        assert_eq!((atomic.width, atomic.height), (8.0, 6.0));
        let image = query("i", (0.0, 0.0));
        assert_eq!((image.client_width, image.client_height), (45.0, 7.0));
        assert_eq!(image.border.width, 49.0);
        let placed = query("f", (12.0, 40.0));
        assert!(placed.border.width > 0.0);
        assert_eq!(placed, query("f", (0.0, 0.0)));
        let mut count = 0;
        let node = page.tree().target("i").unwrap();
        assert_eq!(
            page.client_box(node, (0.0, 0.0), || {
                count += 1;
                if count == 5 {
                    Err(42)
                } else {
                    Ok(())
                }
            }),
            Err(42)
        );
    }

    /// Viewport units size a box by the viewport the page is styled for.
    #[test]
    fn viewport_units_are_the_viewport_laid() {
        let markup = "<body style=margin:0><div id=v style=width:50vw;height:10vh></div>\
                      <div id=m style=\"width:calc(10vmax + 1px);height:10vmin\"></div>";
        for (width, height) in [(400.0, 300.0), (600.0, 1000.0)] {
            let page = laid_for(
                markup,
                Source::Markup,
                Want {
                    width,
                    height,
                    ..WANT
                },
            );
            let border = |id: &str| {
                let node = page.tree().target(id).unwrap();
                let g = page.layout.boxes.iter().find(|g| g.node == node).unwrap();
                (g.border.width, g.border.height)
            };
            assert_eq!(border("v"), (width / 2.0, height / 10.0));
            assert_eq!(
                border("m"),
                (width.max(height) / 10.0 + 1.0, width.min(height) / 10.0)
            );
        }
    }

    /// A point over a positioned box points at its lines, not at those of
    /// a lower layer it covers; over a faded one, through it.
    #[test]
    fn a_point_over_a_positioned_box_takes_its_lines_not_those_it_covers() {
        let page = |fade: &str| {
            laid(&format!(
                "<body style=margin:0><p style=margin:0>base text here</p>\
                 <div style='position:absolute;top:0;left:0;width:300px;height:40px;{fade}'>\
                 top</div>"
            ))
        };
        let text = |laid: &Laid, x: f64, y: f64| {
            let at = crate::text::line_at(laid, x, y).unwrap();
            let line = &laid.lines()[at];
            line.fragments
                .iter()
                .map(|f| laid.styled().styled().fragment_text(f).unwrap())
                .collect::<String>()
        };
        let shown = page("background:#fff");
        assert!(shown.layer_count() > 1);
        assert_eq!(text(&shown, 2.0, 5.0), "top");
        assert_eq!(text(&shown, 100.0, 5.0), "top");
        // A faded box still takes the point, as CSS has it; one of
        // `pointer-events: none` covers nothing, nor are its lines
        // pointed at, what it holds inheriting it.
        let faded = page("background:#fff;opacity:0");
        assert_eq!(text(&faded, 100.0, 5.0), "top");
        let inert = page("background:#fff;pointer-events:none");
        assert_eq!(text(&inert, 100.0, 5.0), "base text here");
        assert_eq!(text(&inert, 2.0, 5.0), "base text here");
        let beside = laid(
            "<body style=margin:0><p style=margin:0>base text here</p>\
             <div style='position:absolute;top:0;left:300px;pointer-events:none'>\
             <p style=margin:0>top</p></div>",
        );
        assert_eq!(text(&beside, 305.0, 5.0), "base text here");
        // Nor does a hidden box, or one its containing block clips away.
        let hidden = page("background:#fff;visibility:hidden");
        assert_eq!(text(&hidden, 100.0, 5.0), "base text here");
        let clipped = laid(
            "<body style=margin:0><p style=margin:0>base text here</p>\
             <div style='position:relative;overflow:hidden;height:0'>\
             <div style='position:absolute;top:-30px;width:300px;height:40px;\
             background:#fff'></div></div>",
        );
        assert_eq!(text(&clipped, 100.0, 5.0), "base text here");
        // A gradient covers its padding box, not a transparent border
        // band around it.
        let ringed = laid(
            "<body style=margin:0><p style=margin:0>base text here</p>\
             <div style='position:absolute;top:0;left:0;width:300px;height:40px;\
             border:20px solid transparent;background:linear-gradient(#fff, #fff)'>\
             top</div>",
        );
        assert_eq!(ringed.layer_at(5.0, 5.0, (0.0, 0.0)), 0);
        assert!(ringed.layer_at(100.0, 50.0, (0.0, 0.0)) > 0);
        assert_eq!(text(&ringed, 100.0, 5.0), "base text here");
        // A background picture covers nothing, whether or not it has
        // come: it may be translucent or lie in a corner.
        let pictured = laid(
            "<body style=margin:0><p style=margin:0>base text here</p>\
             <div style='position:absolute;top:0;left:0;width:300px;height:40px;\
             background:url(icon.png) no-repeat'>top</div>",
        );
        assert_eq!(pictured.layer_at(100.0, 30.0, (0.0, 0.0)), 0);
        assert_eq!(text(&pictured, 100.0, 5.0), "base text here");
        // Without one, the page is one layer.
        assert_eq!(laid("<p>a").layer_count(), 1);
    }

    /// A float's box, and those in it, paint after the in-flow boxes
    /// of the page, whose backgrounds would otherwise cover it; the rest
    /// keep tree order, an ancestor before its descendants.
    #[test]
    fn floats_paint_after_the_boxes_in_flow() {
        let page = laid(
            "<body style=margin:0><div id=f style=float:left;width:40px;height:40px>\
             <p id=in style=margin:0>x</p><div id=g style=float:left>y</div></div>\
             <div id=a style=background:blue>text</div>",
        );
        let at = |id: &str| {
            let node = page.tree().target(id).unwrap();
            let geometry = page
                .layout
                .boxes
                .iter()
                .position(|g| g.node == node)
                .unwrap() as u32;
            page.painted().iter().position(|&p| p == geometry).unwrap()
        };
        assert!(at("a") < at("f"));
        assert!(at("f") < at("in") && at("in") < at("g"));
        // A float within a float after its float's in-flow boxes.
        let page = laid(
            "<body style=margin:0><div id=f style=float:left;width:200px>\
             <div id=g style=float:left;width:50px;height:50px>y</div>\
             <p id=in style=margin:0;background:blue>text text</p></div>",
        );
        let at = |id: &str| {
            let node = page.tree().target(id).unwrap();
            let geometry = page
                .layout
                .boxes
                .iter()
                .position(|g| g.node == node)
                .unwrap() as u32;
            page.painted().iter().position(|&p| p == geometry).unwrap()
        };
        assert!(at("f") < at("in") && at("in") < at("g"));
        // A caption laid after the rows holds a float: the rows are not
        // in it.
        let page = laid(
            "<body><table><tr><td>r1</td></tr><caption>\
             <div style=float:left>x</div>cap</caption>\
             <tr><td id=r2>r2</td></tr></table><p id=after>after</p>",
        );
        let at = |id: &str| {
            let node = page.tree().target(id).unwrap();
            let geometry = page
                .layout
                .boxes
                .iter()
                .position(|g| g.node == node)
                .unwrap() as u32;
            page.painted().iter().position(|&p| p == geometry).unwrap()
        };
        assert!(at("r2") < at("after"));
        let plain = laid("<body><div id=a>a</div><div id=b>b</div>");
        let node = |id: &str| plain.tree().target(id).unwrap();
        let order: Vec<_> = plain
            .painted()
            .iter()
            .map(|&p| plain.layout.boxes[p as usize].node)
            .filter(|&n| n == node("a") || n == node("b"))
            .collect();
        assert_eq!(order, [node("a"), node("b")]);
    }

    /// An inline-block's lines lie within the line holding it, one in it
    /// within its; its box paints after the in-flow boxes around it,
    /// whose backgrounds would otherwise cover it, and one in it after it.
    #[test]
    fn inline_blocks_nest_their_lines_and_paint_after_the_blocks_around_them() {
        let page = laid(
            "<body style=margin:0><div id=a style=background:blue>one \
             <span id=b style=display:inline-block;background:red>in it<br>\
             two <span id=i style=display:inline-block>three</span></span> after</div>\
             <div id=c style=background:green>next</div>",
        );
        assert!(page.styled().styled().has_inline_blocks());
        let texts: Vec<String> = page
            .lines()
            .iter()
            .map(|line| {
                line.fragments
                    .iter()
                    .map(|f| crate::text::fragment_text(&page, f))
                    .collect()
            })
            .collect();
        assert_eq!(texts, ["one  after", "in it", "two ", "three", "next"]);
        let outer: Vec<_> = (0..5).map(|line| page.outer(line)).collect();
        assert_eq!(outer, [None, Some(0), Some(0), Some(2), None]);
        let at = |id: &str| {
            let node = page.tree().target(id).unwrap();
            let geometry = page
                .layout
                .boxes
                .iter()
                .position(|g| g.node == node)
                .unwrap() as u32;
            page.painted().iter().position(|&p| p == geometry).unwrap()
        };
        assert!(at("a") < at("c") && at("c") < at("b") && at("b") < at("i"));
        // Its placeholder is no picture to fit.
        assert!(page.fits().next().is_none());
    }

    /// An inline table is laid as an inline-block: its cells' lines lie
    /// within the line holding it, and it and its cells paint after the
    /// in-flow boxes around it.
    #[test]
    fn inline_tables_nest_their_lines_and_paint_after_the_blocks_around_them() {
        let page = laid(
            "<body style=margin:0><div id=a style=background:blue>one \
             <table id=t style=display:inline-table;background:red><tr>\
             <td id=d style=background:white>in it<td>two</table> after</div>\
             <div id=c style=background:green>next</div>",
        );
        assert!(page.styled().styled().has_inline_blocks());
        let texts: Vec<String> = page
            .lines()
            .iter()
            .map(|line| {
                line.fragments
                    .iter()
                    .map(|f| crate::text::fragment_text(&page, f))
                    .collect()
            })
            .collect();
        assert_eq!(texts, ["one  after", "in it", "two", "next"]);
        let outer: Vec<_> = (0..4).map(|line| page.outer(line)).collect();
        assert_eq!(outer, [None, Some(0), Some(0), None]);
        let at = |id: &str| {
            let node = page.tree().target(id).unwrap();
            let geometry = page
                .layout
                .boxes
                .iter()
                .position(|g| g.node == node)
                .unwrap() as u32;
            page.painted().iter().position(|&p| p == geometry).unwrap()
        };
        assert!(at("a") < at("c") && at("c") < at("t") && at("t") < at("d"));
        assert!(page.fits().next().is_none());
    }

    /// A flex item paints as an inline-block does (Flexbox 1 §5.4): after
    /// the in-flow boxes around its container, so a block pulled up over
    /// it does not cover it; items among themselves in tree order.
    #[test]
    fn flex_items_paint_after_the_blocks_around_them() {
        let page = laid(
            "<body style=margin:0><div id=x style=display:flex;background:blue>\
             <div id=a style=background:red;width:50px><p id=p style=background:white>in\
             </div><div id=b style=background:green;margin-left:-20px>two</div></div>\
             <div id=c style=background:yellow;margin-top:-10px>next</div>",
        );
        assert!(page.styled().styled().has_flex());
        let at = |id: &str| {
            let node = page.tree().target(id).unwrap();
            let geometry = page
                .layout
                .boxes
                .iter()
                .position(|g| g.node == node)
                .unwrap() as u32;
            page.painted().iter().position(|&p| p == geometry).unwrap()
        };
        assert!(at("x") < at("c"), "the container before the block after it");
        assert!(at("c") < at("a") && at("a") < at("p") && at("p") < at("b"));
        // Without flex, tree order.
        let page = laid(
            "<body style=margin:0><div id=x style=background:blue>\
             <div id=a style=background:red;width:50px><p id=p style=background:white>in\
             </div><div id=b style=background:green;margin-left:-20px>two</div></div>\
             <div id=c style=background:yellow;margin-top:-10px>next</div>",
        );
        assert!(!page.styled().styled().has_flex());
        let ranks: Vec<u32> = page
            .painted()
            .iter()
            .map(|&at| page.tree().rank(page.geometry(at).unwrap().node))
            .collect();
        assert!(ranks.windows(2).all(|w| w[0] <= w[1]), "{ranks:?}");
    }

    /// A grid item paints as a flex item does (Grid 2 §9): after the
    /// in-flow boxes around its container, items among themselves in tree
    /// order whatever their placement.
    #[test]
    fn grid_items_paint_after_the_blocks_around_them() {
        let page = laid(
            "<body style=margin:0><div id=x style='display:grid;grid-template-columns:50px 50px;\
             background:blue'><div id=b style='grid-column:2;background:green'>two</div>\
             <div id=a style='grid-row:1;grid-column:1;background:red'><p id=p \
             style=background:white>in</div></div>\
             <div id=c style=background:yellow;margin-top:-10px>next</div>",
        );
        assert!(page.styled().styled().has_grid());
        assert!(!page.styled().styled().has_flex());
        let at = |id: &str| {
            let node = page.tree().target(id).unwrap();
            let geometry = page
                .layout
                .boxes
                .iter()
                .position(|g| g.node == node)
                .unwrap() as u32;
            page.painted().iter().position(|&p| p == geometry).unwrap()
        };
        assert!(at("x") < at("c"), "the container before the block after it");
        assert!(at("c") < at("b") && at("b") < at("a") && at("a") < at("p"));
        // Without grid, tree order.
        let page = laid(
            "<body style=margin:0><div id=x style=background:blue>\
             <div id=b style=background:green>two</div><div id=a style=background:red>\
             <p id=p style=background:white>in</div></div>\
             <div id=c style=background:yellow;margin-top:-10px>next</div>",
        );
        assert!(!page.styled().styled().has_grid());
        let ranks: Vec<u32> = page
            .painted()
            .iter()
            .map(|&at| page.tree().rank(page.geometry(at).unwrap().node))
            .collect();
        assert!(ranks.windows(2).all(|w| w[0] <= w[1]), "{ranks:?}");
    }

    #[test]
    fn boxes_are_painted_in_tree_order_and_clip_their_descendants() {
        let laid = laid(
            "<body style=margin:0><div id=a style='overflow:hidden;height:20px;\
             border-left:5px solid'><p id=b style=margin:0>x<p id=c>y</div><p id=d>z",
        );
        let tree = laid.tree();
        let ranks: Vec<u32> = laid
            .painted()
            .iter()
            .map(|&at| tree.rank(laid.geometry(at).unwrap().node))
            .collect();
        assert!(ranks.windows(2).all(|w| w[0] <= w[1]), "{ranks:?}");
        let b = laid.geometry_of(tree.target("b").unwrap()).unwrap();
        let clip = laid.clip(b);
        assert_eq!((clip.left, clip.top, clip.bottom), (5.0, 0.0, 20.0));
        let d = laid.geometry_of(tree.target("d").unwrap()).unwrap();
        assert_eq!(laid.clip(d), Clip::NONE);
        assert_eq!(
            laid.geometry(laid.parent(b).unwrap()).unwrap().node,
            tree.target("a").unwrap()
        );
    }

    #[test]
    fn links_are_listed_once_in_tree_order_with_their_first_line() {
        let laid = laid(
            "<p><a href=1>one</a><p><a href=2>two<br>more</a><a href=hidden style=display:none>h</a>\
             <p><img alt=pic><a href=3><img alt=x></a>",
        );
        let hrefs: Vec<_> = laid
            .links()
            .iter()
            .map(|&(link, line)| (laid.tree().href(link).unwrap(), line))
            .collect();
        assert_eq!(hrefs, [("1", 0), ("2", 1), ("3", 3)]);
    }

    #[test]
    fn an_image_lays_its_alt_text_line_or_nothing() {
        let laid = laid("<body style=margin:0><img alt=abcd><img>");
        let replaced: Vec<_> = laid.lines()[0]
            .replaced
            .iter()
            .map(|r| (r.width, r.height))
            .collect();
        assert_eq!(replaced, [(32.0, 16.0), (0.0, 0.0)]);
    }

    #[test]
    fn the_walk_up_to_an_ancestors_geometry_reads_the_flag_every_interval() {
        // Each block's walk passes the inline elements over it, which have
        // no geometry of their own.
        let markup = format!("{}{}", "<span>".repeat(200), "<p>x".repeat(100));
        let laid = laid(&markup);
        let memory = Budget::new(64 << 20).unwrap();
        let walk = |cancelled: &mut dyn FnMut() -> bool| {
            ancestry(
                &laid.layout,
                laid.styled(),
                laid.painted(),
                cancelled,
                &memory,
            )
        };
        let mut reads = 0usize;
        let whole = walk(&mut || {
            reads += 1;
            false
        })
        .unwrap();
        assert_eq!(whole.parents.as_slice(), laid.parents.as_slice());
        assert_eq!(whole.clips.as_slice(), laid.clips.as_slice());
        assert_eq!(
            whole.node_geometry.as_slice(),
            laid.node_geometry.as_slice()
        );
        // 100 walks of at least 200 steps.
        assert!(reads >= 100 * 200 / WALK_INTERVAL, "{reads}");
        assert!(reads <= (laid.painted().len() * 260).div_ceil(WALK_INTERVAL));
        // Cancelled at the first read, and partway.
        assert!(matches!(walk(&mut || true), Err(Error::Cancelled)));
        let mut reads = 0usize;
        let partway = walk(&mut || {
            reads += 1;
            reads == 3
        });
        assert!(matches!(partway, Err(Error::Cancelled)));
        assert_eq!(reads, 3);
    }

    #[test]
    fn a_layout_cancelled_before_its_walk_gives_cancelled() {
        let page = Budget::new(64 << 20).unwrap();
        let tree =
            BudgetShared::new(&page, Tree::parse("<p>a", Source::Markup, &page).unwrap()).unwrap();
        let environment = sheets::environment(400.0, 300.0, 1);
        let (set, omitted, bases) =
            sheets::compile(&tree, None, true, &environment, &page).unwrap();
        let styled = Styled::new(
            tree,
            &set,
            &bases,
            4,
            Limits::default(),
            omitted,
            false,
            &page,
        )
        .unwrap();
        drop(set);
        let styled = BudgetShared::new(&page, styled).unwrap();
        let used = page.used();
        let mut measure = Measure::from_data(None, Scale::new(1).unwrap(), WANT.body, &page);
        let cancel = AtomicBool::new(false);
        SET_BEFORE_WALK.with(|set| set.set(true));
        let laid = Laid::new(
            styled.try_clone().unwrap(),
            &mut measure,
            WANT,
            0,
            &cancel,
            &page,
            None,
            None,
        );
        assert!(matches!(laid, Err(Error::Cancelled)));
        assert!(!SET_BEFORE_WALK.with(Cell::get));
        assert_eq!(page.used(), used);
    }

    #[test]
    fn decorations_propagate_to_descendants() {
        let laid = laid("<u><b>x</b></u><s>y</s>");
        let styled = laid.styled();
        let tree = laid.tree();
        let at = |name: &str| {
            let mut node = Some(tree.document().root());
            while let Some(id) = node {
                if tree
                    .document()
                    .node(id)
                    .unwrap()
                    .element()
                    .is_some_and(|e| e.name.as_str() == name)
                {
                    return styled.box_of(id).unwrap();
                }
                node = tree.next(id, false);
            }
            panic!("{name}");
        };
        assert_eq!(styled.decorations(at("b")), UNDERLINE);
        assert_eq!(styled.decorations(at("s")), LINE_THROUGH);
    }

    /// A box within td-ui's bounds is copied whole, however large; one
    /// past them by the least whole factor holding the copy within them
    /// and its share of the term, by an axis, by the pixels or by the
    /// share, its copy covering the box.
    #[test]
    fn object_fit_cover_factor_uses_exact_integer_bounds() {
        if let Ok(side) = usize::try_from((1_u64 << 53) + 3) {
            assert_eq!(within(side, side, 1), side);
        }
    }

    #[test]
    fn a_box_past_td_uis_bounds_is_copied_at_the_least_factor_within() {
        use td_pixels::{MAX_PICTURE_AXIS, MAX_PICTURE_PIXELS};
        let all = MAX_PICTURE_PIXELS;
        assert_eq!(within(1, 1, 1), 1);
        // Within the bounds: whole, past the share.
        assert_eq!(within(MAX_PICTURE_AXIS, 2048, 1), 1);
        assert_eq!(within(MAX_PICTURE_AXIS + 1, 1, all), 2);
        assert_eq!(within(1, MAX_PICTURE_AXIS + 1, all), 2);
        assert_eq!(within(800, 32000, all), 4);
        // Each axis halved, then the pixels twice more.
        assert_eq!(within(16384, 16384, all), 4);
        // 64,000,000 pixels: a copy at 2 is 16,000,000, within.
        assert_eq!(within(8000, 8000, all), 2);
        assert_eq!(within(8192, 4096, all), 2);
        // 16 Mi pixels exactly: within.
        assert_eq!(within(8192, 2048, all), 1);
        // A quarter of 48 MiB of pixels: the factor rises past the bounds'
        // 3 (a 42 MiB copy) to 6, a 1667 square.
        let share = (48 << 20) / 4 / 4;
        assert_eq!(within(10000, 10000, all), 3);
        assert_eq!(within(10000, 10000, share), 6);
        // `copy_factor` is the share of a term's limit, as `fit` holds it.
        let term = Budget::new(48 << 20).unwrap();
        assert_eq!(copy_factor(10000, 10000, &term), 6);
        assert_eq!(copy_factor(401, 16001, &term), 2);
        assert_eq!(copy_factor(800, 600, &term), 1);
        // A thin one past an axis, many steps from where it starts.
        assert_eq!(within(1, 9001, 1000), 10);
        // A share past td-ui's pixels is held to them.
        assert_eq!(within(8000, 8000, usize::MAX), 2);
        // No share at all is one pixel's.
        assert_eq!(within(9000, 9000, 0), 9000);
        for (w, h, most) in [
            (5000, 5000, all),
            (8193, 8193, all),
            (100_000, 3, all),
            (3, 1 << 30, all),
            (10000, 10000, share),
            (401, 16001, share),
            (1, 9001, 1000),
        ] {
            let k = within(w, h, most);
            let (cw, ch) = (w.div_ceil(k), h.div_ceil(k));
            assert!(cw <= MAX_PICTURE_AXIS && ch <= MAX_PICTURE_AXIS, "{w}x{h}");
            assert!(cw * ch <= most.min(all), "{w}x{h}");
            assert!(cw * k >= w && ch * k >= h, "{w}x{h}");
            // The least: one fewer does not hold.
            if k > 1 {
                let (pw, ph) = (w.div_ceil(k - 1), h.div_ceil(k - 1));
                let held =
                    pw <= MAX_PICTURE_AXIS && ph <= MAX_PICTURE_AXIS && pw * ph <= most.min(all);
                assert!(!held, "{w}x{h} {k}");
            }
        }
    }
}
