//! The drawing a document is read into (DESIGN.md, "The model"): what
//! the rasterizer and the renderer take, with nothing left to resolve.

use td_alloc::BudgetVec;

/// A point in user units.
pub type Point = (f32, f32);

/// One piece of a path, absolute, in its shape's user units. Arcs are
/// already cubics and smooth curves have their control points; a
/// subpath always begins with a `Move`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Segment {
    Move(Point),
    Line(Point),
    /// A control point, then the end.
    Quad(Point, Point),
    /// Two control points, then the end.
    Cubic(Point, Point, Point),
    /// Back to the subpath's `Move`.
    Close,
}

/// An affine map, `x' = a x + c y + e`, `y' = b x + d y + f`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub d: f32,
    pub e: f32,
    pub f: f32,
}

impl Transform {
    pub const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    pub fn translate(x: f32, y: f32) -> Self {
        Self {
            e: x,
            f: y,
            ..Self::IDENTITY
        }
    }

    pub fn scale(x: f32, y: f32) -> Self {
        Self {
            a: x,
            d: y,
            ..Self::IDENTITY
        }
    }

    /// By `degrees`, clockwise on screen (y down).
    pub fn rotate(degrees: f32) -> Self {
        let (sin, cos) = td_math::f32::sin_cos(degrees.to_radians());
        Self {
            a: cos,
            b: sin,
            c: -sin,
            d: cos,
            ..Self::IDENTITY
        }
    }

    pub fn skew_x(degrees: f32) -> Self {
        Self {
            c: td_math::f32::tan(degrees.to_radians()),
            ..Self::IDENTITY
        }
    }

    pub fn skew_y(degrees: f32) -> Self {
        Self {
            b: td_math::f32::tan(degrees.to_radians()),
            ..Self::IDENTITY
        }
    }

    /// `inner` applied first, then `self`.
    pub fn then_inner(self, inner: Self) -> Self {
        Self {
            a: self.a * inner.a + self.c * inner.b,
            b: self.b * inner.a + self.d * inner.b,
            c: self.a * inner.c + self.c * inner.d,
            d: self.b * inner.c + self.d * inner.d,
            e: self.a * inner.e + self.c * inner.f + self.e,
            f: self.b * inner.e + self.d * inner.f + self.f,
        }
    }

    pub fn apply(self, (x, y): Point) -> Point {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// The inverse map; none when it collapses the plane.
    pub fn invert(self) -> Option<Self> {
        let det = self.a * self.d - self.b * self.c;
        if det == 0.0 || !det.is_finite() {
            return None;
        }
        let inverse = Self {
            a: self.d / det,
            b: -self.b / det,
            c: -self.c / det,
            d: self.a / det,
            e: (self.c * self.f - self.d * self.e) / det,
            f: (self.b * self.e - self.a * self.f) / det,
        };
        inverse.finite().then_some(inverse)
    }

    pub fn finite(self) -> bool {
        [self.a, self.b, self.c, self.d, self.e, self.f]
            .iter()
            .all(|v| v.is_finite())
    }

    /// Whether a drawing may hold it: every entry finite and within
    /// `MAX_VALUE`, and the plane not collapsed (DESIGN.md §3).
    pub(crate) fn usable(self) -> bool {
        let within = [self.a, self.b, self.c, self.d, self.e, self.f]
            .iter()
            .all(|v| v.is_finite() && v.abs() <= crate::MAX_VALUE);
        let det = f64::from(self.a) * f64::from(self.d) - f64::from(self.b) * f64::from(self.c);
        within && det != 0.0 && det.is_finite() && (self.a * self.d - self.b * self.c) != 0.0
    }
}

/// An axis-aligned rectangle in some user space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub(crate) const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    /// Its edges within half of `MAX_VALUE` each way, so its size is
    /// within `MAX_VALUE`; a rectangle not finite is `ZERO`.
    pub(crate) fn clamped(self) -> Self {
        let limit = crate::MAX_VALUE / 2.0;
        let edge = |v: f32| v.clamp(-limit, limit);
        let (left, top) = (edge(self.x), edge(self.y));
        let (right, bottom) = (edge(self.x + self.width), edge(self.y + self.height));
        let out = Self {
            x: left,
            y: top,
            width: (right - left).max(0.0),
            height: (bottom - top).max(0.0),
        };
        if [out.x, out.y, out.width, out.height]
            .iter()
            .all(|v| v.is_finite())
        {
            out
        } else {
            Self::ZERO
        }
    }

    /// The smallest rectangle holding both, clamped as a drawing's are.
    pub fn union(self, other: Self) -> Self {
        let mut edges = Edges::of(self);
        edges.add(other);
        edges.rect()
    }

    /// Where both are, if anywhere.
    pub(crate) fn intersect(self, other: Self) -> Option<Self> {
        let (a, b) = (Edges::of(self), Edges::of(other));
        let out = Edges {
            left: a.left.max(b.left),
            top: a.top.max(b.top),
            right: a.right.min(b.right),
            bottom: a.bottom.min(b.bottom),
        };
        (out.left < out.right && out.top < out.bottom).then(|| out.rect())
    }

    /// The rectangle holding its four corners under `transform`.
    pub fn mapped(self, transform: Transform) -> Self {
        let corners = [
            (self.x, self.y),
            (self.x + self.width, self.y),
            (self.x, self.y + self.height),
            (self.x + self.width, self.y + self.height),
        ];
        let (mut left, mut top) = (f32::INFINITY, f32::INFINITY);
        let (mut right, mut bottom) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for corner in corners {
            let (x, y) = transform.apply(corner);
            (left, top) = (left.min(x), top.min(y));
            (right, bottom) = (right.max(x), bottom.max(y));
        }
        Self {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

/// A union of rectangles kept as its edges, so adding one more does not
/// round its size again; a `Rect` once, clamped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Edges {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Edges {
    pub(crate) fn of(rect: Rect) -> Self {
        let (x, y) = (f64::from(rect.x), f64::from(rect.y));
        Self {
            left: x,
            top: y,
            right: x + f64::from(rect.width),
            bottom: y + f64::from(rect.height),
        }
    }

    pub(crate) fn add(&mut self, rect: Rect) {
        let other = Self::of(rect);
        self.left = self.left.min(other.left);
        self.top = self.top.min(other.top);
        self.right = self.right.max(other.right);
        self.bottom = self.bottom.max(other.bottom);
    }

    /// Its edges within half of `MAX_VALUE` each way, its size rounded
    /// up so it holds every rectangle added; not finite, `ZERO`. Its
    /// left and top are an f32's, or the bound, each exact.
    pub(crate) fn rect(self) -> Rect {
        let limit = f64::from(crate::MAX_VALUE) / 2.0;
        let edge = |v: f64| v.clamp(-limit, limit);
        let up = |v: f64| {
            let near = v as f32;
            if f64::from(near) < v {
                near.next_up()
            } else {
                near
            }
        };
        let (left, top) = (edge(self.left) as f32, edge(self.top) as f32);
        let right = edge(self.right).max(f64::from(left));
        let bottom = edge(self.bottom).max(f64::from(top));
        let out = Rect {
            x: left,
            y: top,
            width: up(right - f64::from(left)).min(crate::MAX_VALUE),
            height: up(bottom - f64::from(top)).min(crate::MAX_VALUE),
        };
        if [out.x, out.y, out.width, out.height]
            .iter()
            .all(|v| v.is_finite())
        {
            out
        } else {
            Rect::ZERO
        }
    }
}

/// A run of one of the drawing's lists, read through its accessor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub len: u32,
}

impl Span {
    pub(crate) fn of<T>(list: &[T], start: usize) -> Self {
        let len = list.len().saturating_sub(start);
        Self {
            start: u32::try_from(start).unwrap_or(u32::MAX),
            len: u32::try_from(len).unwrap_or(0),
        }
    }

    pub(crate) fn slice<T>(self, list: &[T]) -> &[T] {
        let start = self.start as usize;
        list.get(start..start.saturating_add(self.len as usize))
            .unwrap_or_default()
    }
}

/// Straight (not premultiplied) sRGB with alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl Rgba {
    pub const BLACK: Self = Self {
        red: 0,
        green: 0,
        blue: 0,
        alpha: 255,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillRule {
    NonZero,
    EvenOdd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    /// `miter-clip` and `arcs` too.
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    Butt,
    Round,
    Square,
}

/// What a fill or stroke paints with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Paint {
    Color(Rgba),
    /// An index in `Drawing::gradient`: one of two or more stops.
    Gradient(u32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fill {
    pub paint: Paint,
    pub rule: FillRule,
    /// `fill-opacity`, 0 to 1.
    pub opacity: f32,
}

/// A stroke in its shape's user units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stroke {
    pub paint: Paint,
    /// Positive.
    pub width: f32,
    pub join: Join,
    pub cap: Cap,
    /// At least 1.
    pub miter_limit: f32,
    /// An even count of dash and gap lengths, none negative and some
    /// positive, read through `Drawing::dashes`; empty is solid.
    pub dashes: Span,
    pub dash_offset: f32,
    /// `stroke-opacity`, 0 to 1.
    pub opacity: f32,
}

/// A `clipPath` applied to a shape: its geometry is in `transform`'s
/// user space, the referencing element's, and with
/// `Units::ObjectBoundingBox` relative to `bounds`, that element's
/// bounding box in the same space (DESIGN.md §3 gives the order).
/// `bounds` means nothing for `Units::UserSpaceOnUse`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipUse {
    pub clip: u32,
    pub transform: Transform,
    pub bounds: Rect,
}

/// One shape to paint: its path under `transform`, to the root's user
/// space (the viewBox's), filled and then stroked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    /// One-based SVG element number in inline markup for pointer events.
    pub target: Option<core::num::NonZeroU16>,
    pub path: Span,
    pub transform: Transform,
    /// The path's geometric bounding box in its user units; an
    /// object-bounding-box gradient is relative to it.
    pub bounds: Rect,
    pub fill: Option<Fill>,
    pub stroke: Option<Stroke>,
    /// The element's own `opacity`, times any group's folded into it
    /// past `MAX_LAYERS`, 0 to 1.
    pub opacity: f32,
    /// The clips it is drawn through, intersected, outermost first: at
    /// most `MAX_CLIP_NEST`, read through `Drawing::clip_uses`.
    pub clip: Span,
}

/// The display list, in painting order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Shape(Shape),
    /// What follows to the matching `Pop` is drawn into a layer of its
    /// own, then composited at `opacity`; at most `MAX_LAYERS` deep.
    /// `bounds` holds everything drawn in it, strokes included, in the
    /// root's user space.
    Push {
        opacity: f32,
        bounds: Rect,
    },
    Pop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Units {
    ObjectBoundingBox,
    UserSpaceOnUse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spread {
    Pad,
    Reflect,
    Repeat,
}

/// A gradient's geometry, in `Units`: fractions of the shape's
/// bounding box, or user units (percentages already resolved).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GradientKind {
    Linear {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    Radial {
        cx: f32,
        cy: f32,
        r: f32,
        fx: f32,
        fy: f32,
        fr: f32,
    },
}

/// A gradient with its `href` chain resolved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gradient {
    pub kind: GradientKind,
    pub units: Units,
    /// `gradientTransform`, inside `units`' space.
    pub transform: Transform,
    pub spread: Spread,
    /// Two or more, read through `Drawing::stops`.
    pub stops: Span,
}

/// Offsets ascend, each 0 to 1; `stop-opacity` is in the color's alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stop {
    pub offset: f32,
    pub color: Rgba,
}

/// A `clipPath`: the union of its shapes, each under its transform in
/// the clip's space (`transform` then `units`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clip {
    pub units: Units,
    pub transform: Transform,
    pub shapes: Span,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipShape {
    pub path: Span,
    pub transform: Transform,
    pub rule: FillRule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Min,
    Mid,
    Max,
}

/// `preserveAspectRatio`: `align` none stretches to the viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AspectRatio {
    pub align: Option<(Align, Align)>,
    pub slice: bool,
}

impl AspectRatio {
    pub const DEFAULT: Self = Self {
        align: Some((Align::Mid, Align::Mid)),
        slice: false,
    };
}

/// The root `svg`'s viewport: absolute sizes in CSS px, if any.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub width: Option<f32>,
    pub height: Option<f32>,
    /// Positive width and height.
    pub view_box: Option<Rect>,
    pub aspect: AspectRatio,
}

/// What a layout lays the drawing by: sizes in CSS px and their ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Intrinsic {
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub ratio: Option<(f32, f32)>,
}

/// A document read: everything charged to the budget it was read in,
/// returned as it drops.
pub struct Drawing {
    pub(crate) viewport: Viewport,
    pub(crate) ops: BudgetVec<Op>,
    pub(crate) segments: BudgetVec<Segment>,
    pub(crate) dashes: BudgetVec<f32>,
    pub(crate) gradients: BudgetVec<Gradient>,
    pub(crate) stops: BudgetVec<Stop>,
    pub(crate) clips: BudgetVec<Clip>,
    pub(crate) clip_shapes: BudgetVec<ClipShape>,
    pub(crate) clip_uses: BudgetVec<ClipUse>,
    pub(crate) work: u64,
    pub(crate) target_count: u16,
    /// Read as an image (`Options::image`).
    pub(crate) image: bool,
    /// The size of the viewBox an image with none is fitted as if it had
    /// (`fit`), which its percentages are of.
    pub(crate) own: (f32, f32),
    /// Drawn into a box (`Options::object`): that viewBox is fitted with
    /// `preserveAspectRatio="none"`.
    pub(crate) boxed: bool,
    /// What it reads of that box beyond `fit` (`read_box`).
    pub(crate) of_box: bool,
}

/// The size an image of no width or height is drawn at, CSS's default
/// object size (CSS Images 3 §4.3): 300 by 150 CSS px.
pub const DEFAULT_OBJECT_SIZE: (f32, f32) = (300.0, 150.0);

impl Drawing {
    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    /// Whether reading it read its box (`Options::object`) beyond what
    /// `fit` does at any box: with no viewBox, an inline root, the box
    /// its viewport and what its percentages are of, or an image's whose
    /// width or height is not absolute, the viewBox it is fitted as if it
    /// had taken from the box; or a `<style media>` evaluated against
    /// the box. One read at a box that did not draws at another box,
    /// through `fit`, as it would read at that box. The promise is
    /// between two readings at boxes: one read with none, at its natural
    /// size, read no box and says so, but may read otherwise at one.
    pub fn read_box(&self) -> bool {
        self.of_box
    }

    /// Absolute width and height if given; the ratio from them when both
    /// are, else from the viewBox (CSS's natural sizes of an SVG image).
    pub fn intrinsic(&self) -> Intrinsic {
        let Viewport {
            width,
            height,
            view_box,
            ..
        } = self.viewport;
        let ratio = match (width, height) {
            (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some((w, h)),
            _ => view_box.map(|v| (v.width, v.height)),
        };
        Intrinsic {
            width,
            height,
            ratio,
        }
    }

    /// SVG elements numbered for pointer events, zero for an image.
    pub fn target_count(&self) -> usize {
        usize::from(self.target_count)
    }

    pub fn ops(&self) -> &[Op] {
        &self.ops
    }

    pub fn segments(&self, span: Span) -> &[Segment] {
        span.slice(&self.segments)
    }

    pub fn dashes(&self, span: Span) -> &[f32] {
        span.slice(&self.dashes)
    }

    pub fn gradient(&self, index: u32) -> Option<&Gradient> {
        self.gradients.get(index as usize)
    }

    pub fn stops(&self, span: Span) -> &[Stop] {
        span.slice(&self.stops)
    }

    pub fn clip(&self, index: u32) -> Option<&Clip> {
        self.clips.get(index as usize)
    }

    pub fn clip_shapes(&self, span: Span) -> &[ClipShape] {
        span.slice(&self.clip_shapes)
    }

    pub fn clip_uses(&self, span: Span) -> &[ClipUse] {
        span.slice(&self.clip_uses)
    }

    /// The work reading it took, in `Options::max_work`'s units.
    pub fn work(&self) -> u64 {
        self.work
    }

    /// The map from the root's user space to a box `width` by `height`
    /// at the origin: its viewBox fitted by its `preserveAspectRatio`
    /// (SVG 2 §8.2), else the identity. Read as an image, a root with no
    /// viewBox is fitted as if it had `0 0 width height` (DESIGN.md §3):
    /// into a box (`Options::object`), each its absolute size, else that
    /// share of the box's, else the box's, and stretched to the box as
    /// browsers draw an SVG image; with none, each its absolute size,
    /// else the default object size's, by its own `preserveAspectRatio`.
    /// None for a box of no size, or a map no drawing could hold.
    pub fn fit(&self, width: f32, height: f32) -> Option<Transform> {
        if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
            return None;
        }
        let aspect = self.viewport.aspect;
        let map = match (self.viewport.view_box, self.image) {
            (Some(view_box), _) => crate::transform::fit(view_box, aspect, width, height),
            (None, true) => {
                let (own_width, own_height) = self.own;
                // A zero size disables rendering, as a zero viewBox does.
                if own_width <= 0.0 || own_height <= 0.0 {
                    return None;
                }
                let view_box = Rect {
                    x: 0.0,
                    y: 0.0,
                    width: own_width,
                    height: own_height,
                };
                let aspect = if self.boxed {
                    AspectRatio {
                        align: None,
                        slice: false,
                    }
                } else {
                    aspect
                };
                crate::transform::fit(view_box, aspect, width, height)
            }
            (None, false) => Transform::IDENTITY,
        };
        map.usable().then_some(map)
    }
}
