//! td-svg: an SVG subset read into a `Drawing` (DESIGN.md). It fetches
//! nothing and resolves no URL: a reference is `#id` within the document
//! or nothing.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod attribute;
mod build;
mod index;
mod label;
mod model;
mod number;
mod path;
mod style;
mod transform;

pub use label::{label_font_size, label_uses_variables, object_bounds, MAX_BOUNDS_WORK};
pub use model::{
    Align, AspectRatio, Cap, Clip, ClipShape, ClipUse, Drawing, Fill, FillRule, Gradient,
    GradientKind, Intrinsic, Join, Op, Paint, Point, Rect, Rgba, Segment, Shape, Span, Spread,
    Stop, Stroke, Transform, Units, Viewport, DEFAULT_OBJECT_SIZE,
};
pub use td_css::conditions::Environment;
pub use td_css::variables::CustomProperties;

use td_alloc::{Budget, BudgetVec};

/// A root `width` or `height` attribute as td-svg reads it for the
/// drawing's own size (`Drawing::intrinsic`): one length in CSS px, a
/// font-relative unit at the initial font size (`1em` is 16, `72pt` 96);
/// none for a percentage, a negative or anything else, as layout then
/// takes no size from it.
pub fn attribute_length(text: &str) -> Option<f64> {
    number::absolute(text).filter(|px| *px >= 0.0)
}

/// The largest magnitude of any f32 a drawing holds; every one is finite
/// (DESIGN.md §3).
pub const MAX_VALUE: f32 = 1.0e9;
/// The most bytes of markup read.
pub const MAX_INPUT: usize = 1 << 20;
/// The most nodes td-html builds of it: elements, text and comments.
pub const MAX_NODES: usize = 32_768;
/// The deepest an element is drawn at, the root `svg` 1, a `use`'s
/// target one below the `use`.
pub const MAX_DEPTH: usize = 64;
/// The most elements visited, each `use` visiting its target again.
pub const MAX_ELEMENTS: usize = 65_536;
/// The most ops in a drawing: shapes, pushes and pops.
pub const MAX_OPS: usize = 16_384;
/// The most path segments drawn: each shape's, a span drawn twice
/// counted twice, and every one a drawing holds.
pub const MAX_SEGMENTS: usize = 1 << 18;
/// The most `use` elements one inside another; a branch deeper is not
/// drawn.
pub const MAX_USE_DEPTH: usize = 8;
/// The most gradients a drawing paints with.
pub const MAX_GRADIENTS: usize = 256;
/// The longest gradient `href` chain, the gradient itself included; a
/// longer one, a loop among them, is followed no further.
pub const MAX_GRADIENT_CHAIN: usize = 4;
/// The most stops in one gradient.
pub const MAX_STOPS: usize = 32;
/// The most `clipPath`s a drawing clips by.
pub const MAX_CLIPS: usize = 256;
/// The most clips one shape is drawn through, nested viewports that are
/// axis-aligned to each other counting as one; a shape that needs more is
/// not drawn.
pub const MAX_CLIP_NEST: usize = 4;
/// The most clip segments rasterized: over every shape, the segments of
/// every clip it is drawn through.
pub const MAX_CLIP_WORK: usize = 1 << 18;
/// The most values one `stroke-dasharray` gives, before an odd count is
/// repeated; more is invalid, and the declaration is ignored.
pub const MAX_DASHES: usize = 16;
/// At most four ink runs per row, sixteen rows and four edges per run
/// must fit the painter's 65,536 edges for one fill.
pub const MAX_LABEL_CELLS: usize = 256;
/// The most selectors in every `<style>` together.
pub const MAX_SELECTORS: usize = 4096;
/// The deepest group opacity is drawn in a layer of its own; deeper it is
/// folded into its shapes'.
pub const MAX_LAYERS: usize = 2;
/// The default bound of `Options::max_work`: bytes read, attributes
/// passed, declarations applied, selectors tried, children stepped,
/// elements visited, entries probed and segments made.
pub const MAX_WORK: u64 = 1 << 24;

/// A bound a document passed (DESIGN.md §7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Input,
    Nodes,
    Depth,
    Elements,
    Ops,
    Segments,
    Gradients,
    Stops,
    Clips,
    ClipWork,
    Selectors,
    /// `Options::max_work`.
    Work,
    /// One of td-css's own bounds, reading a sheet or a `style`.
    Style,
}

/// td-html's refusal of the markup for one of its own bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Markup(td_html::html5::ParseError);

impl core::fmt::Display for Markup {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Limit(Limit),
    /// The budget had not the room.
    Memory,
    Markup(Markup),
    /// No `svg` element in it.
    NotSvg,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Limit(limit) => write!(f, "the SVG passes a bound: {limit:?}"),
            Self::Memory => f.write_str("there is not the memory to read this SVG"),
            Self::Markup(error) => write!(f, "{error}"),
            Self::NotSvg => f.write_str("no svg element"),
        }
    }
}

impl core::error::Error for Error {}

/// Printable ASCII cells (space through tilde), most significant bit left.
pub type LabelFace = [[u8; 16]; 95];

/// What the caller decides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Options {
    /// The `color` property's value at the root, which `currentColor`
    /// is: black for a picture, the box's color inline.
    pub color: Rgba,
    /// What a `<style media>` is evaluated against; none for a light
    /// screen the size of `object` when given, else the drawing's
    /// intrinsic size (DESIGN.md §5).
    pub environment: Option<Environment>,
    /// The work reading may take before `Limit::Work`.
    pub max_work: u64,
    /// Read as an image, an `<img>`'s or a CSS image's, not inline: a
    /// root with no viewBox is fitted as if it had one of its width and
    /// height (`Drawing::fit`, DESIGN.md §3).
    pub image: bool,
    /// The box the image is drawn into, in CSS px (CSS Images 3's
    /// concrete object size): its viewport. A root with no viewBox is
    /// fitted to it as if it had one of its absolute width and height,
    /// else that share of the box's, else the box's, stretched; its
    /// media queries are of it (DESIGN.md §3). None draws it at its
    /// natural size, a missing side `DEFAULT_OBJECT_SIZE`'s; a side not
    /// finite or negative is the default's.
    pub object: Option<(f32, f32)>,
    /// When present, draw short text runs with these 8 by 16 bitmaps.
    pub labels: Option<&'static LabelFace>,
}

impl Options {
    /// `object`, each side not finite or negative the default object
    /// size's, and clamped within the values' invariant (§3).
    pub(crate) fn object(&self) -> (f32, f32) {
        let (width, height) = self.object.unwrap_or(DEFAULT_OBJECT_SIZE);
        let side = |v: f32, default: f32| {
            if v.is_finite() && v >= 0.0 {
                v.min(MAX_VALUE / 2.0)
            } else {
                default
            }
        };
        (
            side(width, DEFAULT_OBJECT_SIZE.0),
            side(height, DEFAULT_OBJECT_SIZE.1),
        )
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            color: Rgba::BLACK,
            environment: None,
            max_work: MAX_WORK,
            image: false,
            object: None,
            labels: None,
        }
    }
}

/// The work counter: each charge is a unit meant to cost about a step of
/// td-html's tokenizer (DESIGN.md §7).
pub(crate) struct Work {
    used: core::cell::Cell<u64>,
    limit: u64,
}

impl Work {
    pub(crate) fn charge(&self, units: usize) -> Result<(), Error> {
        let used = self
            .used
            .get()
            .saturating_add(u64::try_from(units).unwrap_or(u64::MAX));
        self.used.set(used);
        if used > self.limit {
            return Err(Error::Limit(Limit::Work));
        }
        Ok(())
    }

    pub(crate) fn used(&self) -> u64 {
        self.used.get()
    }

    /// What is left, as td-html's step limit.
    fn left(&self) -> usize {
        let left = self.limit.saturating_sub(self.used.get());
        usize::try_from(left).unwrap_or(usize::MAX)
    }

    /// All of it spent: refused for the work.
    fn spent(&self) -> Error {
        self.used.set(self.limit.saturating_add(1));
        Error::Limit(Limit::Work)
    }
}

fn parse_limits() -> td_html::html5::ParseLimits {
    td_html::html5::ParseLimits {
        input: MAX_INPUT,
        nodes: MAX_NODES,
        // The root `svg` sits under `html` and `body`: room for them, and
        // the walk's own bound is the one met first.
        depth: MAX_DEPTH + 8,
        ..td_html::html5::ParseLimits::default()
    }
}

/// `markup`, an SVG document, read into a drawing charged to `memory`;
/// what reading it held besides is returned before this returns.
pub fn parse(markup: &str, memory: &Budget, options: Options) -> Result<Drawing, Error> {
    parse_spent(markup, memory, options).0
}

/// `parse`, and the work it spent, in `Options::max_work`'s units, read
/// or refused: a drawing's `Drawing::work`, all of `max_work` for
/// `Limit::Work`, and what was charged before any other refusal. Every
/// charge comes before the work it pays for (DESIGN.md §7).
pub fn parse_spent(
    markup: &str,
    memory: &Budget,
    options: Options,
) -> (Result<Drawing, Error>, u64) {
    parse_spent_with_properties(markup, memory, options, None)
}

/// Read an inline drawing with the custom properties of its containing
/// box. Standalone images never inherit the embedding page's properties.
pub fn parse_spent_with_properties(
    markup: &str,
    memory: &Budget,
    options: Options,
    properties: Option<&CustomProperties>,
) -> (Result<Drawing, Error>, u64) {
    let work = Work {
        used: core::cell::Cell::new(0),
        limit: options.max_work,
    };
    let read = read(
        markup,
        memory,
        options,
        &work,
        properties.filter(|_| !options.image),
    );
    (read, work.used().min(options.max_work))
}

fn read(
    markup: &str,
    memory: &Budget,
    options: Options,
    work: &Work,
    properties: Option<&CustomProperties>,
) -> Result<Drawing, Error> {
    if markup.len() > MAX_INPUT {
        return Err(Error::Limit(Limit::Input));
    }
    work.charge(markup.len())?;
    // td-html's steps, each a unit, within what is left: a document whose
    // tokens cost more than its bytes, such as many short attributes, is
    // bounded by its work too.
    let left = work.left();
    let lent = left.min(td_html::html5::MAX_WORK);
    let limits = td_html::html5::ParseLimits {
        work: lent,
        ..parse_limits()
    };
    let (parsed, steps) = td_html::document::parse_spent(markup, limits, memory);
    work.charge(steps)?;
    let document = parsed.map_err(|error| match error {
        td_html::html5::ParseError::Input => Error::Limit(Limit::Input),
        td_html::html5::ParseError::Nodes => Error::Limit(Limit::Nodes),
        td_html::html5::ParseError::Depth => Error::Limit(Limit::Depth),
        td_html::html5::ParseError::Allocation | td_html::html5::ParseError::Bytes => Error::Memory,
        // Past what td-svg lent, not td-html's own bound.
        td_html::html5::ParseError::Work if lent == left => work.spent(),
        other => Error::Markup(Markup(other)),
    })?;
    // Each of the few scans of the whole document below.
    work.charge(document.len())?;
    let root = build::root(&document).ok_or(Error::NotSvg)?;
    let root_element = document
        .node(root)
        .and_then(|node| node.element())
        .ok_or(Error::NotSvg)?;
    let environment = match options.environment {
        Some(environment) => environment,
        None => {
            // Within what td-css evaluates a media query against.
            // An image drawn into a box is evaluated against the box, as
            // engines size its document's view to it (DESIGN.md §3).
            let (width, height) = match options.object {
                Some(_) => options.object(),
                None => build::root_size(root_element, work)?,
            };
            let most = td_css::values::MAX_ABSOLUTE_VALUE;
            Environment {
                width: f64::from(width).min(most),
                height: f64::from(height).min(most),
                ..Environment::default()
            }
        }
    };
    // Its media evaluated against the box it is read into.
    let boxed = options.environment.is_none() && options.object.is_some();
    let mut media_of_box = false;
    let mut sheets = BudgetVec::new(memory).map_err(|_| Error::Memory)?;
    for (id, node) in document.nodes() {
        let Some(element) = node.element() else {
            continue;
        };
        let Some(media) = build::style_media(element, work)? else {
            continue;
        };
        if let Some(media) = media {
            media_of_box |= boxed;
            // A media list td-css refuses for its own bounds matches
            // nothing; one it had not the memory for is refused.
            match td_css::conditions::media_matches_with_budget(media, &environment, memory) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(td_css::Error::Memory(_)) => return Err(Error::Memory),
                Err(_) => continue,
            }
        }
        for text in build::style_texts(&document, id) {
            work.charge(text.len())?;
            let sheet =
                td_css::syntax::parse_stylesheet_with_budget(text, memory).map_err(style::css)?;
            sheets.try_push(sheet).map_err(|_| Error::Memory)?;
        }
    }
    let palette = style::palette(&sheets, properties, memory, work)?;
    let page_properties = properties;
    let properties = palette.as_ref().or(properties);
    let sources = build::sources(&document, memory, work, !options.image)?;
    let mut pool = BudgetVec::new(memory).map_err(|_| Error::Memory)?;
    let mut dashes = BudgetVec::new(memory).map_err(|_| Error::Memory)?;
    let mut reader = style::Reader {
        properties,
        memory,
        ids: &sources.ids,
        work,
        dashes: &mut dashes,
    };
    let read = style::read_sheets(&sheets, &mut reader, &mut pool)?;
    let drawing = build::Builder::new(
        &document,
        memory,
        options,
        work,
        sources,
        &read,
        pool,
        dashes,
        properties,
        page_properties,
    )?
    .build(root)?;
    Ok(Drawing {
        image: options.image,
        of_box: drawing.of_box || media_of_box,
        ..drawing
    })
}
