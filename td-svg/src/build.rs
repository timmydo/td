//! The walk from the root `svg` to the drawing (DESIGN.md §4).
//!
//! What an element's own markup says is read once and kept per node: its
//! winning declarations, its transform, its lengths as given and what its
//! kind reads besides, and its geometry. Drawing it again, as a `use`
//! does, costs only the resolution against its parent and viewport and
//! the ops it emits.

use crate::attribute;
use crate::index::{Index, Key};
use crate::model::{
    AspectRatio, Clip, ClipShape, ClipUse, Drawing, Edges, Fill, Gradient, GradientKind, Op, Paint,
    Rect, Segment, Shape, Span, Spread, Stop, Stroke, Transform, Units, Viewport,
    DEFAULT_OBJECT_SIZE,
};
use crate::number::{self, Length};
use crate::path::{self, Sink};
use crate::style::{
    self, Dense, Matching, Names, Own, PaintSpec, Property, Reader, Sheets, Style, Value,
};
use crate::transform::{self, ViewBox};
use crate::{
    Error, Limit, Options, Work, MAX_CLIPS, MAX_CLIP_NEST, MAX_CLIP_WORK, MAX_DASHES, MAX_DEPTH,
    MAX_ELEMENTS, MAX_GRADIENTS, MAX_GRADIENT_CHAIN, MAX_LAYERS, MAX_OPS, MAX_SEGMENTS, MAX_STOPS,
    MAX_USE_DEPTH,
};
use td_alloc::{Budget, BudgetVec};
use td_html::document::{Document, Element, Namespace, NodeId};

/// What a visit costs besides what it reads: the elements and ops it
/// touches.
const VISIT: usize = 8;

fn room<T>(result: Result<T, td_alloc::BudgetError>) -> Result<T, Error> {
    result.map_err(|_| Error::Memory)
}

/// The elements the walk draws; any other draws nothing (DESIGN.md §4).
const DRAWN: &[&str] = &[
    "g", "a", "svg", "switch", "use", "path", "rect", "circle", "ellipse", "line", "polyline",
    "polygon",
];

const SHAPES: &[&str] = &[
    "path", "rect", "circle", "ellipse", "line", "polyline", "polygon",
];

/// The conditions a `switch` child may name, which it does not evaluate.
const CONDITIONS: &[&str] = &["requiredExtensions", "requiredFeatures", "systemLanguage"];

/// The length attributes each element reads, by position.
fn length_names(name: &str) -> &'static [&'static str] {
    match name {
        "svg" | "symbol" | "use" => &["x", "y", "width", "height"],
        "rect" => &["x", "y", "width", "height", "rx", "ry"],
        "circle" => &["cx", "cy", "r"],
        "ellipse" => &["cx", "cy", "rx", "ry"],
        "line" | "linearGradient" => &["x1", "y1", "x2", "y2"],
        "radialGradient" => &["cx", "cy", "r", "fx", "fy", "fr"],
        _ => &[],
    }
}

// Positions in `length_names`.
const X: usize = 0;
const Y: usize = 1;
const WIDTH: usize = 2;
const HEIGHT: usize = 3;
const RX: usize = 4;
const RY: usize = 5;
const CX: usize = 0;
const CY: usize = 1;
const R: usize = 2;
const ELLIPSE_RX: usize = 2;
const ELLIPSE_RY: usize = 3;
const FX: usize = 3;
const FY: usize = 4;
const FR: usize = 5;
const X1: usize = 0;
const Y1: usize = 1;
const X2: usize = 2;
const Y2: usize = 3;

/// The axes of the viewport a read took a percentage of: its width, its
/// height, or both, as its diagonal is.
const ACROSS: u8 = 1;
const DOWN: u8 = 2;
const BOTH: u8 = 3;

/// A reference to resolve a percentage against, and its axes.
#[derive(Clone, Copy)]
struct Of(f32, u8);

/// Whether viewports `a` and `b` agree on the `axes` read.
fn agree(axes: u8, a: (f32, f32), b: (f32, f32)) -> bool {
    (axes & ACROSS == 0 || a.0 == b.0) && (axes & DOWN == 0 || a.1 == b.1)
}

/// A length attribute as given.
#[derive(Clone, Copy, PartialEq)]
enum Given {
    Absent,
    /// In error: as if absent, but it stops a gradient's chain.
    Invalid,
    Is(Length),
}

impl Given {
    fn read(text: Option<&str>) -> Self {
        match text {
            None => Self::Absent,
            Some(text) => number::length(text).map_or(Self::Invalid, Self::Is),
        }
    }
}

/// The clips an element is drawn through, outermost first, each with the
/// group whose bounding box it still waits for (0 for none).
#[derive(Clone, Copy, PartialEq)]
struct Chain {
    uses: [Option<(ClipUse, u32)>; MAX_CLIP_NEST],
    len: usize,
    /// A clip it had no room for, or a viewport clipped to nothing: what
    /// is drawn through it is not drawn.
    lost: bool,
}

impl Chain {
    const EMPTY: Self = Self {
        uses: [None; MAX_CLIP_NEST],
        len: 0,
        lost: false,
    };

    fn full(&self) -> bool {
        self.len >= MAX_CLIP_NEST
    }

    /// One more inside these; past `MAX_CLIP_NEST`, lost.
    fn add(&mut self, clip_use: ClipUse, waiting: u32) {
        match self.uses.get_mut(self.len) {
            Some(slot) => {
                *slot = Some((clip_use, waiting));
                self.len += 1;
            }
            None => self.lost = true,
        }
    }

    /// A viewport's clip, `clip_use` of `unit`, the unit square: merged
    /// into a viewport clip already held where the two are axis-aligned
    /// to each other, as intersecting rectangles are one, else added.
    fn viewport(&mut self, clip_use: ClipUse, unit: u32) {
        for (held, waiting) in self.uses.iter_mut().flatten() {
            if held.clip != unit || *waiting != 0 {
                continue;
            }
            let Some(inverse) = held.transform.invert() else {
                continue;
            };
            let relative = inverse.then_inner(clip_use.transform);
            let scale = relative.a.abs() + relative.d.abs();
            if relative.b.abs() > scale * 1e-6 || relative.c.abs() > scale * 1e-6 {
                continue;
            }
            match held
                .bounds
                .intersect(clip_use.bounds.mapped(relative).clamped())
            {
                Some(bounds) => held.bounds = bounds,
                None => self.lost = true,
            }
            return;
        }
        self.add(clip_use, 0);
    }
}

/// Where the walk is: the transform to the root's user space, the style
/// to inherit, how deep, and what an ancestor applies.
#[derive(Clone, Copy)]
struct At {
    transform: Transform,
    style: Style,
    depth: usize,
    uses: usize,
    /// The `use` elements it is drawn within, outermost first.
    hosts: [Option<NodeId>; MAX_USE_DEPTH],
    layers: usize,
    /// Group opacity folded into shapes past `MAX_LAYERS`.
    fold: f32,
    clips: Chain,
    /// The nearest viewport's size, which percentages are of.
    viewport: (f32, f32),
}

impl At {
    fn diagonal(&self) -> f32 {
        let (w, h) = self.viewport;
        let (w, h) = (f64::from(w), f64::from(h));
        number::clamp(td_math::f64::sqrt((w * w + h * h) / 2.0)) as f32
    }
}

/// A shape's geometry: a span of segments and its bounds.
type Geometry = Option<(Span, Rect)>;

/// What an element's kind reads besides its lengths.
#[derive(Clone, Copy)]
enum Reads {
    None,
    /// An `svg` or `symbol`.
    Viewport {
        symbol: bool,
        view_box: ViewBox,
        aspect: AspectRatio,
    },
    /// A `use`'s element.
    Use(Option<NodeId>),
    /// The child a `switch` draws.
    Switch(Option<NodeId>),
    Gradient(Gradients),
    /// A `clipPath`'s units.
    Clip(Units),
    /// A `stop`'s offset.
    Stop(f32),
}

/// A gradient's own attributes; each one absent is its `href`'s.
#[derive(Clone, Copy)]
struct Gradients {
    linear: bool,
    next: Option<NodeId>,
    units: Option<Units>,
    spread: Option<Spread>,
    transform: Option<Transform>,
    /// Whether it has `stop` children.
    stops: bool,
}

/// What a node's own markup says, read on its first visit.
#[derive(Clone, Copy)]
struct Node {
    declared: Span,
    transform: Transform,
    /// Its `length_names`, as given, in the length pool.
    lengths: Span,
    reads: Reads,
    /// Its geometry, a span of segments and its bounds, none if it has
    /// none; with the viewport it was read for and the axes of it read.
    geometry: Option<(u8, (f32, f32), Geometry)>,
}

/// A paint server, read for one viewport.
#[derive(Clone, Copy, PartialEq)]
enum Server {
    /// A paint, and whether it is of the shape's bounding box.
    Paint(Paint, bool),
    /// A gradient with no stops: none.
    Nothing,
    /// No paint server: the fallback, else none.
    Invalid,
}

/// A group whose object-bounding-box clip waits for its bounding box.
#[derive(Clone, Copy)]
struct Waiting {
    token: u32,
    /// How many clip uses were pending when the group opened: its own
    /// are all after them.
    pending: usize,
    /// From the root's user space to the group's.
    inverse: Transform,
    bounds: Option<Edges>,
}

/// What a shape's geometry is, read before its segments are made.
enum Outline<'e> {
    Data(&'e str),
    Points(&'e str, bool),
    Rect((f64, f64, f64, f64), (f64, f64)),
    Ellipse((f64, f64), (f64, f64)),
    Line((f32, f32), (f32, f32)),
    None,
}

// MAX_NODES leaves room for both numbers in the old node index's word.
#[derive(Clone, Copy)]
struct Slot {
    node: u16,
    target: Option<core::num::NonZeroU16>,
}

impl Slot {
    const EMPTY: Self = Self {
        node: u16::MAX,
        target: None,
    };
}

pub(crate) struct Builder<'d, 's> {
    document: &'d Document,
    memory: &'d Budget,
    work: &'d Work,
    ids: BudgetVec<(&'d str, NodeId)>,
    sheets: &'s Sheets<'s>,
    properties: Option<&'d crate::CustomProperties>,
    page_properties: Option<&'d crate::CustomProperties>,
    pool: BudgetVec<(Property, Value)>,
    dash_pool: BudgetVec<(f32, bool)>,
    initial: Style,
    matching: Matching,
    slots: BudgetVec<Slot>,
    nodes: BudgetVec<Node>,
    lengths: BudgetVec<Given>,
    /// The viewport's axes what is being read took a percentage of.
    relative: u8,
    gradient_of: Index<Server>,
    clip_of: Index<Option<u32>>,
    /// Each clip's segments, what clipping by it once costs.
    clip_segments: BudgetVec<usize>,
    unit_clip: Option<u32>,
    elements: usize,
    drawn_segments: usize,
    clip_work: usize,
    /// Each open layer's `Push` and what it holds so far.
    layers: BudgetVec<(usize, Option<Edges>)>,
    waiting: BudgetVec<Waiting>,
    /// Clip uses written before their group's bounding box was known.
    pending: BudgetVec<(usize, u32)>,
    tokens: u32,
    last_chain: Option<(Chain, Option<ClipUse>, Span)>,
    last_dashes: Option<Span>,
    /// The root of an inline drawing, whose `color`, `display` and
    /// `visibility` are the page's, never its own declarations'
    /// (DESIGN.md §2).
    inline_root: Option<NodeId>,
    /// Not an image's: inline.
    inline: bool,
    labels: Option<&'static crate::LabelFace>,
    out: Drawing,
}

fn svg_element(document: &Document, id: NodeId) -> Option<&Element> {
    document
        .node(id)?
        .element()
        .filter(|element| element.namespace == Namespace::Svg)
}

/// A `width` or `height` of a viewport (SVG 2 §8.2).
#[derive(Clone, Copy, PartialEq)]
enum Size {
    /// Absent or in error, a negative value among them.
    Auto,
    /// Zero: not rendered.
    Zero,
    Value(f64),
}

/// `outer` then `inner`, if a drawing may hold it; a subtree under one it
/// may not is degenerate or out of range and draws nothing.
fn compose(outer: Transform, inner: Transform) -> Option<Transform> {
    let composed = outer.then_inner(inner);
    composed.usable().then_some(composed)
}

pub(crate) struct Sources<'d> {
    pub(crate) ids: BudgetVec<(&'d str, NodeId)>,
    slots: BudgetVec<Slot>,
    target_count: u16,
}

pub(crate) fn sources<'d>(
    document: &'d Document,
    memory: &Budget,
    work: &Work,
    inline: bool,
) -> Result<Sources<'d>, Error> {
    let mut ids = room(BudgetVec::new(memory))?;
    let mut slots = room(BudgetVec::filled(memory, document.len(), Slot::EMPTY))?;
    let mut target_count = 0u16;
    for (id, node) in document.nodes() {
        let Some(element) = node.element() else {
            continue;
        };
        if inline && element.namespace == Namespace::Svg {
            target_count = target_count
                .checked_add(1)
                .ok_or(Error::Limit(Limit::Nodes))?;
            slots
                .get_mut(id.index())
                .ok_or(Error::Limit(Limit::Nodes))?
                .target = core::num::NonZeroU16::new(target_count);
        }
        if let Some(name) = attribute::get(element, "id", work)? {
            room(ids.try_push((name, id)))?;
        }
    }
    work.charge(style::sorting(ids.len()))?;
    ids.sort_unstable();
    Ok(Sources {
        ids,
        slots,
        target_count,
    })
}

/// The size a root `svg` is drawn at when nothing says: its width and
/// height, else its viewBox's, else 300 by 150.
pub(crate) fn root_size(element: &Element, work: &Work) -> Result<(f32, f32), Error> {
    let view_box = transform::view_box(attribute::get(element, "viewBox", work)?);
    let given = |name: &str| -> Result<Option<f64>, Error> {
        Ok(attribute::get(element, name, work)?
            .and_then(number::absolute)
            .filter(|v| *v > 0.0))
    };
    Ok(match (given("width")?, given("height")?, view_box) {
        (Some(w), Some(h), _) => (w as f32, h as f32),
        (_, _, ViewBox::Rect(v)) => (v.width, v.height),
        (w, h, _) => (
            w.map_or(DEFAULT_OBJECT_SIZE.0, |w| w as f32),
            h.map_or(DEFAULT_OBJECT_SIZE.1, |h| h as f32),
        ),
    })
}

impl<'d, 's> Builder<'d, 's> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        document: &'d Document,
        memory: &'d Budget,
        options: Options,
        work: &'d Work,
        sources: Sources<'d>,
        sheets: &'s Sheets<'s>,
        pool: BudgetVec<(Property, Value)>,
        dash_pool: BudgetVec<(f32, bool)>,
        properties: Option<&'d crate::CustomProperties>,
        page_properties: Option<&'d crate::CustomProperties>,
    ) -> Result<Self, Error> {
        Ok(Self {
            document,
            memory,
            work,
            ids: sources.ids,
            sheets,
            properties,
            page_properties,
            pool,
            dash_pool,
            initial: Style::initial(options.color),
            matching: Matching::new(memory, sheets.len())?,
            slots: sources.slots,
            nodes: room(BudgetVec::new(memory))?,
            lengths: room(BudgetVec::new(memory))?,
            relative: 0,
            gradient_of: Index::new(memory)?,
            clip_of: Index::new(memory)?,
            clip_segments: room(BudgetVec::new(memory))?,
            unit_clip: None,
            elements: 0,
            drawn_segments: 0,
            clip_work: 0,
            layers: room(BudgetVec::new(memory))?,
            waiting: room(BudgetVec::new(memory))?,
            pending: room(BudgetVec::new(memory))?,
            tokens: 0,
            last_chain: None,
            last_dashes: None,
            inline_root: None,
            inline: !options.image,
            labels: options.labels,
            out: Drawing {
                viewport: Viewport {
                    width: None,
                    height: None,
                    view_box: None,
                    aspect: AspectRatio::DEFAULT,
                },
                ops: room(BudgetVec::new(memory))?,
                segments: room(BudgetVec::new(memory))?,
                dashes: room(BudgetVec::new(memory))?,
                gradients: room(BudgetVec::new(memory))?,
                stops: room(BudgetVec::new(memory))?,
                clips: room(BudgetVec::new(memory))?,
                clip_shapes: room(BudgetVec::new(memory))?,
                clip_uses: room(BudgetVec::new(memory))?,
                work: 0,
                target_count: sources.target_count,
                image: false,
                own: options.object(),
                boxed: options.object.is_some(),
                of_box: false,
            },
        })
    }

    /// An `href`'s element: `#id` within the document, nothing else.
    fn target(&self, element: &Element) -> Result<Option<NodeId>, Error> {
        let Some(href) = attribute::href(element, self.work)? else {
            return Ok(None);
        };
        match style::url_text(href).strip_prefix('#') {
            Some(id) => style::find(&self.ids, id, self.work),
            None => Ok(None),
        }
    }

    fn slot(&self, id: NodeId) -> Result<Slot, Error> {
        self.slots
            .get(id.index())
            .copied()
            .ok_or(Error::Limit(Limit::Nodes))
    }

    /// The node's own markup, read on its first visit.
    fn node(&mut self, id: NodeId, element: &Element) -> Result<Node, Error> {
        let slot = self.slot(id)?.node;
        if let Some(node) = self.nodes.get(slot as usize) {
            return Ok(*node);
        }
        let work = self.work;
        let declared = {
            let mut reader = Reader {
                properties: self.properties,
                memory: self.memory,
                ids: &self.ids,
                work,
                dashes: &mut self.dash_pool,
            };
            let mut presentation = Dense::EMPTY;
            attribute::each(
                element,
                work,
                style::attribute_property,
                |property, value| {
                    style::presentation(&mut presentation, &mut reader, property, value)
                },
            )?;
            let names = Names::of(element, work)?;
            style::match_rules(element, names, self.sheets, &mut self.matching, work)?;
            let own = Own {
                presentation,
                inline: attribute::get(element, "style", work)?,
            };
            style::winners(
                own,
                self.sheets,
                &self.matching,
                &mut reader,
                &mut self.pool,
            )?
        };
        let transform = match attribute::get(element, "transform", work)? {
            Some(text) => transform::list(text).unwrap_or(Transform::IDENTITY),
            None => Transform::IDENTITY,
        };
        let start = self.lengths.len();
        for name in length_names(element.name.as_str()) {
            let given = Given::read(attribute::get(element, name, work)?);
            room(self.lengths.try_push(given))?;
        }
        let lengths = Span::of(&self.lengths, start);
        let reads = self.reads(id, element)?;
        let node = Node {
            declared,
            transform,
            lengths,
            reads,
            geometry: None,
        };
        let index = u16::try_from(self.nodes.len()).map_err(|_| Error::Limit(Limit::Nodes))?;
        room(self.nodes.try_push(node))?;
        self.slots
            .get_mut(id.index())
            .ok_or(Error::Limit(Limit::Nodes))?
            .node = index;
        Ok(node)
    }

    fn reads(&self, id: NodeId, element: &Element) -> Result<Reads, Error> {
        let work = self.work;
        let get = |name: &str| attribute::get(element, name, work);
        let name = element.name.as_str();
        Ok(match name {
            "svg" | "symbol" => Reads::Viewport {
                symbol: name == "symbol",
                view_box: transform::view_box(get("viewBox")?),
                aspect: get("preserveAspectRatio")?
                    .and_then(transform::aspect)
                    .unwrap_or(AspectRatio::DEFAULT),
            },
            "use" => Reads::Use(self.target(element)?),
            "switch" => {
                let mut first = None;
                for (child, _) in self.document.children(id) {
                    work.charge(1)?;
                    if let Some(element) = svg_element(self.document, child) {
                        if switchable(element, self.labels.is_some(), work)? {
                            first = Some(child);
                            break;
                        }
                    }
                }
                Reads::Switch(first)
            }
            "linearGradient" | "radialGradient" => {
                let mut stops = false;
                for (child, _) in self.document.children(id) {
                    work.charge(1)?;
                    if svg_element(self.document, child).is_some_and(|e| e.name.as_str() == "stop")
                    {
                        stops = true;
                        break;
                    }
                }
                Reads::Gradient(Gradients {
                    linear: name == "linearGradient",
                    next: self.target(element)?,
                    units: get("gradientUnits")?.map(|units| match units {
                        "userSpaceOnUse" => Units::UserSpaceOnUse,
                        _ => Units::ObjectBoundingBox,
                    }),
                    spread: get("spreadMethod")?.map(|spread| match spread {
                        "reflect" => Spread::Reflect,
                        "repeat" => Spread::Repeat,
                        _ => Spread::Pad,
                    }),
                    transform: get("gradientTransform")?
                        .map(|text| transform::list(text).unwrap_or(Transform::IDENTITY)),
                    stops,
                })
            }
            "clipPath" => Reads::Clip(match get("clipPathUnits")? {
                Some("objectBoundingBox") => Units::ObjectBoundingBox,
                _ => Units::UserSpaceOnUse,
            }),
            "stop" => Reads::Stop(
                get("offset")?
                    .and_then(number::fraction)
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0) as f32,
            ),
            _ => Reads::None,
        })
    }

    fn given(&self, node: &Node, at: usize) -> Given {
        node.lengths
            .slice(&self.lengths)
            .get(at)
            .copied()
            .unwrap_or(Given::Absent)
    }

    /// A length of `node`'s against `reference`, none if absent or in
    /// error; a percentage marks what is being read as of its axes.
    fn resolve(&mut self, node: &Node, at: usize, Of(reference, axes): Of) -> Option<f64> {
        match self.given(node, at) {
            Given::Is(length) => {
                if matches!(length, Length::Percent(_)) {
                    self.relative |= axes;
                }
                Some(length.of(reference))
            }
            Given::Absent | Given::Invalid => None,
        }
    }

    fn length(&mut self, node: &Node, at: usize, of: Of, default: f64) -> f64 {
        self.resolve(node, at, of).unwrap_or(default)
    }

    fn size(&mut self, node: &Node, at: usize, of: Of) -> Size {
        match self.resolve(node, at, of) {
            Some(value) if value > 0.0 => Size::Value(value),
            Some(value) if value < 0.0 || value.is_nan() => Size::Auto,
            Some(_) => Size::Zero,
            None => Size::Auto,
        }
    }

    /// The node's style under `parent`.
    fn style(
        &mut self,
        id: NodeId,
        element: &Element,
        parent: &Style,
    ) -> Result<(Node, Style), Error> {
        let node = self.node(id, element)?;
        let entries = node.declared.slice(&self.pool);
        self.work.charge(entries.len().saturating_add(VISIT))?;
        let mut style = style::cascade(parent, &self.initial, entries);
        // Inline, the page's cascade decided the root's `color`, and its
        // `display` and `visibility` too: laid and painted, it is shown.
        if self.inline_root == Some(id) {
            style.color = self.initial.color;
            style.display = self.initial.display;
            style.visible = self.initial.visible;
        }
        Ok((node, style))
    }

    /// The style `id` has where it is defined, for a definition drawn by
    /// reference (a gradient's stops, a clip's shapes): its ancestors'
    /// cascade, then its own.
    fn tree_style(&mut self, id: NodeId) -> Result<Style, Error> {
        let mut chain = [None; MAX_DEPTH + 16];
        let mut count = 0;
        let mut next = Some(id);
        while let Some(node) = next {
            let Some(slot) = chain.get_mut(count) else {
                break;
            };
            *slot = Some(node);
            count += 1;
            self.work.charge(1)?;
            next = self.document.node(node).and_then(|n| n.parent());
        }
        let mut style = self.initial;
        for node in chain.iter().take(count).rev().flatten() {
            if let Some(element) = svg_element(self.document, *node) {
                style = self.style(*node, element, &style)?.1;
            }
        }
        Ok(style)
    }

    /// The drawing of the document whose root `svg` is `root`.
    pub(crate) fn build(mut self, root: NodeId) -> Result<Drawing, Error> {
        let element = svg_element(self.document, root).ok_or(Error::NotSvg)?;
        let initial = self.initial;
        if self.inline {
            self.inline_root = Some(root);
        }
        self.enter(0)?;
        let (node, style) = self.style(root, element, &initial)?;
        let dimension = |given: Given| match given {
            Given::Is(Length::User(v)) if v >= 0.0 => Some(v as f32),
            _ => None,
        };
        let (view_box, aspect) = match node.reads {
            Reads::Viewport {
                view_box, aspect, ..
            } => (view_box, aspect),
            _ => (ViewBox::Absent, AspectRatio::DEFAULT),
        };
        self.out.viewport = Viewport {
            width: dimension(self.given(&node, WIDTH)),
            height: dimension(self.given(&node, HEIGHT)),
            view_box: match view_box {
                ViewBox::Rect(v) => Some(v),
                _ => None,
            },
            aspect,
        };
        // The viewBox `Drawing::fit` synthesizes for an image with none,
        // which its percentages are of: each side its absolute size; into
        // a box, else that share of the box's; else the box's, which is
        // the default object size's when it has none (DESIGN.md §3).
        let (object, boxed) = (self.out.own, self.out.boxed);
        let side = |given: Given, object: f32| match given {
            Given::Is(Length::User(v)) if v >= 0.0 => v as f32,
            Given::Is(Length::Percent(p)) if boxed && p >= 0.0 => {
                Length::Percent(p).of(object) as f32
            }
            _ => object,
        };
        // Inline, the box the root is laid in is its viewport, as a
        // browser's; its `width` and `height` were only layout's hints.
        self.out.own = match self.inline && boxed {
            true => object,
            false => (
                side(self.given(&node, WIDTH), object.0),
                side(self.given(&node, HEIGHT), object.1),
            ),
        };
        // With no viewBox, the box is the viewport of an inline root, and
        // of an image's whose width or height is not absolute, the size
        // it is fitted as if it had (`Drawing::fit`).
        let absolute = |given: Given| matches!(given, Given::Is(Length::User(v)) if v >= 0.0);
        let sized = absolute(self.given(&node, WIDTH)) && absolute(self.given(&node, HEIGHT));
        self.out.of_box |=
            boxed && !matches!(view_box, ViewBox::Rect(_)) && (self.inline || !sized);
        let viewport = match view_box {
            ViewBox::Rect(v) => (v.width, v.height),
            _ => self.out.own,
        };
        if view_box != ViewBox::Disabled && style.display {
            if let Some(transform) = compose(Transform::IDENTITY, node.transform) {
                let inner = At {
                    transform,
                    style,
                    depth: 1,
                    uses: 0,
                    hosts: [None; MAX_USE_DEPTH],
                    layers: 0,
                    fold: 1.0,
                    clips: Chain::EMPTY,
                    viewport,
                };
                self.layered(&style, inner, |this, inner| this.children(root, &inner))?;
            }
        }
        self.out.work = self.work.used();
        Ok(self.out)
    }

    fn enter(&mut self, depth: usize) -> Result<(), Error> {
        if depth >= MAX_DEPTH {
            return Err(Error::Limit(Limit::Depth));
        }
        self.elements += 1;
        if self.elements > MAX_ELEMENTS {
            return Err(Error::Limit(Limit::Elements));
        }
        Ok(())
    }

    /// Each child, a unit for each stepped over.
    fn children(&mut self, id: NodeId, at: &At) -> Result<(), Error> {
        for (child, _) in self.document.children(id) {
            self.work.charge(1)?;
            self.element(child, at)?;
        }
        Ok(())
    }

    /// One node, under `at` (its parent's).
    fn element(&mut self, id: NodeId, at: &At) -> Result<(), Error> {
        let Some(element) = svg_element(self.document, id) else {
            return Ok(());
        };
        self.enter(at.depth)?;
        let name = element.name.as_str();
        if !drawn(name, self.labels.is_some()) {
            return Ok(());
        }
        let (node, style) = self.style(id, element, &at.style)?;
        if !style.display {
            return Ok(());
        }
        let Some(transform) = compose(at.transform, node.transform) else {
            return Ok(());
        };
        let inner = At {
            transform,
            style,
            depth: at.depth + 1,
            ..*at
        };
        match name {
            "g" | "a" => self.layered(&style, inner, |this, inner| this.children(id, &inner)),
            "switch" => {
                let first = match node.reads {
                    Reads::Switch(first) => first,
                    _ => None,
                };
                self.layered(&style, inner, |this, inner| match first {
                    Some(child) => this.element(child, &inner),
                    None => Ok(()),
                })
            }
            "svg" => self.viewport_element(id, &node, &style, inner, (Size::Auto, Size::Auto), at),
            "use" => self.use_element(id, &node, &style, inner, at),
            _ => self.shape(id, element, &node, &style, &inner),
        }
    }

    /// A nested `svg`, or a `symbol` or `svg` a `use` draws (sized by
    /// `size`, the `use`'s): its viewBox mapped to its viewport, which
    /// clips its content unless its `overflow` is visible.
    fn viewport_element(
        &mut self,
        id: NodeId,
        node: &Node,
        style: &Style,
        at: At,
        (use_width, use_height): (Size, Size),
        parent: &At,
    ) -> Result<(), Error> {
        let Reads::Viewport {
            symbol,
            view_box,
            aspect,
        } = node.reads
        else {
            return Ok(());
        };
        let (vw, vh) = parent.viewport;
        let (x, y) = if symbol {
            (0.0, 0.0)
        } else {
            (
                self.length(node, X, Of(vw, ACROSS), 0.0),
                self.length(node, Y, Of(vh, DOWN), 0.0),
            )
        };
        let pick = |given: Size, own: Size, reference: f32| match (given, own) {
            (Size::Zero, _) | (Size::Auto, Size::Zero) => None,
            (Size::Value(v), _) | (Size::Auto, Size::Value(v)) => Some(v),
            (Size::Auto, Size::Auto) => Some(f64::from(reference)),
        };
        let own_width = self.size(node, WIDTH, Of(vw, ACROSS));
        let own_height = self.size(node, HEIGHT, Of(vh, DOWN));
        let width = pick(use_width, own_width, vw);
        let height = pick(use_height, own_height, vh);
        let (Some(width), Some(height)) = (width, height) else {
            return Ok(());
        };
        let (width, height) = (width as f32, height as f32);
        let (map, viewport) = match view_box {
            ViewBox::Disabled => return Ok(()),
            ViewBox::Rect(view_box) => (
                transform::fit(view_box, aspect, width, height),
                (view_box.width, view_box.height),
            ),
            ViewBox::Absent => (Transform::IDENTITY, (width, height)),
        };
        let bounds = Rect {
            x: x as f32,
            y: y as f32,
            width,
            height,
        }
        .clamped();
        let clips = style.clips;
        self.layered(style, at, |this, mut inner| {
            if clips {
                let clip = this.unit_clip()?;
                inner.clips.viewport(
                    ClipUse {
                        clip,
                        transform: inner.transform,
                        bounds,
                    },
                    clip,
                );
            }
            let offset = Transform::translate(bounds.x, bounds.y).then_inner(map);
            let Some(transform) = compose(inner.transform, offset) else {
                return Ok(());
            };
            inner.transform = transform;
            inner.viewport = viewport;
            this.children(id, &inner)
        })
    }

    fn use_element(
        &mut self,
        id: NodeId,
        node: &Node,
        style: &Style,
        mut at: At,
        parent: &At,
    ) -> Result<(), Error> {
        let Reads::Use(Some(target)) = node.reads else {
            return Ok(());
        };
        // A `use` whose element holds it or a `use` it is drawn within
        // (a shadow-including ancestor) is in error, alone; past
        // `MAX_USE_DEPTH` its branch is not drawn.
        if self.contains(target, id)? || at.uses >= MAX_USE_DEPTH {
            return Ok(());
        }
        for host in at.hosts.iter().take(at.uses).flatten() {
            if self.contains(target, *host)? {
                return Ok(());
            }
        }
        if let Some(slot) = at.hosts.get_mut(at.uses) {
            *slot = Some(id);
        }
        at.uses += 1;
        let (vw, vh) = parent.viewport;
        // Its x and y are a translation after its transform (SVG 2
        // §5.6), which its clip is under too.
        let offset = Transform::translate(
            self.length(node, X, Of(vw, ACROSS), 0.0) as f32,
            self.length(node, Y, Of(vh, DOWN), 0.0) as f32,
        );
        let Some(transform) = compose(at.transform, offset) else {
            return Ok(());
        };
        at.transform = transform;
        let Some(used) = svg_element(self.document, target) else {
            return Ok(());
        };
        let sizes = (
            self.size(node, WIDTH, Of(vw, ACROSS)),
            self.size(node, HEIGHT, Of(vh, DOWN)),
        );
        self.layered(style, at, |this, at| match used.name.as_str() {
            "symbol" | "svg" => {
                this.enter(at.depth)?;
                let (node, style) = this.style(target, used, &at.style)?;
                if !style.display {
                    return Ok(());
                }
                let Some(transform) = compose(at.transform, node.transform) else {
                    return Ok(());
                };
                let inner = At {
                    transform,
                    style,
                    depth: at.depth + 1,
                    ..at
                };
                this.viewport_element(target, &node, &style, inner, sizes, &at)
            }
            _ => this.element(target, &at),
        })
    }

    /// Whether `ancestor` is `node` or holds it in the document.
    fn contains(&self, ancestor: NodeId, node: NodeId) -> Result<bool, Error> {
        let mut next = Some(node);
        while let Some(at) = next {
            if at == ancestor {
                return Ok(true);
            }
            self.work.charge(1)?;
            next = self.document.node(at).and_then(|n| n.parent());
        }
        Ok(false)
    }

    /// `draw` under `style`'s group clip and opacity: a layer of its own
    /// while `MAX_LAYERS` allow, else folded into the shapes.
    fn layered(
        &mut self,
        style: &Style,
        mut at: At,
        draw: impl FnOnce(&mut Self, At) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut token = 0;
        if let Some(node) = style.clip_path {
            if let Some(clip) = self.clip(node, &at)? {
                if at.clips.full() {
                    at.clips.lost = true;
                } else {
                    if self.units(clip) == Units::ObjectBoundingBox {
                        self.tokens = self.tokens.wrapping_add(1).max(1);
                        token = self.tokens;
                        let inverse = at.transform.invert().unwrap_or(Transform::IDENTITY);
                        room(self.waiting.try_push(Waiting {
                            token,
                            pending: self.pending.len(),
                            inverse,
                            bounds: None,
                        }))?;
                        // A chain written before cannot hold this group's use.
                        self.last_chain = None;
                    }
                    at.clips.add(
                        ClipUse {
                            clip,
                            transform: at.transform,
                            bounds: Rect::ZERO,
                        },
                        token,
                    );
                }
            }
        }
        // An opacity of zero draws nothing, but its geometry still counts
        // toward a group's bounding box.
        let layer = style.opacity > 0.0 && style.opacity < 1.0 && at.layers < MAX_LAYERS;
        if layer {
            self.push_layer(style.opacity)?;
            at.layers += 1;
        } else {
            at.fold *= style.opacity;
        }
        draw(self, at)?;
        if layer {
            self.pop_layer()?;
        }
        if token != 0 {
            let (bounds, from) = match self.waiting.pop() {
                Some(waiting) if waiting.token == token => (
                    waiting.bounds.map_or(Rect::ZERO, Edges::rect),
                    waiting.pending,
                ),
                _ => (Rect::ZERO, 0),
            };
            self.settle(token, bounds, from)?;
        }
        Ok(())
    }

    /// The group `token`'s bounding box into the clip uses waiting for it,
    /// all pending from `from` on: those written while it was open. A
    /// group closes before the groups it is in, so what is before `from`
    /// is untouched, and each pending use is passed by the groups open
    /// when it was written, at most `MAX_CLIP_NEST`.
    fn settle(&mut self, token: u32, bounds: Rect, from: usize) -> Result<(), Error> {
        self.work.charge(self.pending.len().saturating_sub(from))?;
        let mut kept = from;
        for index in from..self.pending.len() {
            let Some((at, waiting)) = self.pending.get(index).copied() else {
                continue;
            };
            if waiting == token {
                if let Some(clip_use) = self.out.clip_uses.get_mut(at) {
                    clip_use.bounds = bounds;
                }
            } else {
                if let Some(slot) = self.pending.get_mut(kept) {
                    *slot = (at, waiting);
                }
                kept += 1;
            }
        }
        self.pending.truncate(kept);
        Ok(())
    }

    fn units(&self, clip: u32) -> Units {
        self.out
            .clips
            .get(clip as usize)
            .map_or(Units::UserSpaceOnUse, |c| c.units)
    }

    /// Room for `count` more ops and the pops the open layers owe.
    fn room_for(&self, count: usize) -> Result<(), Error> {
        if self.out.ops.len() + self.layers.len() + count > MAX_OPS {
            return Err(Error::Limit(Limit::Ops));
        }
        self.work.charge(VISIT * count)
    }

    fn push_layer(&mut self, opacity: f32) -> Result<(), Error> {
        self.room_for(2)?;
        let index = self.out.ops.len();
        room(self.out.ops.try_push(Op::Push {
            opacity: opacity.clamp(0.0, 1.0),
            bounds: Rect::ZERO,
        }))?;
        room(self.layers.try_push((index, None)))
    }

    /// Ends the open layer: none if nothing was drawn in it.
    fn pop_layer(&mut self) -> Result<(), Error> {
        let Some((index, bounds)) = self.layers.pop() else {
            return Ok(());
        };
        if self.out.ops.len() == index + 1 {
            self.out.ops.truncate(index);
            return Ok(());
        }
        if let Some(Op::Push { bounds: slot, .. }) = self.out.ops.get_mut(index) {
            *slot = bounds.map_or(Rect::ZERO, Edges::rect);
        }
        room(self.out.ops.try_push(Op::Pop))
    }

    /// The clip uses `chain` and `own` make, written once for a run of
    /// shapes drawn through the same ones. Equal spans are equal masks,
    /// so the clip work is charged per span written (DESIGN.md §3).
    fn write_chain(&mut self, chain: &Chain, own: Option<ClipUse>) -> Result<Span, Error> {
        if chain.len == 0 && own.is_none() {
            return Ok(Span::default());
        }
        if let Some((last, last_own, span)) = self.last_chain {
            if last == *chain && last_own == own {
                return Ok(span);
            }
        }
        let mut work = 0;
        for (clip_use, _) in chain.uses.iter().flatten() {
            work += self
                .clip_segments
                .get(clip_use.clip as usize)
                .copied()
                .unwrap_or(0);
        }
        if let Some(clip_use) = own {
            work += self
                .clip_segments
                .get(clip_use.clip as usize)
                .copied()
                .unwrap_or(0);
        }
        self.clip_work += work;
        if self.clip_work > MAX_CLIP_WORK {
            return Err(Error::Limit(Limit::ClipWork));
        }
        let start = self.out.clip_uses.len();
        for (clip_use, waiting) in chain.uses.iter().flatten() {
            if *waiting != 0 {
                room(self.pending.try_push((self.out.clip_uses.len(), *waiting)))?;
            }
            room(self.out.clip_uses.try_push(*clip_use))?;
        }
        if let Some(clip_use) = own {
            room(self.out.clip_uses.try_push(clip_use))?;
        }
        let span = Span::of(&self.out.clip_uses, start);
        self.last_chain = Some((*chain, own, span));
        Ok(span)
    }

    /// A shape's geometry where `at` draws it: read once, or once per
    /// viewport if it read a percentage.
    fn geometry(
        &mut self,
        id: NodeId,
        element: &Element,
        node: &Node,
        at: &At,
    ) -> Result<Geometry, Error> {
        let slot = usize::from(self.slot(id)?.node);
        if let Some(Node {
            geometry: Some((axes, viewport, geometry)),
            ..
        }) = self.nodes.get(slot).copied()
        {
            if agree(axes, viewport, at.viewport) {
                self.relative |= axes;
                return Ok(geometry);
            }
        }
        let outer = core::mem::replace(&mut self.relative, 0);
        let geometry = self.read_geometry(id, element, node, at)?;
        let axes = self.relative;
        self.relative = outer | axes;
        if let Some(node) = self.nodes.get_mut(slot) {
            node.geometry = Some((axes, at.viewport, geometry));
        }
        Ok(geometry)
    }

    fn outline<'e>(
        &mut self,
        element: &'e Element,
        node: &Node,
        at: &At,
    ) -> Result<Outline<'e>, Error> {
        let (vw, vh) = at.viewport;
        let work = self.work;
        Ok(match element.name.as_str() {
            "path" => Outline::Data(attribute::get(element, "d", work)?.unwrap_or("")),
            "polyline" | "polygon" => Outline::Points(
                attribute::get(element, "points", work)?.unwrap_or(""),
                element.name.as_str() == "polygon",
            ),
            "rect" => {
                let (x, y) = (
                    self.length(node, X, Of(vw, ACROSS), 0.0),
                    self.length(node, Y, Of(vh, DOWN), 0.0),
                );
                let w = self.length(node, WIDTH, Of(vw, ACROSS), 0.0);
                let h = self.length(node, HEIGHT, Of(vh, DOWN), 0.0);
                if w <= 0.0 || h <= 0.0 {
                    return Ok(Outline::None);
                }
                let rx = self.resolve(node, RX, Of(vw, ACROSS)).filter(|v| *v >= 0.0);
                let ry = self.resolve(node, RY, Of(vh, DOWN)).filter(|v| *v >= 0.0);
                let (rx, ry) = match (rx, ry) {
                    (Some(rx), Some(ry)) => (rx, ry),
                    (Some(r), None) | (None, Some(r)) => (r, r),
                    (None, None) => (0.0, 0.0),
                };
                Outline::Rect((x, y, w, h), (rx.min(w / 2.0), ry.min(h / 2.0)))
            }
            "circle" => {
                let r = self.length(node, R, Of(at.diagonal(), BOTH), 0.0);
                let center = (
                    self.length(node, CX, Of(vw, ACROSS), 0.0),
                    self.length(node, CY, Of(vh, DOWN), 0.0),
                );
                if r > 0.0 {
                    Outline::Ellipse(center, (r, r))
                } else {
                    Outline::None
                }
            }
            "ellipse" => {
                let rx = self.resolve(node, ELLIPSE_RX, Of(vw, ACROSS));
                let ry = self.resolve(node, ELLIPSE_RY, Of(vh, DOWN));
                let (rx, ry) = match (rx, ry) {
                    (Some(rx), Some(ry)) => (rx, ry),
                    (Some(r), None) | (None, Some(r)) => (r, r),
                    (None, None) => (0.0, 0.0),
                };
                let center = (
                    self.length(node, CX, Of(vw, ACROSS), 0.0),
                    self.length(node, CY, Of(vh, DOWN), 0.0),
                );
                if rx > 0.0 && ry > 0.0 {
                    Outline::Ellipse(center, (rx, ry))
                } else {
                    Outline::None
                }
            }
            "line" => Outline::Line(
                (
                    self.length(node, X1, Of(vw, ACROSS), 0.0) as f32,
                    self.length(node, Y1, Of(vh, DOWN), 0.0) as f32,
                ),
                (
                    self.length(node, X2, Of(vw, ACROSS), 0.0) as f32,
                    self.length(node, Y2, Of(vh, DOWN), 0.0) as f32,
                ),
            ),
            _ => Outline::None,
        })
    }

    fn read_geometry(
        &mut self,
        id: NodeId,
        element: &Element,
        node: &Node,
        at: &At,
    ) -> Result<Geometry, Error> {
        let start = self.out.segments.len();
        if let Some(face) = self.labels.filter(|_| element.name.as_str() == "text") {
            let mut sink = Sink {
                segments: &mut self.out.segments,
                work: self.work,
            };
            crate::label::outline(
                self.document,
                id,
                element,
                self.memory,
                face,
                self.page_properties,
                &mut sink,
            )?;
        } else {
            let outline = self.outline(element, node, at)?;
            let mut sink = Sink {
                segments: &mut self.out.segments,
                work: self.work,
            };
            match outline {
                Outline::Data(d) => path::data(d, &mut sink)?,
                Outline::Points(points, close) => path::points(points, close, &mut sink)?,
                Outline::Rect(rect, radii) => path::rect(rect, radii, &mut sink)?,
                Outline::Ellipse(center, radii) => path::ellipse(center, radii, &mut sink)?,
                Outline::Line(from, to) => {
                    sink.add(Segment::Move(from))?;
                    sink.add(Segment::Line(to))?;
                }
                Outline::None => {}
            }
        }
        let span = Span::of(&self.out.segments, start);
        match path::bounds(self.out.segments.get(start..).unwrap_or_default()) {
            Some(bounds) => Ok(Some((span, bounds.clamped()))),
            None => {
                self.out.segments.truncate(start);
                Ok(None)
            }
        }
    }

    /// `bounds`, in a shape's user space under `transform`, into every
    /// group bounding box waiting for it: at most `MAX_CLIP_NEST`, as
    /// each holds a place in the chain.
    fn contribute(&mut self, bounds: Rect, transform: Transform) {
        for waiting in self.waiting.iter_mut() {
            let mapped = bounds
                .mapped(waiting.inverse.then_inner(transform))
                .clamped();
            match &mut waiting.bounds {
                Some(edges) => edges.add(mapped),
                None => waiting.bounds = Some(Edges::of(mapped)),
            }
        }
    }

    fn shape(
        &mut self,
        id: NodeId,
        element: &Element,
        node: &Node,
        style: &Style,
        at: &At,
    ) -> Result<(), Error> {
        // Lengths resolve here, against this shape's viewport, however
        // far they were inherited.
        let diagonal = at.diagonal();
        let width = style.stroke_width.of(diagonal);
        // What it paints is known before its geometry is read; a shape that
        // paints nothing reads none unless a group's bounding box needs it.
        let fill_spec = style.fill;
        let stroke_spec = if width > 0.0 {
            style.stroke
        } else {
            PaintSpec::None
        };
        let paints =
            style.visible && (fill_spec != PaintSpec::None || stroke_spec != PaintSpec::None);
        if !paints && self.waiting.is_empty() {
            return Ok(());
        }
        let Some((path, bounds)) = self.geometry(id, element, node, at)? else {
            return Ok(());
        };
        self.contribute(bounds, at.transform);
        if !paints || at.clips.lost || at.fold * style.opacity <= 0.0 {
            return Ok(());
        }
        let fill = self.paint(fill_spec, style, at, bounds)?.map(|paint| Fill {
            paint,
            rule: style.fill_rule,
            opacity: style.fill_opacity,
        });
        let stroke = match self.paint(stroke_spec, style, at, bounds)? {
            Some(paint) => {
                let mut resolved = [0.0; 2 * MAX_DASHES];
                let dashes = style.dashes(&self.dash_pool, diagonal, &mut resolved);
                Some(Stroke {
                    paint,
                    width,
                    join: style.join,
                    cap: style.cap,
                    miter_limit: style.miter_limit,
                    dashes: self.dashes(dashes)?,
                    dash_offset: style.dash_offset.of(diagonal),
                    opacity: style.stroke_opacity,
                })
            }
            None => None,
        };
        if fill.is_none() && stroke.is_none() {
            return Ok(());
        }
        let mut own = None;
        if let Some(node) = style.clip_path {
            if let Some(clip) = self.clip(node, at)? {
                if at.clips.full() {
                    return Ok(());
                }
                own = Some(ClipUse {
                    clip,
                    transform: at.transform,
                    bounds,
                });
            }
        }
        self.drawn_segments += path.len as usize;
        if self.drawn_segments > MAX_SEGMENTS {
            return Err(Error::Limit(Limit::Segments));
        }
        // An opacity over a fill and a stroke needs its layer to be
        // exact; one over either alone is that paint's.
        let layer =
            style.opacity < 1.0 && fill.is_some() && stroke.is_some() && at.layers < MAX_LAYERS;
        let opacity = if layer {
            at.fold
        } else {
            at.fold * style.opacity
        };
        if layer {
            self.push_layer(style.opacity)?;
        }
        let clip = self.write_chain(&at.clips, own)?;
        self.room_for(1)?;
        let target = if self.inline && style.pointer {
            let owner = at.hosts.first().copied().flatten().unwrap_or(id);
            self.slot(owner)?.target
        } else {
            None
        };
        room(self.out.ops.try_push(Op::Shape(Shape {
            target,
            path,
            transform: at.transform,
            bounds,
            fill,
            stroke,
            opacity: opacity.clamp(0.0, 1.0),
            clip,
        })))?;
        // What it covers, its stroke's joins and caps included, for the
        // layers it is drawn in.
        let covered = cover(bounds, stroke.as_ref())
            .mapped(at.transform)
            .clamped();
        for (_, held) in self.layers.iter_mut() {
            match held {
                Some(edges) => edges.add(covered),
                None => *held = Some(Edges::of(covered)),
            }
        }
        if layer {
            self.pop_layer()?;
        }
        Ok(())
    }

    /// The dash array into the drawing, shared with the shape before if
    /// the same.
    fn dashes(&mut self, dashes: &[f32]) -> Result<Span, Error> {
        if dashes.is_empty() {
            return Ok(Span::default());
        }
        if let Some(span) = self.last_dashes {
            if span.slice(&self.out.dashes) == dashes {
                return Ok(span);
            }
        }
        let start = self.out.dashes.len();
        room(self.out.dashes.try_extend_from_slice(dashes))?;
        let span = Span::of(&self.out.dashes, start);
        self.last_dashes = Some(span);
        Ok(span)
    }

    /// A paint as drawn on a shape of `bounds`.
    fn paint(
        &mut self,
        spec: PaintSpec,
        style: &Style,
        at: &At,
        bounds: Rect,
    ) -> Result<Option<Paint>, Error> {
        Ok(match spec {
            PaintSpec::None => None,
            PaintSpec::Color(color) => Some(Paint::Color(style.resolve(color))),
            PaintSpec::Server(node, fallback) => {
                let fallback = fallback.map(|color| Paint::Color(style.resolve(color)));
                match self.gradient(node, at)? {
                    // Of a box with no width or height, a server is in
                    // error (SVG 2 §8.11): the fallback.
                    Server::Paint(_, true) if bounds.width <= 0.0 || bounds.height <= 0.0 => {
                        fallback
                    }
                    Server::Paint(paint, _) => Some(paint),
                    Server::Nothing => None,
                    Server::Invalid => fallback,
                }
            }
        })
    }

    /// The gradient at `node` for `at`'s viewport, read once, or once per
    /// size of each axis of the viewport it read a percentage of.
    fn gradient(&mut self, node: NodeId, at: &At) -> Result<Server, Error> {
        let work = self.work;
        for axes in [0, ACROSS, DOWN, BOTH] {
            if let Some(server) = self
                .gradient_of
                .get(Key::of(node, at.viewport, axes), work)?
            {
                return Ok(server);
            }
        }
        work.charge(VISIT)?;
        let outer = core::mem::replace(&mut self.relative, 0);
        let server = self.read_gradient(node, at)?;
        let axes = self.relative;
        self.relative = outer | axes;
        let key = Key::of(node, at.viewport, axes);
        self.gradient_of.put(self.memory, key, server, work)?;
        Ok(server)
    }

    fn read_gradient(&mut self, node: NodeId, at: &At) -> Result<Server, Error> {
        let gradient = |e: &Element| matches!(e.name.as_str(), "linearGradient" | "radialGradient");
        let Some(first) = svg_element(self.document, node).filter(|e| gradient(e)) else {
            return Ok(Server::Invalid);
        };
        // The href chain, first to last, to `MAX_GRADIENT_CHAIN` links, a
        // loop's among them; it paints with what it collected, as
        // browsers do.
        let mut links: [Option<(NodeId, Gradients, Node)>; MAX_GRADIENT_CHAIN] =
            [None; MAX_GRADIENT_CHAIN];
        let mut count = 0;
        let mut cut = false;
        let mut next = Some((node, first));
        while let Some((id, element)) = next {
            let Some(slot) = links.get_mut(count) else {
                cut = true;
                break;
            };
            self.work.charge(1)?;
            let own = self.node(id, element)?;
            let Reads::Gradient(reads) = own.reads else {
                break;
            };
            *slot = Some((id, reads, own));
            count += 1;
            next = reads.next.and_then(|target| {
                let used = svg_element(self.document, target)?;
                gradient(used).then_some((target, used))
            });
        }
        let Some((_, head, _)) = links.first().copied().flatten() else {
            return Ok(Server::Invalid);
        };
        let linear = head.linear;
        let chain = || links.iter().flatten();
        let units = chain()
            .find_map(|(_, reads, _)| reads.units)
            .unwrap_or(Units::ObjectBoundingBox);
        let spread = chain()
            .find_map(|(_, reads, _)| reads.spread)
            .unwrap_or(Spread::Pad);
        let transform = chain()
            .find_map(|(_, reads, _)| reads.transform)
            .unwrap_or(Transform::IDENTITY);
        if !transform.usable() {
            return Ok(Server::Invalid);
        }
        // A geometry attribute is the first in the chain of the same kind
        // that gives it.
        let given = |this: &Self, at: usize| {
            chain()
                .filter(|(_, reads, _)| reads.linear == linear)
                .map(|(_, _, node)| this.given(node, at))
                .find(|given| *given != Given::Absent)
                .unwrap_or(Given::Absent)
        };
        let (vw, vh) = at.viewport;
        let diagonal = at.diagonal();
        let bounded = units == Units::ObjectBoundingBox;
        let mut relative = 0;
        // `default_of` is whether the default is a percentage too.
        let mut coordinate =
            |this: &Self, at: usize, Of(reference, axes): Of, default: f64, default_of| {
                let value = match given(this, at) {
                    Given::Is(Length::Percent(v)) if bounded => v / 100.0,
                    Given::Is(length) => {
                        if matches!(length, Length::Percent(_)) {
                            relative |= axes;
                        }
                        length.of(reference)
                    }
                    Given::Absent | Given::Invalid => {
                        if default_of && !bounded {
                            relative |= axes;
                        }
                        default
                    }
                };
                number::clamp(value) as f32
            };
        let full = |reference: f32| {
            if bounded {
                1.0
            } else {
                f64::from(reference)
            }
        };
        let (kind, degenerate) = if linear {
            let x1 = coordinate(self, X1, Of(vw, ACROSS), 0.0, false);
            let y1 = coordinate(self, Y1, Of(vh, DOWN), 0.0, false);
            let x2 = coordinate(self, X2, Of(vw, ACROSS), full(vw), true);
            let y2 = coordinate(self, Y2, Of(vh, DOWN), 0.0, false);
            (
                GradientKind::Linear { x1, y1, x2, y2 },
                x1 == x2 && y1 == y2,
            )
        } else {
            let cx = coordinate(self, CX, Of(vw, ACROSS), full(vw) / 2.0, true);
            let cy = coordinate(self, CY, Of(vh, DOWN), full(vh) / 2.0, true);
            let r = coordinate(self, R, Of(diagonal, BOTH), full(diagonal) / 2.0, true);
            // A focal point defaults to the center, whose axes are marked.
            let fx = coordinate(self, FX, Of(vw, ACROSS), f64::from(cx), false);
            let fy = coordinate(self, FY, Of(vh, DOWN), f64::from(cy), false);
            // A focal radius past the radius is the radius.
            let fr = coordinate(self, FR, Of(diagonal, BOTH), 0.0, false).clamp(0.0, r.max(0.0));
            (
                GradientKind::Radial {
                    cx,
                    cy,
                    r,
                    fx,
                    fy,
                    fr,
                },
                r <= 0.0,
            )
        };
        self.relative |= relative;
        // The stops of the first in the chain that has any, styled where
        // that gradient is.
        let holder = chain()
            .find(|(_, reads, _)| reads.stops)
            .map(|(id, _, _)| *id);
        let start = self.out.stops.len();
        if let Some(holder) = holder {
            let base = self.tree_style(holder)?;
            let mut last = 0.0f32;
            for (child, _) in self.document.children(holder) {
                self.work.charge(1)?;
                let Some(stop) = svg_element(self.document, child) else {
                    continue;
                };
                if stop.name.as_str() != "stop" {
                    continue;
                }
                if self.out.stops.len() - start >= MAX_STOPS {
                    return Err(Error::Limit(Limit::Stops));
                }
                let (node, style) = self.style(child, stop, &base)?;
                let offset = match node.reads {
                    Reads::Stop(offset) => offset,
                    _ => 0.0,
                };
                last = last.max(offset);
                let mut color = style.resolve(style.stop_color);
                let alpha = f32::from(color.alpha) * style.stop_opacity;
                color.alpha = td_math::f64::round(f64::from(alpha)) as u8;
                room(self.out.stops.try_push(Stop {
                    offset: last,
                    color,
                }))?;
            }
        }
        let stops = Span::of(&self.out.stops, start);
        let last = stops.slice(&self.out.stops).last().map(|s| s.color);
        // A chain cut before its stops is in error: the fallback, else
        // none. One that ends with none paints none.
        if holder.is_none() && cut {
            return Ok(Server::Invalid);
        }
        Ok(match (stops.len, last) {
            (0, _) | (_, None) => Server::Nothing,
            // One stop, or a gradient of no extent, is its last color.
            (1, Some(color)) => {
                self.out.stops.truncate(start);
                Server::Paint(Paint::Color(color), bounded)
            }
            (_, Some(color)) if degenerate => {
                self.out.stops.truncate(start);
                Server::Paint(Paint::Color(color), bounded)
            }
            _ => {
                if self.out.gradients.len() >= MAX_GRADIENTS {
                    return Err(Error::Limit(Limit::Gradients));
                }
                let index = u32::try_from(self.out.gradients.len()).unwrap_or(u32::MAX);
                room(self.out.gradients.try_push(Gradient {
                    kind,
                    units,
                    transform,
                    spread,
                    stops,
                }))?;
                Server::Paint(Paint::Gradient(index), bounded)
            }
        })
    }

    /// The clip every viewport is clipped by: the unit square, of the
    /// viewport's bounds.
    fn unit_clip(&mut self) -> Result<u32, Error> {
        if let Some(clip) = self.unit_clip {
            return Ok(clip);
        }
        if self.out.clips.len() >= MAX_CLIPS {
            return Err(Error::Limit(Limit::Clips));
        }
        let start = self.out.segments.len();
        let mut sink = Sink {
            segments: &mut self.out.segments,
            work: self.work,
        };
        path::rect((0.0, 0.0, 1.0, 1.0), (0.0, 0.0), &mut sink)?;
        let path = Span::of(&self.out.segments, start);
        let first = self.out.clip_shapes.len();
        room(self.out.clip_shapes.try_push(ClipShape {
            path,
            transform: Transform::IDENTITY,
            rule: crate::FillRule::NonZero,
        }))?;
        let index = u32::try_from(self.out.clips.len()).unwrap_or(u32::MAX);
        room(self.out.clips.try_push(Clip {
            units: Units::ObjectBoundingBox,
            transform: Transform::IDENTITY,
            shapes: Span::of(&self.out.clip_shapes, first),
        }))?;
        room(self.clip_segments.try_push(path.len as usize))?;
        self.unit_clip = Some(index);
        Ok(index)
    }

    /// The `clipPath` at `node` for `at`'s viewport, read once, or once
    /// per size of each axis of the viewport it read a percentage of:
    /// none if it is no `clipPath`.
    fn clip(&mut self, node: NodeId, at: &At) -> Result<Option<u32>, Error> {
        let work = self.work;
        for axes in [0, ACROSS, DOWN, BOTH] {
            if let Some(index) = self.clip_of.get(Key::of(node, at.viewport, axes), work)? {
                return Ok(index);
            }
        }
        work.charge(VISIT)?;
        let outer = core::mem::replace(&mut self.relative, 0);
        let index = self.read_clip(node, at)?;
        let axes = self.relative;
        self.relative = outer | axes;
        let key = Key::of(node, at.viewport, axes);
        self.clip_of.put(self.memory, key, index, work)?;
        Ok(index)
    }

    fn read_clip(&mut self, id: NodeId, at: &At) -> Result<Option<u32>, Error> {
        let Some(element) = svg_element(self.document, id) else {
            return Ok(None);
        };
        if element.name.as_str() != "clipPath" {
            return Ok(None);
        }
        if self.out.clips.len() >= MAX_CLIPS {
            return Err(Error::Limit(Limit::Clips));
        }
        let node = self.node(id, element)?;
        let units = match node.reads {
            Reads::Clip(units) => units,
            _ => Units::UserSpaceOnUse,
        };
        let own = node.transform;
        // Its children are styled where it is defined; `display` on it or
        // its ancestors does not apply, and is not inherited.
        let clip_style = self.tree_style(id)?;
        let start = self.out.clip_shapes.len();
        let mut segments = 0;
        for (child, _) in self.document.children(id) {
            self.work.charge(1)?;
            let Some(shape) = svg_element(self.document, child) else {
                continue;
            };
            self.enter(at.depth)?;
            // A `use` in a clip names a shape directly.
            let (target, shape, parent, outer) = if shape.name.as_str() == "use" {
                let (node, use_style) = self.style(child, shape, &clip_style)?;
                let Reads::Use(Some(target)) = node.reads else {
                    continue;
                };
                let Some(used) = svg_element(self.document, target) else {
                    continue;
                };
                if !use_style.display {
                    continue;
                }
                let (vw, vh) = at.viewport;
                let offset = Transform::translate(
                    self.length(&node, X, Of(vw, ACROSS), 0.0) as f32,
                    self.length(&node, Y, Of(vh, DOWN), 0.0) as f32,
                );
                (target, used, use_style, node.transform.then_inner(offset))
            } else {
                (child, shape, clip_style, Transform::IDENTITY)
            };
            if !SHAPES.contains(&shape.name.as_str()) {
                continue;
            }
            let (node, style) = self.style(target, shape, &parent)?;
            if !style.display || !style.visible {
                continue;
            }
            let Some(transform) = compose(outer, node.transform) else {
                continue;
            };
            let Some((path, _)) = self.geometry(target, shape, &node, at)? else {
                continue;
            };
            segments += path.len as usize;
            room(self.out.clip_shapes.try_push(ClipShape {
                path,
                transform,
                rule: style.clip_rule,
            }))?;
        }
        let shapes = if own.usable() {
            Span::of(&self.out.clip_shapes, start)
        } else {
            // A clip under a transform no drawing holds clips everything.
            self.out.clip_shapes.truncate(start);
            Span::default()
        };
        let index = u32::try_from(self.out.clips.len()).unwrap_or(u32::MAX);
        room(self.out.clips.try_push(Clip {
            units,
            transform: if own.usable() {
                own
            } else {
                Transform::IDENTITY
            },
            shapes,
        }))?;
        // A clip of no shapes clips everything, which costs nothing.
        room(self.clip_segments.try_push(segments))?;
        Ok(Some(index))
    }
}

fn drawn(name: &str, labels: bool) -> bool {
    DRAWN.contains(&name) || (labels && name == "text")
}

/// A `switch` draws its first child that is drawn here and names no
/// condition, which it does not evaluate.
fn switchable(element: &Element, labels: bool, work: &Work) -> Result<bool, Error> {
    if !drawn(element.name.as_str(), labels) {
        return Ok(false);
    }
    for name in CONDITIONS {
        if attribute::get(element, name, work)?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What a shape of `bounds` covers once stroked: its stroke's half width,
/// times how far a miter or square cap reaches past it.
fn cover(bounds: Rect, stroke: Option<&Stroke>) -> Rect {
    let Some(stroke) = stroke else {
        return bounds;
    };
    let reach = match (stroke.join, stroke.cap) {
        (crate::Join::Miter, _) => stroke.miter_limit.max(core::f32::consts::SQRT_2),
        (_, crate::Cap::Square) => core::f32::consts::SQRT_2,
        _ => 1.0,
    };
    let half = stroke.width / 2.0 * reach;
    Rect {
        x: bounds.x - half,
        y: bounds.y - half,
        width: bounds.width + 2.0 * half,
        height: bounds.height + 2.0 * half,
    }
    .clamped()
}

/// The document's first `svg` element, in tree order.
pub(crate) fn root(document: &Document) -> Option<NodeId> {
    document.nodes().find_map(|(id, node)| {
        node.element()
            .filter(|e| e.namespace == Namespace::Svg && e.name.as_str() == "svg")
            .map(|_| id)
    })
}

/// Whether `element` is a `<style>` read, an SVG one whose `type` is CSS,
/// and if so its `media`, if any.
pub(crate) fn style_media<'e>(
    element: &'e Element,
    work: &Work,
) -> Result<Option<Option<&'e str>>, Error> {
    if element.namespace != Namespace::Svg || element.name.as_str() != "style" {
        return Ok(None);
    }
    let css = attribute::get(element, "type", work)?
        .is_none_or(|t| t.trim().eq_ignore_ascii_case("text/css"));
    if !css {
        return Ok(None);
    }
    Ok(Some(attribute::get(element, "media", work)?))
}

/// A `<style>`'s sheets: each child text node one (a comment splits one).
pub(crate) fn style_texts(document: &Document, id: NodeId) -> impl Iterator<Item = &str> {
    document.children(id).filter_map(|(_, child)| child.text())
}
