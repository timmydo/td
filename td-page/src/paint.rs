//! A laid page painted (td-web/DESIGN.md §10, "Painting"): the canvas, each box's
//! background and borders in tree order, each line's content, then the
//! marks over it, all clipped to the pane, the damage and the boxes that
//! clip their descendants. Glyphs are drawn ordered by family and size so
//! td-ui remakes no atlas page per glyph. A paint is bounded by draws and
//! visits, by pixels and by other work; past any it stops and says it
//! was cut.

use crate::fonts::{Font, Measure};
use crate::page::{marker_box, Laid, Styled, LINE_THROUGH, OVERLINE, UNDERLINE};
use crate::search::Hit;
use crate::text::{self, Place};
use core::ops::ControlFlow;
use td_alloc::{Budget, BudgetError, BudgetVec};
use td_css::values::{ComputedValue, Property};
use td_css::ComputedStyle;
use td_draw::palette::{BORDER, INACTIVE_SELECTION, INK, KEYS, PAPER, SELECTED};
use td_draw::{Draw, GlyphStyle, Primitive, Rect};
use td_font::prose::Scale;
use td_html::document::{Namespace, NodeId};
use td_layout::block::BoxGeometry;
use td_layout::inline::{DisplayText, FontMetrics, Line, TextFragment, UNIT};
use td_layout::StyleId;
use td_math::f64 as math;

mod gradient;
pub(crate) use gradient::any as lists_gradient;
mod rounded;
mod shadow;
pub mod stream;

/// The most fills and glyphs one paint draws, and boxes, lines and
/// markers meeting the damage it visits; the rest is skipped and the
/// status row says so. A visit counts so that boxes, lines or markers
/// laid on one another, every one in the pane, end a paint however few
/// pixels they cover. Four times the glyphs of a 3840x2160 pane of 8 px
/// cells. Ordered by family and size, a frame remakes at most one atlas
/// page per pair.
pub const MAX_PAINT: usize = 262_144;
/// The glyphs' order's scratch at first, and the most glyphs a paint
/// draws unordered, past what that scratch could be grown to hold: each
/// could remake an atlas page, 47 µs at the largest sizes, so about 3 s
/// at worst.
pub const MAX_UNORDERED: usize = 65_536;
/// The most steps of other work one paint takes: each fragment, replaced
/// box and entry of the index looked at, each scalar replayed or
/// measured (and a tabbed fragment's bytes, which td-layout scans before
/// replaying it), and each ancestor stepped through for a ground. Four
/// steps a draw: a line replays at most td-layout's
/// `MAX_FRAGMENT_SCALARS` before its clip, so a pane of text meets
/// `MAX_PAINT` first.
pub const MAX_PAINT_WORK: usize = 4 * MAX_PAINT;
/// The most glyphs drawn at one pen: combining marks past it are not
/// drawn, so a run of them costs no more than this a scalar.
pub const MAX_STACKED: usize = 8;
/// The most pixels one paint fills, in panes: each fill charges what it
/// covers and each glyph its em square, within the clip, and a paint
/// stops at this many times the pane's area. A pane of text charges about
/// two panes (ems overlap at their advances), the canvas and a few
/// nested backgrounds one each, find's and the selection's grounds one;
/// the corpus charges at most 2.9 panes, so 8 leaves it room while
/// td-ui's fill rate (about 2 Gpx/s) holds a paint to tens of ms.
pub const PANES: u64 = 8;
/// A picture not opaque throughout is charged this many times its
/// pixels: td-ui blends one at about a fifth of its fill rate (0.4
/// Gpx/s against 2), and copies an opaque one at about that rate.
pub const BLEND: u64 = 5;
/// Fills held back from the sink so a later fill that covers one leaves
/// it undrawn; past this many the oldest is drawn.
const HELD: usize = 16;

pub use td_layout::viewport::Frame;

/// What a paint marks over the page.
#[derive(Clone, Copy, Debug, Default)]
pub struct Marks<'a> {
    pub hits: &'a [Hit],
    pub selection: Option<(Place, Place)>,
    /// The focused or hovered link, drawn as selected.
    pub link: Option<NodeId>,
    /// The focused form control, framed in the selection's colour.
    pub focus: Option<NodeId>,
    /// What the page's controls hold that their markup does not; none,
    /// each as its markup gives it.
    pub controls: Option<&'a dyn crate::controls::State>,
}

/// A glyph waiting to be drawn in its family and size's turn.
#[derive(Clone, Copy, Debug)]
struct Waiting {
    /// Family, size, then the order drawn.
    key: (u16, u16, u32),
    draw: Draw,
}

/// The glyphs of a paint, kept between paints so their storage is taken
/// once.
pub struct Scratch {
    glyphs: Option<BudgetVec<Waiting>>,
}

impl Scratch {
    /// None taken yet: `reserve` takes it at the first paint.
    pub fn new_empty() -> Self {
        Self { glyphs: None }
    }
    #[cfg(test)]
    pub fn new(memory: &Budget) -> Self {
        Self {
            glyphs: td_alloc::BudgetVec::with_capacity(memory, MAX_UNORDERED).ok(),
        }
    }
}

/// How a paint went.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Painted {
    /// Draws given to the sink.
    pub drawn: usize,
    /// The pixels charged against `PANES` panes.
    pub pixels: u64,
    /// `MAX_PAINT` or the pixel bound was reached and the rest skipped.
    pub cut: bool,
    /// Prose observation stopped at the reader's or the coverage budget's limit.
    pub description_cut: bool,
}

fn area(rect: Rect) -> u64 {
    u64::from(rect.width) * u64::from(rect.height)
}

/// Whether `outer` holds every pixel of `inner`.
fn covers(outer: Rect, inner: Rect) -> bool {
    let right = |r: Rect| r.x.saturating_add(i64::from(r.width));
    let bottom = |r: Rect| r.y.saturating_add(i64::from(r.height));
    inner.x >= outer.x
        && inner.y >= outer.y
        && right(inner) <= right(outer)
        && bottom(inner) <= bottom(outer)
}

/// The pens of a run of glyphs, so at most `MAX_STACKED` are drawn at one.
#[derive(Clone, Copy, Debug)]
struct Stack {
    x: i64,
    count: usize,
}

impl Stack {
    const NEW: Self = Self {
        x: i64::MIN,
        count: 0,
    };
    /// Whether a glyph at `x` is among the first `MAX_STACKED` there.
    fn admits(&mut self, x: i64) -> bool {
        if self.x == x {
            self.count = self.count.saturating_add(1);
        } else {
            *self = Self { x, count: 1 };
        }
        self.count <= MAX_STACKED
    }
}

const NOTHING: Rect = Rect {
    x: 0,
    y: 0,
    width: 0,
    height: 0,
};

struct Painter<'s, 'k> {
    sink: &'s mut dyn FnMut(Draw),
    damage: Rect,
    scale: Scale,
    /// Device pixels a CSS px spans.
    zoom: f64,
    /// Fills, glyphs and visits taken, against `MAX_PAINT`.
    taken: usize,
    /// Glyphs drawn unordered, against `MAX_UNORDERED`.
    unordered: usize,
    /// Other work, against `MAX_PAINT_WORK`.
    worked: usize,
    drawn: usize,
    /// Pixels charged, against `most`.
    pixels: u64,
    most: u64,
    cut: bool,
    coloured: bool,
    /// Fills not yet drawn, oldest first, each with its charge.
    held: [(Draw, u64); HELD],
    holding: usize,
    waiting: Option<&'k mut BudgetVec<Waiting>>,
}

impl<'s, 'k> Painter<'s, 'k> {
    fn new(
        sink: &'s mut dyn FnMut(Draw),
        frame: &Frame,
        damage: Rect,
        coloured: bool,
        waiting: Option<&'k mut BudgetVec<Waiting>>,
    ) -> Self {
        let nothing = Draw {
            clip: NOTHING,
            primitive: Primitive::Fill {
                rect: NOTHING,
                color: 0,
            },
        };
        Self {
            sink,
            damage,
            scale: frame.surface_scale(),
            zoom: frame.density(),
            taken: 0,
            unordered: 0,
            worked: 0,
            drawn: 0,
            pixels: 0,
            most: area(frame.pane).saturating_mul(PANES),
            cut: false,
            coloured,
            held: [(nothing, 0); HELD],
            holding: 0,
            waiting,
        }
    }
    fn room(&mut self) -> bool {
        if self.cut || self.taken >= MAX_PAINT {
            self.cut = true;
            return false;
        }
        true
    }
    /// Takes a box's, line's or marker's visit against `MAX_PAINT`, or
    /// one passed by as work.
    fn pass(&mut self, meets: bool) -> bool {
        if meets {
            self.visit()
        } else {
            self.work(1)
        }
    }
    /// Takes a box's, line's or marker's visit against `MAX_PAINT`.
    fn visit(&mut self) -> bool {
        if !self.room() {
            return false;
        }
        self.taken += 1;
        true
    }
    /// Takes `steps` of other work against `MAX_PAINT_WORK`; past it the
    /// paint is cut.
    fn work(&mut self, steps: usize) -> bool {
        let spent = self.worked.saturating_add(steps);
        if self.cut || spent > MAX_PAINT_WORK {
            self.cut = true;
            return false;
        }
        self.worked = spent;
        true
    }
    /// Takes one draw charging `pixels`, `refund` of those charged before
    /// given back; past the bound the paint is cut.
    fn charge(&mut self, pixels: u64, refund: u64) -> bool {
        let spent = self.pixels.saturating_sub(refund).saturating_add(pixels);
        if spent > self.most {
            self.cut = true;
            return false;
        }
        self.pixels = spent;
        self.taken += 1;
        true
    }
    fn emit(&mut self, draw: Draw) {
        self.drawn += 1;
        (self.sink)(draw);
    }
    /// Draws the fills held back, in order.
    fn release(&mut self) {
        for at in 0..self.holding {
            if let Some(&(draw, _)) = self.held.get(at) {
                self.emit(draw);
            }
        }
        self.holding = 0;
    }
    /// A colour as td-web draws it: off the palette's keys once the page
    /// sets colours, so no theme maps them.
    fn colour(&self, c: u32) -> u32 {
        let c = c & 0xff_ffff;
        if self.coloured && KEYS.iter().any(|&key| key & 0xff_ffff == c) {
            c ^ 1
        } else {
            c
        }
    }
    /// A fitted picture, `id` its layout's, at `rect` within `clip`,
    /// charged its pixels as a fill is, `BLEND` times them unless it is
    /// `opaque`, and held back in the fills' order;
    /// not opaque, it covers no fill held before it, and a later fill
    /// that covers it leaves it undrawn.
    fn image(&mut self, rect: Rect, clip: Rect, id: u64, opaque: bool) {
        let Some(clip) = clip
            .intersection(self.damage)
            .and_then(|c| c.intersection(rect))
        else {
            return;
        };
        if !self.room() {
            return;
        }
        let pixels = area(clip);
        let charged = if opaque {
            pixels
        } else {
            pixels.saturating_mul(BLEND)
        };
        if !self.charge(charged, 0) {
            return;
        }
        let draw = Draw {
            clip,
            primitive: Primitive::Image { id, rect },
        };
        self.hold(draw, charged);
    }
    /// `draw` held back after those held, the oldest drawn past `HELD`.
    fn hold(&mut self, draw: Draw, pixels: u64) {
        if self.holding >= HELD {
            if let Some(&(oldest, _)) = self.held.first() {
                self.emit(oldest);
            }
            self.held.copy_within(1.., 0);
            self.holding = HELD - 1;
        }
        if let Some(slot) = self.held.get_mut(self.holding) {
            *slot = (draw, pixels);
            self.holding += 1;
        }
    }
    /// An opaque fill. The fills held back that it covers are not drawn:
    /// it would cover them.
    fn fill(&mut self, rect: Rect, color: u32, clip: Rect) {
        let Some(clip) = clip
            .intersection(self.damage)
            .and_then(|c| c.intersection(rect))
        else {
            return;
        };
        if !self.room() {
            return;
        }
        let held = self.held.get(..self.holding).unwrap_or(&[]);
        let refund = held
            .iter()
            .filter(|(d, _)| covers(clip, d.clip))
            .fold(0u64, |sum, &(_, pixels)| sum.saturating_add(pixels));
        let pixels = area(clip);
        if !self.charge(pixels, refund) {
            return;
        }
        let mut kept = 0;
        for at in 0..self.holding {
            let Some(&entry) = self.held.get(at) else {
                break;
            };
            if covers(clip, entry.0.clip) {
                continue;
            }
            if let Some(slot) = self.held.get_mut(kept) {
                *slot = entry;
            }
            kept += 1;
        }
        self.holding = kept;
        let draw = Draw {
            clip,
            primitive: Primitive::Fill { rect, color },
        };
        self.hold(draw, pixels);
    }
    fn glyph(&mut self, x: i64, y: i64, scalar: char, style: GlyphStyle, clip: Rect) {
        let Some(clip) = clip.intersection(self.damage) else {
            return;
        };
        if !self.room() {
            return;
        }
        let em = u32::from(style.size.pixels(self.scale));
        let square = Rect {
            x,
            y,
            width: em,
            height: em,
        };
        // A space inks nothing, so it costs no fill.
        let pixels = if scalar == ' ' {
            0
        } else {
            square.intersection(clip).map_or(0, area)
        };
        if !self.charge(pixels, 0) {
            return;
        }
        let draw = Draw {
            clip,
            primitive: Primitive::Glyph {
                x,
                y,
                scalar,
                style,
            },
        };
        // Each page font a family of its own, so its glyphs come together.
        let family = u16::try_from(style.family.code()).unwrap_or(u16::MAX);
        let size = style.size.pixels(Scale::default());
        let waiting = Waiting {
            key: (family, size, u32::try_from(self.taken).unwrap_or(u32::MAX)),
            draw,
        };
        if self.keep(waiting) {
            return;
        }
        if self.unordered >= MAX_UNORDERED {
            self.cut = true;
            return;
        }
        self.unordered += 1;
        self.release();
        self.emit(draw);
    }
    /// Puts a glyph in order, the scratch grown by doubling to
    /// `MAX_PAINT` as it fills; false where it is full and not grown.
    fn keep(&mut self, waiting: Waiting) -> bool {
        let Some(list) = self.waiting.as_deref_mut() else {
            return false;
        };
        if list.len() == list.capacity() {
            let target = list.capacity().saturating_mul(2).clamp(1, MAX_PAINT);
            if target <= list.capacity() {
                return false;
            }
            let Ok(mut grown) = td_alloc::BudgetVec::with_capacity(list.budget(), target) else {
                return false;
            };
            for &kept in list.iter() {
                if grown.push_within_capacity(kept).is_err() {
                    return false;
                }
            }
            *list = grown;
        }
        list.push_within_capacity(waiting).is_ok()
    }
    /// Draws what is held and waiting, the glyphs by family, size, then
    /// the order they came in: a paint layer ends, whose ink lies under
    /// the next's fills.
    fn flush(&mut self) {
        self.release();
        if let Some(glyphs) = self.waiting.as_deref_mut() {
            glyphs.sort_unstable_by_key(|w| w.key);
            for w in glyphs.iter() {
                self.drawn += 1;
                (self.sink)(w.draw);
            }
            glyphs.clear();
        }
    }
    /// Draws what is held and waiting.
    fn finish(mut self) -> Painted {
        self.flush();
        Painted {
            drawn: self.drawn,
            pixels: self.pixels,
            cut: self.cut,
            description_cut: false,
        }
    }
}

fn rgb(c: td_css::values::Color) -> u32 {
    u32::from(c.red) << 16 | u32::from(c.green) << 8 | u32::from(c.blue)
}

/// `c` over `ground`, by its alpha; none for a transparent colour.
#[cfg(test)]
fn blend(c: td_css::values::Color, ground: u32) -> Option<u32> {
    match c.alpha {
        0 => None,
        255 => Some(rgb(c)),
        a => {
            let a = u32::from(a);
            let mut out = 0;
            for shift in [0, 8, 16] {
                let top = (rgb(c) >> shift) & 255;
                let under = (ground >> shift) & 255;
                out |= ((top * a + under * (255 - a) + 127) / 255) << shift;
            }
            Some(out)
        }
    }
}

/// `rgb` at `alpha`, as td-css computes a colour.
#[cfg(test)]
fn straight(rgb: u32, alpha: u8) -> td_css::values::Color {
    td_css::values::Color {
        red: (rgb >> 16) as u8,
        green: (rgb >> 8) as u8,
        blue: rgb as u8,
        alpha,
    }
}

/// Two alphas multiplied, rounded.
fn times(a: u8, b: u8) -> u8 {
    ((u32::from(a) * u32::from(b) + 127) / 255) as u8
}

/// What a box's content lies on, as paint composes it through the
/// opacity groups it lies in (CSS Color 4, "Transparency"): a colour drawn
/// within them is laid over the backgrounds laid in its group, and the
/// group at its opacity over what lies outside it, so a group's content
/// shows at its opacity whole, not each of its colours over the others at
/// it. Every step is affine in the premultiplied colour drawn, so however
/// deep the groups, what a colour `C` (premultiplied, 0 to 255) of alpha
/// `a` (0 to 1) shows as is `alpha C + beta - gamma a`, each channel:
/// `beta` is what shows where nothing is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Ground {
    alpha: f64,
    beta: [f64; 3],
    gamma: [f64; 3],
}

/// `c`'s channels, red first.
fn channels(c: u32) -> [f64; 3] {
    [16, 8, 0].map(|shift| f64::from((c >> shift) & 255))
}

impl Ground {
    fn of(base: u32) -> Self {
        let base = channels(base);
        Self {
            alpha: 1.0,
            beta: base,
            gamma: base,
        }
    }
    /// Within a box of `opacity`: a group opened, none for an opaque one.
    fn enter(mut self, opacity: u8) -> Self {
        if opacity == 255 {
            return self;
        }
        let o = f64::from(opacity) / 255.0;
        self.alpha *= o;
        for g in self.gamma.iter_mut() {
            *g *= o;
        }
        self
    }
    /// With a premultiplied colour `c` of alpha `a` laid in the innermost
    /// group, beneath what is drawn after.
    fn lay(self, c: [f64; 3], a: f64) -> Self {
        let mut out = self;
        for ((beta, gamma), c) in out.beta.iter_mut().zip(out.gamma.iter_mut()).zip(c) {
            let laid = self.alpha * c;
            *beta = laid + *beta - *gamma * a;
            *gamma = laid + *gamma * (1.0 - a);
        }
        out
    }
    /// With an opaque `colour` laid in the innermost group.
    fn on(self, colour: u32) -> Self {
        self.lay(channels(colour), 1.0)
    }
    /// Whether it is an opaque colour and no group: what is drawn on it is
    /// blended over that colour alone.
    fn flat(&self) -> bool {
        self.alpha == 1.0 && self.beta == self.gamma
    }
    /// A premultiplied colour `c` of alpha `a` as it shows; none where
    /// nothing of it does.
    fn shows(&self, c: [f64; 3], a: f64) -> Option<u32> {
        if a <= 0.0 || self.alpha * a <= 1e-9 {
            return None;
        }
        let mut out = 0u32;
        for (((beta, gamma), c), shift) in self.beta.iter().zip(self.gamma).zip(c).zip([16, 8, 0]) {
            let channel = self.alpha * c + beta - gamma * a;
            out |= (math::round(channel).clamp(0.0, 255.0) as u32) << shift;
        }
        Some(out)
    }
    /// `c` drawn on this ground as it shows; none where nothing does.
    fn shown(&self, c: td_css::values::Color) -> Option<u32> {
        let a = f64::from(c.alpha) / 255.0;
        self.shows(channels(rgb(c)).map(|channel| channel * a), a)
    }
    /// The colour showing where nothing more is drawn.
    fn screen(&self) -> u32 {
        self.beta.iter().zip([16, 8, 0]).fold(0, |out, (b, shift)| {
            out | (math::round(*b).clamp(0.0, 255.0) as u32) << shift
        })
    }
}

pub(crate) fn colour_of(
    style: &ComputedStyle,
    property: Property,
) -> Option<td_css::values::Color> {
    match style.get(property) {
        Some(ComputedValue::Color(c)) => Some(*c),
        Some(ComputedValue::Keyword(k)) if k.eq_ignore_ascii_case("currentcolor") => {
            Some(style.color())
        }
        _ => None,
    }
}

fn hidden(style: &ComputedStyle) -> bool {
    matches!(
        style.get(Property::Visibility),
        Some(ComputedValue::Keyword("hidden" | "collapse"))
    )
}

/// The longest path a `Chain` holds: td-layout nests boxes at most
/// `MAX_DEPTH` deep, so every path from the root is shorter.
const DEEPEST: usize = td_layout::MAX_DEPTH + 2;

/// Values worked out down one path from the root, each entry the parent
/// of the next, kept through a paint: asked in tree order (a few passes
/// of it where floats paint after the rest), a paint steps through each
/// ancestor about once, not once an item. Keys follow tree order,
/// an ancestor's below its descendants'.
struct Chain<V> {
    held: [(u64, V); DEEPEST],
    len: usize,
    /// The keys a walk stepped through, nearest first.
    path: [u64; DEEPEST],
}

impl<V: Copy> Chain<V> {
    fn new(empty: V) -> Self {
        Self {
            held: [(0, empty); DEEPEST],
            len: 0,
            path: [0; DEEPEST],
        }
    }
    /// The value at `key`: `over(key, under)`, `under` its parent's (`up`
    /// names it) and `root` above the root. Each key stepped through to
    /// one held is charged to `p`'s work, and each value made what
    /// `over` says it cost; none once that cuts the paint.
    fn value(
        &mut self,
        p: &mut Painter,
        key: u64,
        up: impl Fn(u64) -> Option<u64>,
        over: impl Fn(u64, V) -> (V, usize),
        root: V,
    ) -> Option<V> {
        let mut walked = 0usize;
        let mut at = Some(key);
        let mut under = None;
        'walk: while let Some(here) = at {
            // What is not `here` or its ancestor is no ancestor of
            // anything asked for after, in tree order.
            while let Some(top) = self.len.checked_sub(1) {
                let Some(&(held, value)) = self.held.get(top) else {
                    break;
                };
                if held == here {
                    under = Some(value);
                    break 'walk;
                }
                if held < here {
                    break;
                }
                self.len = top;
            }
            let Some(slot) = self.path.get_mut(walked) else {
                break;
            };
            if !p.work(1) {
                return None;
            }
            *slot = here;
            walked += 1;
            at = up(here);
        }
        let mut value = match under {
            Some(value) => value,
            None => {
                self.len = 0;
                root
            }
        };
        for &here in self.path.get(..walked).unwrap_or(&[]).iter().rev() {
            let (made, cost) = over(here, value);
            value = made;
            if let Some(slot) = self.held.get_mut(self.len) {
                *slot = (here, value);
                self.len += 1;
            }
            if cost > 0 && !p.work(cost) {
                return None;
            }
        }
        Some(value)
    }
}

/// A geometry's key in tree order: its node's rank, then, of one node's,
/// the outermost first, as `Laid::painted` orders them within a pass.
fn geometry_key(laid: &Laid, at: u32) -> u64 {
    let rank = laid
        .geometry(at)
        .map_or(u32::MAX, |g| laid.tree().rank(g.node));
    u64::from(rank) << 32 | u64::from(u32::MAX - at)
}

fn geometry_of_key(key: u64) -> u32 {
    u32::MAX - (key & u64::from(u32::MAX)) as u32
}

/// A geometry's opacity, read only on a page where some box has one
/// (`Styled::translucent`).
fn opacity_at(laid: &Laid, at: u32) -> u8 {
    if !laid.styled().translucent {
        return 255;
    }
    laid.geometry(at)
        .and_then(|g| laid.styled().style(g.style))
        .map_or(255, crate::page::opacity)
}

/// A geometry's ground for what lies in it: `under`, its parent's,
/// within its opacity, on its background if that is opaque, and on its
/// gradients' colour at its middle, laid over its background at any
/// alpha as they are painted on it; and the work its gradients cost.
fn within(laid: &Laid, at: u32, under: Ground, zoom: f64) -> (Ground, usize) {
    let ground = under.enter(opacity_at(laid, at));
    // The canvas's box's background is the canvas's, already beneath.
    if laid.canvas() == Some(at) {
        return (ground, 0);
    }
    let Some(g) = laid.geometry(at) else {
        return (ground, 0);
    };
    let Some(style) = laid.styled().style(g.style) else {
        return (ground, 0);
    };
    let Some((middle, cost)) = gradient_middle(style, g, zoom) else {
        let ground = match colour_of(style, Property::BackgroundColor).filter(|c| c.alpha == 255) {
            Some(c) => ground.on(rgb(c)),
            None => ground,
        };
        return (ground, 0);
    };
    let ground = beneath_images(style, ground);
    match middle {
        Some([r, gr, b, a]) => (ground.lay([r, gr, b], a / 255.0), cost),
        None => (ground, cost),
    }
}

/// `ground` with a box's background colour laid on it at its alpha: what
/// its background images are painted on.
fn beneath_images(style: &ComputedStyle, ground: Ground) -> Ground {
    match colour_of(style, Property::BackgroundColor).filter(|c| c.alpha > 0) {
        Some(c) => {
            let a = f64::from(c.alpha) / 255.0;
            ground.lay(channels(rgb(c)).map(|v| v * a), a)
        }
        None => ground,
    }
}

/// The colour a box's gradients lay at the middle of its padding box,
/// premultiplied, at `zoom` device pixels a CSS px, and the work it
/// cost; none without background images.
fn gradient_middle(
    style: &ComputedStyle,
    g: &BoxGeometry,
    zoom: f64,
) -> Option<(Option<[f64; 4]>, usize)> {
    let Some(ComputedValue::Images(images)) = style
        .get(Property::BackgroundImage)
        .filter(|v| matches!(v, ComputedValue::Images(images) if gradient::any(images)))
    else {
        return None;
    };
    let (b, w) = (g.border, g.border_widths);
    let edges = [
        b.x + w.left,
        b.y + w.top,
        b.x + b.width - w.right,
        b.y + b.height - w.bottom,
    ]
    // Rounded to device pixels as paint rounds them.
    .map(|e| math::round(e * zoom));
    Some((
        gradient::middle(images, edges, zoom),
        gradient::cost(images),
    ))
}

/// What a geometry's content lies on: the nearest ancestor's, itself
/// included, with an opaque background, else the canvas's, within the
/// opacity groups of those between. None once the walk cuts the paint.
fn ground_of(
    p: &mut Painter,
    grounds: &mut Chain<Ground>,
    laid: &Laid,
    at: Option<u32>,
    canvas: u32,
) -> Option<Ground> {
    let Some(at) = at else {
        return Some(Ground::of(canvas));
    };
    let zoom = p.zoom;
    grounds.value(
        p,
        geometry_key(laid, at),
        |key| {
            laid.parent(geometry_of_key(key))
                .map(|up| geometry_key(laid, up))
        },
        |key, under| within(laid, geometry_of_key(key), under, zoom),
        Ground::of(canvas),
    )
}

/// The canvas (CSS 2.2 §14.2, Backgrounds 3 §2.11.2): the background of
/// the box `Laid::canvas` names, the root element's where its computed
/// background is not transparent and `none`, else the HTML body
/// element's (the root's first `body` or `frameset` child); its colour,
/// else `PAPER`; and the work its gradients cost.
fn canvas(laid: &Laid, zoom: f64) -> (u32, usize) {
    let Some(g) = laid.canvas().and_then(|at| laid.geometry(at)) else {
        return (PAPER, 0);
    };
    let Some(style) = laid.styled().style(g.style) else {
        return (PAPER, 0);
    };
    let colour = colour_of(style, Property::BackgroundColor).filter(|c| c.alpha > 0);
    // A gradient there gives the canvas its colour at its middle.
    let (middle, cost) = gradient_middle(style, g, zoom).unwrap_or((None, 0));
    if colour.is_none() && middle.is_none() {
        return (PAPER, cost);
    }
    let mut ground = beneath_images(style, Ground::of(PAPER));
    if let Some([r, gr, b, a]) = middle {
        ground = ground.lay([r, gr, b], a / 255.0);
    }
    (ground.screen(), cost)
}

/// Geometry `at`'s background pictures' layers, the last listed lowest
/// (Backgrounds 3 §2.1), each unit drawn as a picture is, charged its
/// pixels and a unit of work, within the layer's clip box (none for
/// the canvas's), `clip` and the damage. In a box with rounded corners
/// (`cut`: its style, border box and paint), what the box drew outside
/// its clip box's curves is laid over each layer's corners, as a
/// picture's are.
fn paint_tiles(
    p: &mut Painter,
    laid: &Laid,
    frame: &Frame,
    at: u32,
    clip: Rect,
    cut: Option<(&ComputedStyle, &BoxGeometry, Corners<'_>)>,
) {
    let (first, tiles) = laid.tiles_of(at);
    for (index, tile) in tiles.iter().enumerate().rev() {
        let id = laid.tile_id(first.saturating_add(index));
        let own = tile.clip.map(|[l, t, r, b]| Rect {
            x: frame.x.saturating_add(l),
            y: frame.y.saturating_add(t),
            width: u32::try_from(r.saturating_sub(l)).unwrap_or(0),
            height: u32::try_from(b.saturating_sub(t)).unwrap_or(0),
        });
        let within = match own {
            Some(own) => own.intersection(clip),
            None => Some(clip),
        };
        let Some(area) = within.and_then(|area| area.intersection(p.damage)) else {
            continue;
        };
        let opaque = laid.opaque(id);
        let (x, y) = (frame.x as f64 + tile.x, frame.y as f64 + tile.y);
        // The units meeting the area along an axis: unit k's edge at
        // `origin` plus k steps.
        let span = |origin: f64, step: Option<f64>, size: u32, from: i64, to: i64| match step {
            Some(step) if step > 0.0 => {
                let first = math::floor((from as f64 - origin - f64::from(size)) / step) as i64;
                let first = first.saturating_add(1);
                let last = (math::ceil((to as f64 - origin) / step) as i64).saturating_sub(1);
                (first, last)
            }
            _ => (0, 0),
        };
        let right = area.x.saturating_add(i64::from(area.width));
        let bottom = area.y.saturating_add(i64::from(area.height));
        let (x0, x1) = span(x, tile.step_x, tile.width, area.x, right);
        let (y0, y1) = span(y, tile.step_y, tile.height, area.y, bottom);
        let at_step = |origin: f64, step: Option<f64>, k: i64| {
            math::round(origin + step.unwrap_or(0.0) * k as f64) as i64
        };
        let unit = |kx: i64, ky: i64| Rect {
            x: at_step(x, tile.step_x, kx),
            y: at_step(y, tile.step_y, ky),
            width: tile.width,
            height: tile.height,
        };
        for ky in y0..=y1 {
            for kx in x0..=x1 {
                if !p.work(1) {
                    return;
                }
                p.image(unit(kx, ky), area, id, opaque);
                if p.cut {
                    return;
                }
            }
        }
        let (Some((style, g, corners)), Some(own)) = (cut, own) else {
            continue;
        };
        // The unit over the clip box's top left mixes the curves' pixels.
        let near = |origin: f64, step: Option<f64>, at: i64, (lo, hi): (i64, i64)| match step {
            Some(step) if step > 0.0 => {
                (math::floor((at as f64 - origin) / step) as i64).clamp(lo, hi)
            }
            _ => 0,
        };
        let corner = unit(
            near(x, tile.step_x, own.x, (x0, x1)),
            near(y, tile.step_y, own.y, (y0, y1)),
        );
        let b = g.border;
        let place = Placed {
            node: g.node,
            style: g.style,
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
            baseline: b.y,
            border: [b.x, b.y, b.width, b.height],
        };
        cut_corners(
            p, laid, frame, style, &place, own, corner, area, id, corners,
        );
    }
}

const SIDES: &[(Property, Property)] = &[
    (Property::BorderTopStyle, Property::BorderTopColor),
    (Property::BorderRightStyle, Property::BorderRightColor),
    (Property::BorderBottomStyle, Property::BorderBottomColor),
    (Property::BorderLeftStyle, Property::BorderLeftColor),
];

/// A box's corner radii in device pixels, fitted to its border box of
/// `width` by `height` CSS px; none when every corner is square.
fn radii_of(
    style: &ComputedStyle,
    frame: &Frame,
    width: f64,
    height: f64,
) -> Option<rounded::Radii> {
    // Top left, top right, bottom right, bottom left: read by position.
    const CORNERS: [Property; 4] = [
        Property::BorderTopLeftRadius,
        Property::BorderTopRightRadius,
        Property::BorderBottomRightRadius,
        Property::BorderBottomLeftRadius,
    ];
    let scale = frame.density();
    let mut radii = [(0.0, 0.0); 4];
    let mut round = false;
    for (slot, property) in radii.iter_mut().zip(CORNERS) {
        if let Some(ComputedValue::Corner(c)) = style.get(property) {
            *slot = (
                c.horizontal.resolve(width) * scale,
                c.vertical.resolve(height) * scale,
            );
            round |= slot.0 > 0.0 && slot.1 > 0.0;
        }
    }
    round.then_some(radii)
}

/// A box's gradient layers within its padding edge, rounded with it, over
/// its background colour on the ground outside it.
#[allow(clippy::too_many_arguments)]
fn paint_images(
    p: &mut Painter,
    grounds: &mut Chain<Ground>,
    laid: &Laid,
    frame: &Frame,
    at: u32,
    g: &BoxGeometry,
    style: &ComputedStyle,
    images: &td_css::values::Images,
    canvas: u32,
    clip: Rect,
) {
    let (b, w) = (g.border, g.border_widths);
    let Some(rect) = frame.rect(b.x, b.y, b.width, b.height) else {
        return;
    };
    let Some(under) = ground_of(p, grounds, laid, laid.parent(at), canvas) else {
        return;
    };
    let ground = beneath_images(style, under.enter(opacity_at(laid, at)));
    let outer = [
        rect.x as f64,
        rect.y as f64,
        rect.x.saturating_add(i64::from(rect.width)) as f64,
        rect.y.saturating_add(i64::from(rect.height)) as f64,
    ];
    let edges = [
        frame.x(b.x + w.left) as f64,
        frame.y(b.y + w.top) as f64,
        frame.x(b.x + b.width - w.right) as f64,
        frame.y(b.y + b.height - w.bottom) as f64,
    ];
    let [ol, ot, or, ob] = outer;
    let [il, it, ir, ib] = edges;
    let radii = radii_of(style, frame, b.width, b.height)
        .map(|radii| {
            rounded::inside(
                rounded::fitted(radii, or - ol, ob - ot),
                [il - ol, it - ot, or - ir, ob - ib],
            )
        })
        .unwrap_or([(0.0, 0.0); 4]);
    let area = gradient::Area {
        edges,
        radii,
        scale: frame.density(),
    };
    gradient::paint(p, images, &area, ground, clip);
}

/// A box's outer shadows, beneath its background, cast by its border
/// edge and its corners, on the ground outside it within its opacity;
/// what they show, for the box's curve to mix with. None where none
/// shows.
#[allow(clippy::too_many_arguments)]
fn paint_shadows(
    p: &mut Painter,
    grounds: &mut Chain<Ground>,
    laid: &Laid,
    frame: &Frame,
    at: u32,
    g: &BoxGeometry,
    style: &ComputedStyle,
    shadows: &[td_css::values::Shadow],
    canvas: u32,
    clip: Rect,
) -> Option<shadow::Shade> {
    if shadows.iter().all(|s| s.inset || s.color.alpha == 0) {
        return None;
    }
    let b = g.border;
    let under = ground_of(p, grounds, laid, laid.parent(at), canvas)?;
    // A box of no area still casts its spread shadow.
    let outer = [
        frame.x(b.x) as f64,
        frame.y(b.y) as f64,
        frame.x(b.x + b.width) as f64,
        frame.y(b.y + b.height) as f64,
    ];
    let [l, t, r, bottom] = outer;
    let radii = radii_of(style, frame, b.width, b.height)
        .map(|radii| rounded::fitted(radii, r - l, bottom - t))
        .unwrap_or([(0.0, 0.0); 4]);
    let caster = shadow::Caster { outer, radii };
    let ground = under.enter(opacity_at(laid, at));
    let shade = shadow::Shade::of(p, shadows, frame.density(), &caster, ground)?;
    shadow::paint(p, &shade, &caster, clip);
    Some(shade)
}

/// The shape of a box with rounded corners, to paint: its background
/// within its rounded border edge and its border's sides between that
/// and its rounded padding edge, over its ground. None for no box shown,
/// or once a walk to its ground cuts the paint.
#[allow(clippy::too_many_arguments)]
fn rounded_box<'a>(
    p: &mut Painter,
    grounds: &mut Chain<Ground>,
    laid: &Laid,
    frame: &Frame,
    at: u32,
    g: &BoxGeometry,
    style: &ComputedStyle,
    radii: rounded::Radii,
    canvas: u32,
    shade: Option<&'a shadow::Shade>,
) -> Option<rounded::Rounded<'a>> {
    let (b, w) = (g.border, g.border_widths);
    let rect = frame.rect(b.x, b.y, b.width, b.height)?;
    let under = ground_of(p, grounds, laid, laid.parent(at), canvas)?;
    let under = under.enter(opacity_at(laid, at));
    let outer = [
        rect.x as f64,
        rect.y as f64,
        rect.x.saturating_add(i64::from(rect.width)) as f64,
        rect.y.saturating_add(i64::from(rect.height)) as f64,
    ];
    // A side not drawn is no width; the inner edges on whole device
    // pixels, as a square box's sides are filled.
    let drawn = |style_of: Property, width: f64| {
        width > 0.0
            && !matches!(
                style.get(style_of),
                None | Some(ComputedValue::Keyword("none" | "hidden"))
            )
    };
    let width_of = |side: usize, width: f64| {
        if SIDES
            .get(side)
            .is_some_and(|&(style_of, _)| drawn(style_of, width))
        {
            width
        } else {
            0.0
        }
    };
    let (top, right, bottom, left) = (
        width_of(0, w.top),
        width_of(1, w.right),
        width_of(2, w.bottom),
        width_of(3, w.left),
    );
    let inner = [
        frame.x(b.x + left) as f64,
        frame.y(b.y + top) as f64,
        frame.x(b.x + b.width - right) as f64,
        frame.y(b.y + b.height - bottom) as f64,
    ];
    let [ol, ot, or, ob] = outer;
    let [il, it, ir, ib] = inner;
    let radii = rounded::fitted(radii, or - ol, ob - ot);
    let ground = under.screen();
    // The canvas's box's colour is the canvas's (`paint_box`).
    let background = colour_of(style, Property::BackgroundColor)
        .filter(|c| c.alpha > 0 && laid.canvas() != Some(at));
    let shown_background = background.and_then(|c| under.shown(c));
    // A side is laid over an opaque background.
    let over = match background {
        Some(c) if c.alpha == 255 => under.on(rgb(c)),
        _ => under,
    };
    let fill = shown_background.unwrap_or(ground);
    let widths = [top, right, bottom, left];
    let mut sides = [fill; 4];
    for ((slot, &(_, colour)), width) in sides.iter_mut().zip(SIDES).zip(widths) {
        if width > 0.0 {
            let c = colour_of(style, colour).unwrap_or_else(|| style.color());
            *slot = over.shown(c).unwrap_or(fill);
        }
    }
    Some(rounded::Rounded {
        outer,
        radii,
        inner,
        inner_radii: rounded::inside(radii, [il - ol, it - ot, or - ir, ob - ib]),
        ground,
        background: fill,
        filled: shown_background.is_some(),
        sides,
        parted: sides.iter().any(|&s| Some(&s) != sides.first()),
        picture: None,
        beneath: None,
        shade,
    })
}

#[allow(clippy::too_many_arguments)]
fn paint_box(
    p: &mut Painter,
    grounds: &mut Chain<Ground>,
    laid: &Laid,
    measure: &mut Measure,
    frame: &Frame,
    at: u32,
    g: &BoxGeometry,
    canvas: u32,
    marks: &Marks,
) {
    let Some(style) = laid.styled().style(g.style) else {
        return;
    };
    if hidden(style) {
        return;
    }
    let Some(clip) = frame.clip(laid.outer_clip(at)) else {
        return;
    };
    let b = g.border;
    // A block-level form control draws itself over its border box, as an
    // inline one does: the page's background and border are not its.
    if let Some(control) = laid.tree().control(g.node).filter(|_| g.replaced) {
        let place = Placed {
            node: g.node,
            style: g.style,
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
            baseline: b.y,
            border: [b.x, b.y, b.width, b.height],
        };
        let rect = frame.rect(b.x, b.y, b.width, b.height);
        if let Some((rect, inner)) = rect.and_then(|rect| Some((rect, rect.intersection(clip)?))) {
            paint_control(
                p,
                measure,
                frame,
                laid.tree(),
                style,
                &control,
                &place,
                rect,
                inner,
                marks,
            );
        }
        return;
    }
    // The canvas's box's background is the canvas's (Backgrounds 3
    // §2.11.2), painted over the whole pane first: its borders alone here.
    let own = laid.canvas() != Some(at);
    // Its outer shadows lie beneath its background.
    let shade = match style.get(Property::BoxShadow) {
        Some(ComputedValue::Shadows(list)) => {
            paint_shadows(p, grounds, laid, frame, at, g, style, list, canvas, clip)
        }
        _ => None,
    };
    let radii = radii_of(style, frame, b.width, b.height);
    let shape = radii.and_then(|radii| {
        rounded_box(
            p,
            grounds,
            laid,
            frame,
            at,
            g,
            style,
            radii,
            canvas,
            shade.as_ref(),
        )
    });
    if let Some(shape) = &shape {
        rounded::paint(p, shape, clip);
    } else if radii.is_none() {
        // The ground is walked to only for a translucent colour, or on a
        // page with translucent boxes, which an opaque colour may lie in.
        let translucent = laid.styled().translucent;
        let mut under: Option<Ground> = None;
        let mut shown = |p: &mut Painter, c: td_css::values::Color| match c.alpha {
            0 => None,
            255 if !translucent => Some(rgb(c)),
            _ => {
                if under.is_none() {
                    under = ground_of(p, grounds, laid, laid.parent(at), canvas)
                        .map(|g| g.enter(opacity_at(laid, at)));
                }
                under?.shown(c)
            }
        };
        // The canvas's box's colour is the canvas's alone, under every
        // layer: drawn again here, it would hide the root context's
        // negative layers.
        let colour = colour_of(style, Property::BackgroundColor).filter(|_| own);
        if let Some(c) = colour.and_then(|c| shown(p, c)) {
            if let Some(rect) = frame.rect(b.x, b.y, b.width, b.height) {
                let color = p.colour(c);
                p.fill(rect, color, clip);
            }
        }
        let w = g.border_widths;
        let sides = [
            (b.x, b.y, b.width, w.top),
            (b.x + b.width - w.right, b.y, w.right, b.height),
            (b.x, b.y + b.height - w.bottom, b.width, w.bottom),
            (b.x, b.y, w.left, b.height),
        ];
        for (&(style_of, colour), &(x, y, width, height)) in SIDES.iter().zip(sides.iter()) {
            if width <= 0.0 || height <= 0.0 {
                continue;
            }
            let drawn = !matches!(
                style.get(style_of),
                None | Some(ComputedValue::Keyword("none" | "hidden"))
            );
            if !drawn {
                continue;
            }
            let c = colour_of(style, colour).unwrap_or_else(|| style.color());
            if let (Some(c), Some(rect)) = (shown(p, c), frame.rect(x, y, width, height)) {
                let color = p.colour(c);
                p.fill(rect, color, clip);
            }
        }
    }
    // Its gradients over its background colour, within its padding edge;
    // the canvas's box's beneath its pictures with the canvas.
    if let Some(ComputedValue::Images(images)) = style
        .get(Property::BackgroundImage)
        .filter(|v| own && matches!(v, ComputedValue::Images(images) if gradient::any(images)))
    {
        paint_images(p, grounds, laid, frame, at, g, style, images, canvas, clip);
    }
    // Its background pictures, over its gradients, each within its clip
    // box; in a box with rounded corners, what it drew outside them laid
    // over their corners. The canvas's box drew its own over the pane.
    if own && !laid.tiles_of(at).1.is_empty() {
        let corners = match radii {
            Some(_) => ground_of(p, grounds, laid, Some(at), canvas).map(|ground| Corners {
                beneath: shape.as_ref(),
                ground: ground.screen(),
            }),
            None => None,
        };
        let cut = corners.map(|corners| (style, g, corners));
        paint_tiles(p, laid, frame, at, clip, cut);
    }
    // A focused `button` element is framed as a focused control is, over
    // its own border box, not a pseudo-element's in it: the selection's
    // colour, two CSS px thick.
    if marks.focus == Some(g.node)
        && g.pseudo.is_none()
        && (crate::controls::is_button(laid.tree().document(), g.node)
            || laid.tree().is_summary(g.node))
    {
        if let Some(rect) = frame.rect(b.x, b.y, b.width, b.height) {
            let one = frame.stroke().saturating_mul(2);
            frame_sides(p, rect, one, SELECTED, clip);
        }
    }
    // A block-level replaced box: its picture, else its placeholder, its
    // `alt` text on the first line's baseline in its own font.
    if g.replaced {
        let c = g.content;
        let line = FontMetrics::line(measure, style);
        let place = Placed {
            node: g.node,
            style: g.style,
            x: c.x,
            y: c.y,
            width: c.width,
            height: c.height,
            baseline: c.y + f64::from(line.baseline) / f64::from(UNIT),
            border: [b.x, b.y, b.width, b.height],
        };
        // A picture's rounded corners show what the box drew there.
        let Some(ground) = ground_of(p, grounds, laid, Some(at), canvas) else {
            return;
        };
        let corners = Corners {
            beneath: shape.as_ref(),
            ground: ground.screen(),
        };
        paint_picture(
            p, laid, measure, frame, &place, clip, ground, corners, marks,
        );
    }
}

/// What shows in the corners a box's radii cut from its picture: the
/// box's own paint, when it is rounded, else the ground.
#[derive(Clone, Copy)]
struct Corners<'a> {
    beneath: Option<&'a rounded::Rounded<'a>>,
    ground: u32,
}

/// Backgrounds laid over one another as one, premultiplied, and the
/// opacity of the inline boxes they lie in, multiplied.
#[derive(Clone, Copy, Debug)]
struct Tint {
    sum: [f64; 3],
    alpha: f64,
    /// Some background was not wholly transparent.
    found: bool,
    opacity: u8,
}

impl Tint {
    const CLEAR: Self = Self {
        sum: [0.0; 3],
        alpha: 0.0,
        found: false,
        opacity: 255,
    };
    /// These with `c` laid over them.
    fn with(self, c: td_css::values::Color) -> Self {
        let share = f64::from(c.alpha) / 255.0;
        let mut sum = self.sum;
        for (total, channel) in sum.iter_mut().zip([c.red, c.green, c.blue]) {
            *total = share * f64::from(channel) + (1.0 - share) * *total;
        }
        Self {
            sum,
            alpha: share + (1.0 - share) * self.alpha,
            found: self.found || c.alpha > 0,
            opacity: self.opacity,
        }
    }
    /// The tint over `ground` as one colour; none when nothing showed.
    #[cfg(test)]
    fn over(self, ground: u32) -> Option<u32> {
        if !self.found {
            return None;
        }
        let mut out = 0u32;
        for (total, shift) in self.sum.iter().zip([16u32, 8, 0]) {
            let under = f64::from((ground >> shift) & 255);
            let channel = (total + (1.0 - self.alpha) * under)
                .round()
                .clamp(0.0, 255.0) as u32;
            out |= channel << shift;
        }
        Some(out)
    }
}

/// The backgrounds of the inline ancestors of box `index` as one tint:
/// all lie over the same extent, so what shows is the innermost opaque
/// one and the translucent ones inside it, up to the first box that is
/// not inline. None once the walk cuts the paint.
fn inline_tint(
    p: &mut Painter,
    tints: &mut Chain<Tint>,
    styled: &Styled,
    index: usize,
) -> Option<Tint> {
    let Some(parent) = styled.node_of(index).and_then(|b| b.parent) else {
        return Some(Tint::CLEAR);
    };
    // Box indexes follow tree order, a parent's below its children's.
    let node = |key: u64| usize::try_from(key).ok().and_then(|at| styled.node_of(at));
    let over = |key: u64, under: Tint| {
        let Some(b) = node(key).filter(|b| b.kind == td_layout::BoxKind::Inline) else {
            return Tint::CLEAR;
        };
        let style = styled.style(b.style);
        let under = match style.filter(|_| styled.translucent) {
            Some(s) => Tint {
                opacity: times(under.opacity, crate::page::opacity(s)),
                ..under
            },
            None => under,
        };
        match style.and_then(|s| colour_of(s, Property::BackgroundColor)) {
            Some(c) => under.with(td_css::values::Color {
                alpha: times(c.alpha, under.opacity),
                ..c
            }),
            None => under,
        }
    };
    tints.value(
        p,
        parent.index() as u64,
        |key| node(key)?.parent.map(|up| up.index() as u64),
        |key, under| (over(key, under), 0),
        Tint::CLEAR,
    )
}

/// What a scalar is marked as, if anything.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mark {
    None,
    Hit,
    Selected,
}

fn mark_of(
    marks: &Marks,
    link: Option<NodeId>,
    start: Place,
    hits: &mut usize,
    selectable: bool,
) -> Mark {
    if let Some((s, e)) = marks.selection {
        if selectable && start >= s && start < e {
            return Mark::Selected;
        }
    }
    if link.is_some() && link == marks.link {
        return Mark::Selected;
    }
    while marks.hits.get(*hits).is_some_and(|hit| hit.end <= start) {
        *hits += 1;
    }
    if marks.hits.get(*hits).is_some_and(|hit| hit.start <= start) {
        return Mark::Hit;
    }
    Mark::None
}

// A combining mark can share an interior pen of a right-to-left run.
fn joins_highlight(from: i64, to: i64, x: i64, end: i64) -> bool {
    x == to || end == from || (x == end && (from..=to).contains(&x))
}

/// Reserve the end of an overflowing LTR line at paint time. The
/// fragments and their ranges still describe the original text.
fn ellipsis<'a>(
    p: &mut Painter,
    laid: &'a Laid,
    at: Option<u32>,
    line: &Line,
    measure: &mut Measure,
) -> Option<(&'a ComputedStyle, f64)> {
    let block = laid.geometry(at?)?;
    let area = block.content;
    if line.fragments.is_empty() {
        return None;
    }
    let style = laid.styled().style(block.style)?;
    if !matches!(
        style.get(Property::TextOverflow),
        Some(ComputedValue::Keyword("ellipsis"))
    ) || !matches!(
        style.get(Property::OverflowX),
        Some(ComputedValue::Keyword(
            "hidden" | "clip" | "auto" | "scroll"
        ))
    ) || hidden(style)
        || !p.work(2)
    {
        return None;
    }
    let right = area.x + area.width + laid.horizontal_offset(at?);
    let mut edges = line
        .fragments
        .iter()
        .map(|f| f.x + f.width)
        .chain(line.replaced.iter().map(|r| r.x + r.width));
    loop {
        if !p.work(1) {
            return None;
        }
        if edges.next()? > right {
            break;
        }
    }
    let marker = crate::page::px(measure.advance(style, '…'));
    let x = right - marker;
    let first = line.fragments.first()?;
    // Preserve the first whole source scalar, even if case expands it.
    if !p.work(first.range.len()) {
        return None;
    }
    let mut edge = None;
    text::source_extents(laid, measure, line, first, None, |e, _| {
        edge = Some(e.x + e.width);
        ControlFlow::Break(())
    });
    let start = edge?;
    (marker > 0.0 && start <= x).then_some((style, x))
}

// Inline-blocks already painted their boxes. Split a fill only
// where it meets their border rectangles. Negative margins mean
// those rectangles can overlap and need not be in horizontal order.
fn inline_fill(p: &mut Painter, line: &Line, frame: &Frame, rect: Rect, color: u32, clip: Rect) {
    if line.replaced.is_empty() {
        p.fill(rect, color, clip);
        return;
    }
    let Some(r) = rect
        .intersection(clip)
        .and_then(|r| r.intersection(p.damage))
    else {
        return;
    };
    let right = r.x.saturating_add(i64::from(r.width));
    let bottom = r.y.saturating_add(i64::from(r.height));
    let mut y = r.y;
    while y < bottom {
        let mut next = bottom;
        let mut x = r.x;
        while x < right {
            let mut gap = right;
            let mut covered = x;
            for item in line.replaced.iter() {
                if !p.work(1) {
                    return;
                }
                if !item.atomic {
                    continue;
                }
                let Some(b) = frame
                    .rect(item.x, item.y, item.width, item.height)
                    .and_then(|a| a.intersection(r))
                else {
                    continue;
                };
                if b.y > y {
                    next = next.min(b.y);
                    continue;
                }
                let end = b.y.saturating_add(i64::from(b.height));
                if end <= y {
                    continue;
                }
                next = next.min(end);
                if b.x > x {
                    gap = gap.min(b.x);
                } else {
                    covered = covered.max(b.x.saturating_add(i64::from(b.width)));
                }
            }
            if covered > x {
                x = covered;
            } else {
                p.fill(
                    Rect {
                        x,
                        y,
                        width: (gap - x) as u32,
                        height: (next - y) as u32,
                    },
                    color,
                    clip,
                );
                x = gap;
            }
        }
        y = next;
    }
}

fn paint_inlines(
    p: &mut Painter,
    laid: &Laid,
    line: &Line,
    frame: &Frame,
    clip: Rect,
    ground: Ground,
    tints: &mut Chain<Tint>,
) {
    let styled = laid.styled();
    for piece in line.inlines() {
        if !p.work(1) {
            return;
        }
        let Some(node) = styled.styled().box_node(piece.id) else {
            continue;
        };
        let Some(style) = styled.style(node.style).filter(|s| !hidden(s)) else {
            continue;
        };
        let b = piece.border;
        let y = line.y + b.y;
        let Some(rect) = frame.rect(b.x, y, b.width, b.height) else {
            continue;
        };
        let Some(under) = inline_tint(p, tints, styled, piece.id.index()) else {
            return;
        };
        let opacity = times(under.opacity, crate::page::opacity(style));
        let ground = ground.lay(under.sum, under.alpha);
        let fade = |c: td_css::values::Color| td_css::values::Color {
            alpha: times(c.alpha, opacity),
            ..c
        };
        let own = colour_of(style, Property::BackgroundColor).map(fade);
        if let Some(rgb) = own.and_then(|c| ground.shown(c)) {
            let color = p.colour(rgb);
            inline_fill(p, line, frame, rect, color, clip);
        }
        let behind = own.map_or(Tint::CLEAR, |c| Tint::CLEAR.with(c));
        let ground = ground.lay(behind.sum, behind.alpha);
        let px = |prop| match style.get(prop) {
            Some(ComputedValue::Length(td_css::values::Length::Px(n))) => *n,
            _ => 0.,
        };
        let top = px(Property::BorderTopWidth);
        let bottom = px(Property::BorderBottomWidth);
        let left = if piece.first {
            px(Property::BorderLeftWidth)
        } else {
            0.
        };
        let right = if piece.last {
            px(Property::BorderRightWidth)
        } else {
            0.
        };
        let sides = [
            (b.x, y, b.width, top),
            (b.x + b.width - right, y, right, b.height),
            (b.x, y + b.height - bottom, b.width, bottom),
            (b.x, y, left, b.height),
        ];
        for (&(kind, colour), (x, y, w, h)) in SIDES.iter().zip(sides) {
            if w <= 0.
                || h <= 0.
                || matches!(
                    style.get(kind),
                    None | Some(ComputedValue::Keyword("none" | "hidden"))
                )
            {
                continue;
            }
            let c = colour_of(style, colour).unwrap_or_else(|| style.color());
            if let (Some(rgb), Some(rect)) = (ground.shown(fade(c)), frame.rect(x, y, w, h)) {
                let color = p.colour(rgb);
                inline_fill(p, line, frame, rect, color, clip);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_text(
    p: &mut Painter,
    laid: &Laid,
    measure: &mut Measure,
    frame: &Frame,
    line: &Line,
    index: usize,
    f: &TextFragment,
    clip: Rect,
    before: Option<i64>,
    ground: Ground,
    marks: &Marks,
    tints: &mut Chain<Tint>,
    stack: &mut Stack,
    reading: &mut Reading,
) {
    if !p.work(1) {
        return;
    }
    let styled = laid.styled();
    let Some(style) = styled.style(f.style) else {
        return;
    };
    if hidden(style) {
        return;
    }
    let font = measure.font(style);
    let scale = i64::from(frame.stroke());
    let overhang = i64::from(td_draw::overhang(font.size, frame.surface_scale()));
    // Ink reaches an em past a pen at most: none past these is drawn.
    let left_edge = clip.x - overhang;
    let right_edge = clip.x + i64::from(clip.width) + overhang;
    if frame.x(f.x + f.width) < left_edge || frame.x(f.x) > right_edge {
        return;
    }
    // A generated fragment's box is its generated text box, within its
    // pseudo-element's box, whose tint and decorations it takes.
    let box_index = if f.generated {
        styled.styled().generated_box(f).map(|id| id.index())
    } else {
        styled.box_of(f.node)
    };
    let mut ground = ground;
    let mut opacity = 255;
    if let Some(index) = box_index {
        let Some(tint) = inline_tint(p, tints, styled, index) else {
            return;
        };
        opacity = tint.opacity;
        // The tint is laid in the innermost group, the text's ground; on
        // an opaque colour alone, as the one colour it shows as.
        if tint.found {
            let shown = ground.shows(tint.sum, tint.alpha);
            ground = match shown {
                Some(shown) if ground.flat() => ground.on(shown),
                _ => ground.lay(tint.sum, tint.alpha),
            };
        }
    }
    let color = style.color();
    let color = td_css::values::Color {
        alpha: times(color.alpha, opacity),
        ..color
    };
    let Some(ink) = ground.shown(color) else {
        return;
    };
    let ink = p.colour(ink);
    let shown_ground = p.colour(ground.screen());
    let baseline = frame.y(line.y + line.text_baseline(index));
    let top = measure.metrics().top_at(font.size, baseline);
    let link = laid.tree().link(f.node);
    let selectable = styled.selectable(f.node);
    let line_top = frame.y(line.y);
    let line_bottom = frame.y(line.y + line.height);
    let mut hits = marks
        .hits
        .partition_point(|hit| hit.end <= text::Place::new(laid, f.node, f.range.start));
    let mut run: Option<(i64, i64, Mark)> = None;
    let mut glyphs = [(0i64, ' ', Mark::None, font); 64];
    let mut pending = 0usize;
    // Marked glyphs in the theme's pairs, which no page colour moves: the
    // selection's paper on `SELECTED`, a match's ink on
    // `INACTIVE_SELECTION`, legible whatever the page's own colours.
    let flush =
        |p: &mut Painter, run: Option<(i64, i64, Mark)>, glyphs: &[(i64, char, Mark, Font)]| {
            if let Some((from, to, mark)) = run {
                let color = match mark {
                    Mark::Selected => SELECTED,
                    Mark::Hit => INACTIVE_SELECTION,
                    Mark::None => 0,
                };
                if mark != Mark::None && to > from {
                    let rect = Rect {
                        x: from,
                        y: line_top,
                        width: u32::try_from(to - from).unwrap_or(0),
                        height: u32::try_from(line_bottom - line_top).unwrap_or(0),
                    };
                    p.fill(rect, color, clip);
                }
            }
            for &(x, c, mark, font) in glyphs {
                let (ink, ground) = match mark {
                    Mark::Selected => (PAPER, SELECTED),
                    Mark::Hit => (INK, INACTIVE_SELECTION),
                    Mark::None => (ink, shown_ground),
                };
                p.glyph(x, top, c, font.glyph(ink, ground), clip);
            }
        };
    // td-layout scans a tabbed fragment whole before it replays it.
    if f.display == DisplayText::Source {
        let tabbed = styled
            .styled()
            .fragment_text(f)
            .filter(|text| text.contains('\t'));
        if tabbed.is_some_and(|text| !p.work(text.len())) {
            return;
        }
    }
    let source = text::fragment_text(laid, f);
    if !source.is_ascii() && !p.work(source.len()) {
        return;
    }
    let direction = text::direction(laid, f);
    let isolated = direction.is_some();
    if isolated {
        // Embedded runs can take up to 126 reordering passes.
        let explicit = source
            .chars()
            .any(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'));
        if !p.work(source.len().saturating_mul(if explicit { 24 } else { 3 })) {
            return;
        }
    }
    // Taken past every return but the replay's end, so it goes back.
    let mut resolver = measure.resolver(font);
    let invisible = measure.metrics().invisible(font.family);
    let ok = text::replay(laid, measure, line, f, direction, |e, _, glyph| {
        if !p.work(1) {
            return ControlFlow::Break(());
        }
        let x = frame.x(e.x);
        let end = frame.x(e.x + e.width);
        // Pens only go right but for a negative advance: past the clip's
        // right edge, the rest of the fragment is past it too.
        if !isolated && x > right_edge && e.width >= 0.0 {
            return ControlFlow::Break(());
        }
        if before.is_some_and(|edge| end > edge || x >= edge) {
            return ControlFlow::Continue(());
        }
        if end < left_edge || x > right_edge {
            return ControlFlow::Continue(());
        }
        // Generated text holds no place, so no match or selection marks
        // it; a focused link marks it with the rest of the link.
        let mark = if !f.generated {
            mark_of(marks, link, e.start, &mut hits, selectable)
        } else if link.is_some() && link == marks.link {
            Mark::Selected
        } else {
            Mark::None
        };
        match run {
            Some((from, to, m))
                if m == mark
                    && pending < glyphs.len()
                    && (!isolated || joins_highlight(from, to, x, end)) =>
            {
                run = Some(if isolated {
                    (from.min(x), to.max(end), m)
                } else {
                    (from, end, m)
                });
            }
            _ => {
                flush(p, run, glyphs.get(..pending).unwrap_or(&[]));
                pending = 0;
                run = Some((x, end, mark));
            }
        }
        if !td_layout::inline::format_control(e.shown) && !invisible(e.shown) && stack.admits(x) {
            if let Some(slot) = glyphs.get_mut(pending) {
                if reading.report.is_some()
                    && !f.generated
                    && ink != shown_ground
                    && end > x
                    && !p.cut
                {
                    let at = (x.midpoint(end), line_top.midpoint(line_bottom));
                    if clip.contains(at.0, at.1) && p.damage.contains(at.0, at.1) {
                        let (dx, dy) = laid.motion(laid.line_geometry(line));
                        reading.glyph(
                            laid,
                            (e.x + e.width / 2. - dx, line.y + line.height / 2. - dy),
                            PageChar {
                                at,
                                scalar: shown(e.shown),
                                link,
                            },
                        );
                    }
                }
                let font = resolver.font(e.shown);
                // Keep a page font if only it covers the original letter.
                let glyph = if glyph != e.shown
                    && matches!(font.family, td_font::prose::TextFamily::Page(_))
                    && resolver.font(glyph).family != font.family
                {
                    e.shown
                } else {
                    glyph
                };
                *slot = (x, shown(glyph), mark, font);
                pending += 1;
            }
        }
        ControlFlow::Continue(())
    });
    flush(p, run, glyphs.get(..pending).unwrap_or(&[]));
    measure.give_back(resolver);
    if !ok {
        return;
    }
    // Decorations: this text's and its ancestors', a pixel at scale one.
    let decorations = box_index.map_or(0, |index| styled.decorations(index));
    let thick = u32::try_from(scale.max(1)).unwrap_or(1);
    let size = i64::from(font.size.pixels(frame.surface_scale()));
    let x = frame.x(f.x);
    let width = u32::try_from(frame.x(f.x + f.width) - x).unwrap_or(0);
    let offset = crate::page::underline_offset(style)
        .map_or(scale, |n| math::round(n * frame.density()) as i64);
    for (bit, y) in [
        (UNDERLINE, baseline.saturating_add(offset)),
        (OVERLINE, top),
        (LINE_THROUGH, baseline - size * 3 / 10),
    ] {
        if decorations & bit != 0 {
            let rect = Rect {
                x,
                y,
                width,
                height: thick,
            };
            p.fill(rect, ink, clip);
        }
    }
}

/// The scalar drawn for `c`: white space, a preserved tab among it, as a
/// space, which every face draws blank, so td-ui's seam reads words
/// apart (td-ui/DESIGN.md, "The semantic seam").
fn shown(c: char) -> char {
    if c.is_whitespace() {
        ' '
    } else {
        c
    }
}

/// Text drawn in `font` from `x` on a baseline, clipped, at most
/// `MAX_STACKED` glyphs at one pen and `MAX_ALT_SCALARS` scalars; for alt
/// text and markers, whose advances td-web measures itself.
#[allow(clippy::too_many_arguments)]
fn paint_run(
    p: &mut Painter,
    measure: &mut Measure,
    frame: &Frame,
    font: Font,
    text: impl Iterator<Item = char>,
    x: f64,
    baseline: i64,
    ink: u32,
    ground: u32,
    clip: Rect,
) {
    let top = measure.metrics().top_at(font.size, baseline);
    let mut pen = x;
    let mut stack = Stack::NEW;
    let invisible = measure.metrics().invisible(font.family);
    for c in text.take(crate::page::MAX_ALT_SCALARS) {
        if frame.x(pen) > clip.x + i64::from(clip.width) || !p.work(1) {
            break;
        }
        if c.is_control() || invisible(c) {
            continue;
        }
        let at = frame.x(pen);
        if stack.admits(at) {
            let drawn = font.in_family(measure.family_of(font, c));
            p.glyph(at, top, shown(c), drawn.glyph(ink, ground), clip);
        }
        pen += crate::page::px(measure.advance_in(font, c));
    }
}

/// A line's replaced boxes, each as `paint_picture` draws it; an
/// inline-block's placeholder draws nothing, its box and lines drawing it.
#[allow(clippy::too_many_arguments)]
fn paint_replaced(
    p: &mut Painter,
    laid: &Laid,
    measure: &mut Measure,
    frame: &Frame,
    line: &Line,
    clip: Rect,
    ground: Ground,
    marks: &Marks,
) {
    for r in line.replaced.iter() {
        if !p.work(1) {
            return;
        }
        if r.atomic {
            continue;
        }
        let place = Placed {
            node: r.node,
            style: r.style,
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
            baseline: line.y + line.baseline,
            border: [r.x, r.y, r.width, r.height],
        };
        paint_picture(
            p,
            laid,
            measure,
            frame,
            &place,
            clip,
            ground,
            Corners {
                beneath: None,
                ground: ground.screen(),
            },
            marks,
        );
    }
}

/// A replaced box where a layout placed it, inline or block-level, and
/// the baseline its `alt` text is drawn on.
struct Placed {
    node: NodeId,
    style: StyleId,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    baseline: f64,
    /// Its border box: x, y, width and height, whose corners cut it.
    border: [f64; 4],
}

/// A picture `id` drawn at `rect` in a box with rounded corners, within
/// `cut`, the box whose corners cut it (the picture's own, or a
/// background layer's clip box): what the box drew beneath those
/// corners (`corners`: its own rounded paint, else the ground) laid
/// over them, the pixels the curve crosses mixed from that and the
/// picture. The radii are the border box's, less the edges between it
/// and `cut`, as a padding or content edge's are (Backgrounds 3 §5.3).
#[allow(clippy::too_many_arguments)]
fn cut_corners(
    p: &mut Painter,
    laid: &Laid,
    frame: &Frame,
    style: &ComputedStyle,
    r: &Placed,
    cut: Rect,
    rect: Rect,
    clip: Rect,
    id: u64,
    corners: Corners<'_>,
) {
    let [x, y, width, height] = r.border;
    let Some(radii) = radii_of(style, frame, width, height) else {
        return;
    };
    let (Some(border), Some((fitted, factor))) =
        (frame.rect(x, y, width, height), laid.fitted_by(id))
    else {
        return;
    };
    let edges = |r: Rect| {
        [
            r.x as f64,
            r.y as f64,
            r.x.saturating_add(i64::from(r.width)) as f64,
            r.y.saturating_add(i64::from(r.height)) as f64,
        ]
    };
    let (outer, drawn) = (edges(border), edges(cut));
    let [bl, bt, br, bb] = outer;
    let [dl, dt, dr, db] = drawn;
    let radii = rounded::fitted(radii, br - bl, bb - bt);
    let radii = rounded::inside(
        radii,
        [
            (dl - bl).max(0.0),
            (dt - bt).max(0.0),
            (br - dr).max(0.0),
            (bb - db).max(0.0),
        ],
    );
    let shape = rounded::Rounded {
        outer: drawn,
        radii,
        inner: drawn,
        inner_radii: radii,
        ground: corners.ground,
        background: corners.ground,
        filled: false,
        sides: [corners.ground; 4],
        parted: false,
        picture: Some(rounded::Picture {
            fitted,
            x: rect.x,
            y: rect.y,
            factor,
        }),
        beneath: corners.beneath,
        shade: None,
    };
    rounded::paint(p, &shape, clip);
}

/// A replaced box: its picture fitted to it, once it has come and been
/// fitted; else a frame, its `alt` text in it. A picture in the link
/// marked is framed as a placeholder in it is.
#[allow(clippy::too_many_arguments)]
fn paint_picture(
    p: &mut Painter,
    laid: &Laid,
    measure: &mut Measure,
    frame: &Frame,
    r: &Placed,
    clip: Rect,
    ground: Ground,
    corners: Corners<'_>,
    marks: &Marks,
) {
    let Some(style) = laid.styled().style(r.style) else {
        return;
    };
    if hidden(style) {
        return;
    }
    let Some(rect) = frame.rect(r.x, r.y, r.width, r.height) else {
        return;
    };
    let Some(inner) = rect.intersection(clip) else {
        return;
    };
    if let Some(control) = laid.tree().control(r.node) {
        return paint_control(
            p,
            measure,
            frame,
            laid.tree(),
            style,
            &control,
            r,
            rect,
            inner,
            marks,
        );
    }
    let one = frame.stroke();
    let selected = laid
        .tree()
        .link(r.node)
        .is_some_and(|l| Some(l) == marks.link);
    let fitted = laid.fitted(r.node);
    if let Some(id) = fitted {
        if let Some(image) = laid.object_size(id).and_then(|(w, h)| {
            frame.rect(r.x + (r.width - w) * 0.5, r.y + (r.height - h) * 0.5, w, h)
        }) {
            if let Some(visible) = inner.intersection(image) {
                p.image(image, visible, id, laid.opaque(id));
                cut_corners(p, laid, frame, style, r, rect, image, visible, id, corners);
            }
        }
        if !selected {
            return;
        }
    }
    // An inline drawing not painted, or refused, is nothing, as a
    // browser draws a broken one; its frame only shows its link chosen.
    // A blank scripted canvas is transparent too.
    let drawing = laid
        .tree()
        .document()
        .node(r.node)
        .and_then(|node| node.element())
        .is_some_and(|e| {
            e.namespace == Namespace::Svg || (e.namespace == Namespace::Html && e.name == "canvas")
        });
    // A clear pixel, measured or empty, draws nothing.
    let blank = laid.blank(r.node).is_some();
    // A placeholder one CSS pixel high or wide would be a solid line.
    let spacer = r.width <= 1.0 || r.height <= 1.0;
    if !selected && (drawing || blank || spacer) {
        return;
    }
    let frame_colour = if selected { SELECTED } else { BORDER };
    for side in [
        Rect {
            height: one.min(rect.height),
            ..rect
        },
        Rect {
            y: rect.y + i64::from(rect.height.saturating_sub(one)),
            height: one.min(rect.height),
            ..rect
        },
        Rect {
            width: one.min(rect.width),
            ..rect
        },
        Rect {
            x: rect.x + i64::from(rect.width.saturating_sub(one)),
            width: one.min(rect.width),
            ..rect
        },
    ] {
        p.fill(side, frame_colour, clip);
    }
    // Only a missing picture with room for its frame shows `alt` text.
    if fitted.is_some() || blank || drawing || spacer {
        return;
    }
    if let Some(alt) = laid.tree().alt(r.node).filter(|alt| !alt.is_empty()) {
        let font = measure.font(style);
        let screen = ground.screen();
        let ink = ground.shown(style.color()).map_or(screen, |c| p.colour(c));
        let baseline = frame.y(r.baseline);
        let ground = p.colour(screen);
        paint_run(
            p,
            measure,
            frame,
            font,
            alt.chars(),
            r.x,
            baseline,
            ink,
            ground,
            inner,
        );
    }
}

/// A control's ground, a button's face, the frame about either, its text
/// and placeholder use theme keys unless restricted to one scheme.
const FIELD: u32 = PAPER;
const BUTTON_FACE: u32 = td_draw::palette::CHROME;
const CONTROL_FRAME: u32 = BORDER;
const CONTROL_INK: u32 = INK;
const PLACEHOLDER: u32 = td_draw::palette::LINE_NUMBER;

/// A frame `one` device px thick along `rect`'s four sides, in `edge`.
fn frame_sides(p: &mut Painter, rect: Rect, one: u32, edge: u32, clip: Rect) {
    for side in [
        Rect {
            height: one.min(rect.height),
            ..rect
        },
        Rect {
            y: rect.y + i64::from(rect.height.saturating_sub(one)),
            height: one.min(rect.height),
            ..rect
        },
        Rect {
            width: one.min(rect.width),
            ..rect
        },
        Rect {
            x: rect.x + i64::from(rect.width.saturating_sub(one)),
            width: one.min(rect.width),
            ..rect
        },
    ] {
        p.fill(side, edge, clip);
    }
}

/// Paint each control over the value from the snapshot or markup
/// (td-web/DESIGN.md §10, "Form controls").
#[allow(clippy::too_many_arguments)]
fn paint_control(
    p: &mut Painter,
    measure: &mut Measure,
    frame: &Frame,
    tree: &crate::tree::Tree,
    style: &ComputedStyle,
    control: &crate::controls::Control<'_>,
    r: &Placed,
    rect: Rect,
    clip: Rect,
    marks: &Marks<'_>,
) {
    use crate::controls::{self, Control, ARROW, BORDER as EDGE, BUTTON_PADDING, FIELD_PADDING};
    let document = tree.document();
    let control = &match marks.controls {
        Some(state) => control.with(tree, r.node, state),
        None => *control,
    };
    // Focused, its frame drawn in the selection's colour, twice as thick.
    let focused = marks.focus == Some(r.node);
    let scale = frame.stroke();
    let one = if focused {
        scale.saturating_mul(2)
    } else {
        scale
    };
    // Dual-scheme and unspecified controls follow the live td-ui palette.
    // Single-scheme surfaces use literal colours outside its remapping keys.
    let (field, button, border, foreground, muted) = match style.get(Property::ColorScheme) {
        Some(ComputedValue::Keyword("light")) => (0xffffff, 0xf0f0f0, 0x777777, 0x191919, 0x616161),
        Some(ComputedValue::Keyword("dark")) => (0x222222, 0x343434, 0x999999, 0xf2f2f2, 0xbcbcbc),
        _ => (FIELD, BUTTON_FACE, CONTROL_FRAME, CONTROL_INK, PLACEHOLDER),
    };
    let face = match control {
        Control::Button { .. } | Control::File => button,
        _ => field,
    };
    let ground = face;
    p.fill(rect, ground, clip);
    let edge = if focused { SELECTED } else { border };
    frame_sides(p, rect, one, edge, clip);
    // A disabled control's text and marks are greyed, as a placeholder's.
    let ink = if crate::controls::disabled(tree, r.node) {
        muted
    } else {
        foreground
    };
    let font = measure.font(style);
    let line = measure.line(style);
    let line_height = crate::page::px(line.height);
    let padding = match control {
        Control::Button { .. } | Control::File => BUTTON_PADDING,
        _ => FIELD_PADDING,
    };
    let inset = (f64::from(EDGE + padding.0), f64::from(EDGE + padding.1));
    let left = r.x + inset.0;
    // A select keeps its arrow's room clear of its label.
    let room = match control {
        Control::Select { .. } => f64::from(ARROW),
        _ => 0.0,
    };
    // The text within the frame and its padding, never over them.
    let inside = frame
        .rect(
            left,
            r.y + inset.1,
            (r.width - 2.0 * inset.0 - room).max(0.0),
            (r.height - 2.0 * inset.1).max(0.0),
        )
        .and_then(|inside| inside.intersection(clip));
    let height = (r.height * f64::from(UNIT)) as u32;
    let centred = controls::baseline(padding, line.height, line.baseline, height);
    let baseline = frame.y(r.y + crate::page::px(centred));
    // Text is drawn only where its padding leaves room and the clip
    // meets it; the arrow and the check are drawn regardless.
    let text = |p: &mut Painter,
                measure: &mut Measure,
                scalars: &mut dyn Iterator<Item = char>,
                x,
                at,
                ink| {
        if let Some(inside) = inside {
            paint_run(p, measure, frame, font, scalars, x, at, ink, ground, inside);
        }
    };
    // One line of a text control's text from `left`, scrolled `scroll`
    // 1/64 CSS px, in its band `(top, high)` CSS px down the box: the
    // selection's ground under its columns `from..to`, its scalars (the
    // selected ones as the page's selection is), and the caret before
    // column `caret`; `end` its count of scalars, its caller's walk. False
    // once paint's work runs out. Each walk of its text to a column is a
    // scalar's work each.
    let line_of = |p: &mut Painter,
                   measure: &mut Measure,
                   (shown, end): (controls::Shown<'_>, usize),
                   (top, high, baseline): (f64, f64, i64),
                   scroll: u32,
                   selection: Option<(usize, usize)>,
                   caret: Option<usize>,
                   ink| {
        // A column past the first walks the line from its start, the
        // scalars it drops among them: its scan's work.
        let at = |p: &mut Painter, measure: &mut Measure, column: usize| {
            let walk = if column == 0 {
                0
            } else {
                shown.scan().max(column)
            };
            p.work(walk).then(|| {
                let advance = shown.advance(measure, style, column);
                left + (f64::from(advance) - f64::from(scroll)) / f64::from(UNIT)
            })
        };
        if let Some((from, to)) = selection {
            let (Some(x0), Some(x1)) = (at(p, measure, from), at(p, measure, to)) else {
                return false;
            };
            if let (Some(band), Some(inside)) = (frame.rect(x0, top, x1 - x0, high), inside) {
                p.fill(band, SELECTED, inside);
            }
        }
        if let Some(inside) = inside.filter(|_| end > 0) {
            // From the first scalar the scroll leaves in sight, in runs
            // of paint's bound until past the box's right edge.
            let first = if scroll == 0 {
                0
            } else if p.work(shown.scan()) {
                shown.first(measure, style, scroll).0
            } else {
                return false;
            };
            // Runs stop at the box's right edge or the clip's, if nearer.
            let right = r.x + r.width - inset.0;
            let clipped = inside.x + i64::from(inside.width);
            let (from, to) = selection.unwrap_or((end, end));
            for (start, stop, (ink, ground)) in [
                (first, from, (ink, ground)),
                (from.max(first), to, (PAPER, SELECTED)),
                (to.max(first), end, (ink, ground)),
            ] {
                let mut column = start;
                while column < stop {
                    let Some(x) =
                        at(p, measure, column).filter(|&x| x < right && frame.x(x) < clipped)
                    else {
                        break;
                    };
                    let n = crate::page::MAX_ALT_SCALARS.min(stop - column);
                    let mut scalars = shown.scalars().skip(column).take(n);
                    paint_run(
                        p,
                        measure,
                        frame,
                        font,
                        &mut scalars,
                        x,
                        baseline,
                        ink,
                        ground,
                        inside,
                    );
                    column += n;
                }
            }
        }
        // The caret, a CSS px wide down the band, at most at the text's
        // last px across: a wrapped row as wide as the box, or spaces
        // hanging past it, leave it in sight at the edge.
        if let Some(caret) = caret {
            let Some(x) = at(p, measure, caret) else {
                return false;
            };
            let x = x.min(r.x + r.width - inset.0 - 1.0).max(left);
            if let (Some(bar), Some(inside)) = (frame.rect(x, top, 1.0, high), inside) {
                p.fill(bar, ink, inside);
            }
        }
        true
    };
    // The edited selection's columns, when it holds any.
    let selected = |editing: Option<controls::Editing>| {
        editing
            .and_then(|e| Some((e.anchor?, e.caret)))
            .filter(|(anchor, caret)| anchor != caret)
            .map(|(a, c)| (a.min(c), a.max(c)))
    };
    let state = marks.controls;
    match *control {
        Control::Field {
            value,
            placeholder,
            masked,
            ..
        } => {
            let value = state.and_then(|s| s.typed(r.node)).unwrap_or(value);
            let editing = state.and_then(|s| s.editing(r.node)).filter(|_| focused);
            let masked = masked && !editing.is_some_and(|e| e.shown);
            let room = ((r.width - 2.0 * inset.0).max(0.0) * f64::from(UNIT)) as u32;
            // Its scalars as its editor holds them (`field_scalars`: line
            // breaks and other control characters are no text, so neither
            // are they bullets).
            let shown = controls::Shown::field(value, masked);
            let scroll = match editing {
                Some(e) if p.work(e.caret) => shown.scroll(measure, style, e.caret, room),
                Some(_) => return,
                None => 0,
            };
            if !p.work(shown.scan()) {
                return;
            }
            let end = shown.scalars().count();
            if end == 0 {
                let shade = muted;
                text(p, measure, &mut placeholder.chars(), left, baseline, shade);
            }
            let band = (r.y + inset.1, (r.height - 2.0 * inset.1).max(0.0), baseline);
            let caret = editing.map(|e| e.caret);
            line_of(
                p,
                measure,
                (shown, end),
                band,
                scroll,
                selected(editing),
                caret,
                ink,
            );
        }
        Control::Check { checked, .. } => {
            let inset = 3.0;
            if checked {
                let mark = frame.rect(
                    r.x + inset,
                    r.y + inset,
                    (r.width - 2.0 * inset).max(0.0),
                    (r.height - 2.0 * inset).max(0.0),
                );
                if let Some(mark) = mark {
                    p.fill(mark, ink, clip);
                }
            }
        }
        Control::Button { label } => {
            // Its width measured, a glyph's work a scalar.
            let scalars = label.chars().take(controls::MAX_LABEL).count();
            if !p.work(scalars) {
                return;
            }
            let width = crate::page::px(controls::width(measure, style, label.chars()));
            let x = r.x + ((r.width - width) / 2.0).max(inset.0);
            text(p, measure, &mut label.chars(), x, baseline, ink);
        }
        // Its button's label, a rule, then the files chosen, else
        // `NO_FILE` in the placeholder's grey.
        Control::File => {
            let label = controls::CHOOSE_FILE;
            if !p.work(label.chars().count()) {
                return;
            }
            text(p, measure, &mut label.chars(), left, baseline, ink);
            let width = crate::page::px(controls::width(measure, style, label.chars()));
            let rule_x = left + width + f64::from(BUTTON_PADDING.0);
            // The rule down the text's band, within the padding as the
            // text is.
            if let (Some(rule), Some(inside)) = (frame.rect(rule_x, r.y, 1.0, r.height), inside) {
                let colour = border;
                p.fill(rule, colour, inside);
            }
            let choice = state.and_then(|s| controls::file_choice(s, r.node));
            let mut digits = [0u8; 32];
            let shown = controls::file_shown(choice, &mut digits);
            // The files counted, and the scalars shown, a work each.
            let counted = choice.map_or(0, |c| c.count);
            if !p.work(counted + shown.chars().take(controls::MAX_LABEL).count()) {
                return;
            }
            let ink = if choice.is_some() { ink } else { muted };
            let x = rule_x + 1.0 + f64::from(BUTTON_PADDING.0);
            let mut scalars = shown.chars().take(controls::MAX_LABEL);
            text(p, measure, &mut scalars, x, baseline, ink);
        }
        Control::Select { chosen } => {
            if let Some(option) = chosen {
                let mut label = controls::label(document, option);
                text(p, measure, &mut label, left, baseline, ink);
            }
            // A small arrow, pointing down, in the room kept for it,
            // within the frame.
            let Some(within) = frame
                .rect(
                    r.x + f64::from(EDGE),
                    r.y + f64::from(EDGE),
                    (r.width - 2.0 * f64::from(EDGE)).max(0.0),
                    (r.height - 2.0 * f64::from(EDGE)).max(0.0),
                )
                .and_then(|within| within.intersection(clip))
            else {
                return;
            };
            let tip_x = r.x + r.width - inset.0 - f64::from(ARROW) / 2.0;
            let middle = r.y + r.height / 2.0;
            for step in 0..4 {
                let half = 3.5 - f64::from(step);
                let row = frame.rect(
                    tip_x - half,
                    middle - 2.0 + f64::from(step),
                    2.0 * half,
                    1.0,
                );
                if let Some(row) = row {
                    p.fill(row, ink, within);
                }
            }
        }
        Control::Area {
            text: written,
            placeholder,
            wrap,
            ..
        } => {
            let Some(inside) = inside else {
                return;
            };
            // As the person typed it, else as its markup gives it; edited
            // only while focused.
            let written = state.and_then(|s| s.typed(r.node)).unwrap_or(written);
            let editing = state.and_then(|s| s.editing(r.node)).filter(|_| focused);
            let at_line = |k: usize| r.y + inset.1 + k as f64 * line_height;
            let baseline_of = |k: usize| frame.y(at_line(k) + crate::page::px(line.baseline));
            let bottom = inside.y + i64::from(inside.height);
            let room = ((r.width - 2.0 * inset.0).max(0.0) * f64::from(UNIT)) as u32;
            let wrapped = wrap.then_some(room);
            // The rows of `walk` from row `first`, as many as the box
            // shows, those above the clip passed by; each row's walk
            // charged as it is made. Edited, each row's part of the
            // selection and the caret on the row that holds it.
            let rows_of = |p: &mut Painter,
                           measure: &mut Measure,
                           mut walk: controls::AreaRows<'_>,
                           (first, scroll): (usize, u32),
                           edit: Option<(Option<(usize, usize)>, usize)>,
                           ink| {
                while let Some(row) = walk.next(measure, style) {
                    let shown = row.shown();
                    if !p.work(shown.scan().max(1)) {
                        return;
                    }
                    let Some(k) = walk.index.checked_sub(first) else {
                        continue;
                    };
                    if frame.y(at_line(k)) >= bottom {
                        return;
                    }
                    if frame.y(at_line(k + 1)) <= inside.y {
                        continue;
                    }
                    let end = row.start + row.count;
                    let (part, caret) = match edit {
                        Some((selection, caret)) => (
                            selection
                                .filter(|&(from, to)| from < end && to > row.start)
                                .map(|(from, to)| {
                                    (from.max(row.start) - row.start, to.min(end) - row.start)
                                }),
                            Some(caret).filter(|&c| row.holds(c)).map(|c| c - row.start),
                        ),
                        None => (None, None),
                    };
                    let band = (at_line(k), line_height, baseline_of(k));
                    let shown = (shown, row.count);
                    if !line_of(p, measure, shown, band, scroll, part, caret, ink) {
                        return;
                    }
                }
            };
            let shade = muted;
            let Some(e) = editing else {
                // Unedited, its markup's rows from the top, each line
                // bounded alone; its placeholder's if it has no text.
                let (lines, ink) = if written.is_empty() {
                    (placeholder, shade)
                } else {
                    (written, ink)
                };
                let walk = controls::AreaRows::markup(lines, wrapped);
                rows_of(p, measure, walk, (0, 0), None, ink);
                return;
            };
            // Edited, the rows of the lines its editor holds
            // (`area_lines`), from the row that keeps the caret in sight,
            // scrolled across as the caret's line when not wrapped (the
            // view's walk charged first); its placeholder's above them
            // while it has no text.
            let (rows, _) = controls::area_rows(r.height, line.height);
            if !p.work(written.len().min(controls::MAX_AREA_SCAN)) {
                return;
            }
            let view = controls::area_view(measure, style, written, e.caret, (rows, room), wrap);
            if written.is_empty() {
                let walk = controls::AreaRows::markup(placeholder, wrapped);
                rows_of(p, measure, walk, (0, 0), None, shade);
            }
            let walk = controls::AreaRows::edited(written, wrapped);
            rows_of(
                p,
                measure,
                walk,
                view,
                Some((selected(editing), e.caret)),
                ink,
            );
        }
    }
}

/// Can a text-only publication retain the pane's pixels? The caller
/// checks window state and marks. Inspect the same ink spans as paint,
/// with a smaller work bound since falling back only requests a frame.
pub fn same_text_in_frame(old: &Laid, new: &Laid, frame: &Frame) -> bool {
    if old.box_scrolling()
        || new.box_scrolling()
        || !core::ptr::eq(&old.layout, &new.layout)
        || core::ptr::eq(old.tree().document(), new.tree().document())
        || !new.can_refresh_text()
        || new.can_refresh_controls()
        || !new.focusables().is_empty()
        || new.layer_count() > 64
        || new.lines().len() > 65536
    {
        return false;
    }
    let mut remaining = 65536usize;
    let mut visits = 4096usize;
    for layer in 0..new.layer_count() {
        let pinned = new.layer_pinned(layer).then(|| frame.pinned());
        let frame = pinned.as_ref().unwrap_or(frame);
        let scale = frame.density();
        let start = i128::from(frame.pane.y) - i128::from(frame.y);
        let top = start as f64 / scale;
        let bottom = (start + i128::from(frame.pane.height)) as f64 / scale;
        let run = new.layer_lines(layer);
        for (chunk, span) in run.meeting(top, bottom) {
            for index in run.entries(chunk) {
                let Some(line) = new.lines().get(index) else {
                    return false;
                };
                if visits == 0 {
                    return false;
                }
                visits -= 1;
                if !span.reaches(line.y, line.y + line.height, top, bottom) {
                    continue;
                }
                for f in line.fragments.iter() {
                    if visits == 0 || f.range.len() > remaining {
                        return false;
                    }
                    visits -= 1;
                    remaining -= f.range.len();
                    let Some(before) = old.styled().styled().fragment_text(f) else {
                        return false;
                    };
                    if new.styled().styled().fragment_text(f) != Some(before) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Paints `laid` into `frame`'s pane within `damage`.
pub fn paint(
    laid: &Laid,
    measure: &mut Measure,
    frame: &Frame,
    damage: Rect,
    marks: &Marks,
    scratch: &mut Scratch,
    sink: &mut dyn FnMut(Draw),
) -> Painted {
    paint_described(laid, measure, frame, damage, marks, scratch, sink, None)
}

/// A visible prose character and a point in its advance, in window pixels.
pub struct PageChar {
    pub at: (i64, i64),
    pub scalar: char,
    pub link: Option<NodeId>,
}

struct Reading<'a> {
    frame: Frame,
    report: Option<&'a mut dyn FnMut(PageChar) -> bool>,
    layer: usize,
    scroll: (f64, f64),
    work: usize,
}

impl Reading<'_> {
    fn glyph(&mut self, laid: &Laid, (x, y): (f64, f64), glyph: PageChar) {
        // A coverage test can visit the whole box index.
        if laid.layer_count() > 1 {
            let Some(left) = self
                .work
                .checked_sub(laid.painted().len().saturating_add(1))
            else {
                self.report = None;
                return;
            };
            self.work = left;
            let (sx, sy) = if laid.layer_pinned(self.layer) {
                self.scroll
            } else {
                (0., 0.)
            };
            if laid.reading_layer(x + sx, y + sy, self.scroll) > self.layer {
                return;
            }
        }
        if laid.box_scrolling() {
            let Some(covered) = laid.thumb_over(
                &self.frame,
                glyph.at.0,
                glyph.at.1,
                Some(self.layer),
                &mut self.work,
            ) else {
                self.report = None;
                return;
            };
            if covered {
                return;
            }
        }
        if self.report.as_mut().is_some_and(|report| !report(glyph)) {
            self.report = None;
        }
    }
}

/// Report clipped prose in layout order before glyph batching. The reader
/// stops on false. Discard the description if the paint was cut.
#[allow(clippy::too_many_arguments)]
pub fn paint_described(
    laid: &Laid,
    measure: &mut Measure,
    frame: &Frame,
    damage: Rect,
    marks: &Marks,
    scratch: &mut Scratch,
    sink: &mut dyn FnMut(Draw),
    report: Option<&mut dyn FnMut(PageChar) -> bool>,
) -> Painted {
    let observing = report.is_some();
    let mut reading = Reading {
        frame: *frame,
        report,
        layer: 0,
        scroll: frame.scroll(),
        work: MAX_PAINT_WORK,
    };
    measure.follow(laid);
    let Some(damage) = damage.intersection(frame.pane) else {
        return Painted::default();
    };
    let styled = laid.styled();
    if let Some(glyphs) = scratch.glyphs.as_mut() {
        glyphs.clear();
    }
    let mut p = Painter::new(
        sink,
        frame,
        damage,
        styled.coloured,
        scratch.glyphs.as_mut(),
    );
    let (canvas, made) = canvas(laid, frame.density());
    // Making the canvas's gradients costs their stops.
    p.work(made);
    let mut grounds = Chain::new(Ground::of(canvas));
    let mut tints = Chain::new(Tint::CLEAR);
    let shown_canvas = p.colour(canvas);
    p.fill(frame.pane, shown_canvas, frame.pane);
    // The gradients and background pictures of the box whose background
    // is the canvas's, which draws none of it itself, over the canvas
    // colour: the gradients in its padding box, the pictures over the
    // whole pane.
    if let Some(at) = laid.canvas() {
        let box_of = laid
            .geometry(at)
            .and_then(|g| Some((g, laid.styled().style(g.style)?)));
        if let Some((g, style)) = box_of {
            if let Some(ComputedValue::Images(images)) = style
                .get(Property::BackgroundImage)
                .filter(|v| matches!(v, ComputedValue::Images(images) if gradient::any(images)))
            {
                paint_images(
                    &mut p,
                    &mut grounds,
                    laid,
                    frame,
                    at,
                    g,
                    style,
                    images,
                    canvas,
                    frame.pane,
                );
            }
        }
        paint_tiles(&mut p, laid, frame, at, frame.pane, None);
    }
    let scale = frame.density();
    // Each paint layer whole, lowest first: its boxes in tree order,
    // floats and what lies in them after the rest, then its lines' content
    // and its markers, its glyphs drawn before the next layer's fills. Only
    // what meets the damage is visited: what a chunk holds beside it is
    // passed by as work.
    let markers = &laid.layout.markers;
    let lines = laid.lines();
    'layers: for layer in 0..laid.layer_count() {
        reading.layer = layer;
        // A fixed box's layer is drawn where the page lies unscrolled.
        let pinned = laid.layer_pinned(layer).then(|| frame.pinned());
        let frame = pinned.as_ref().unwrap_or(frame);
        let top = (damage.y - frame.y) as f64 / scale;
        let bottom = (damage.y + i64::from(damage.height) - frame.y) as f64 / scale;
        let boxes = laid.layer_boxes(layer);
        for (chunk, span) in boxes.meeting(top, bottom) {
            for at in boxes.entries(chunk) {
                let at = u32::try_from(at).unwrap_or(u32::MAX);
                // A box's shadows reach past it at most as far as its
                // chunk's.
                let g = laid.geometry(at).filter(|_| !laid.faded(at));
                let shifted = laid.border_frame(at, frame);
                let dy = frame.y.saturating_sub(shifted.y) as f64 / scale;
                let frame = &shifted;
                let meets = g.is_some_and(|g| {
                    span.reaches(
                        g.border.y,
                        g.border.y + g.border.height,
                        top + dy,
                        bottom + dy,
                    )
                });
                if !p.pass(meets) {
                    break 'layers;
                }
                if let Some(g) = g.filter(|_| meets) {
                    paint_box(
                        &mut p,
                        &mut grounds,
                        laid,
                        measure,
                        frame,
                        at,
                        g,
                        canvas,
                        marks,
                    );
                }
            }
        }
        // Each line's content.
        let run = laid.layer_lines(layer);
        for (chunk, span) in run.meeting(top, bottom) {
            for at in run.entries(chunk) {
                let Some(line) = lines.get(at) else {
                    continue;
                };
                // A line's ink reaches past its box at most as far as its
                // chunk's.
                let block = laid.line_geometry(line);
                let shifted = laid.moved_frame(block, frame);
                let dy = frame.y.saturating_sub(shifted.y) as f64 / scale;
                let frame = &shifted;
                let meets = span.reaches(line.y, line.y + line.height, top + dy, bottom + dy);
                if !p.pass(meets) {
                    break 'layers;
                }
                if !meets {
                    continue;
                }
                if block.is_some_and(|at| laid.faded(at)) {
                    continue;
                }
                let Some(clip) = frame.clip(laid.line_clip(line)) else {
                    continue;
                };
                let Some(ground) = ground_of(&mut p, &mut grounds, laid, block, canvas) else {
                    break 'layers;
                };
                let marker = ellipsis(&mut p, laid, block, line, measure);
                let edge = marker.map(|(_, x)| frame.x(x));
                let mut content = clip;
                if let Some(right) = edge {
                    content.width = content.width.min(
                        u32::try_from(right.saturating_sub(clip.x).max(0)).unwrap_or(u32::MAX),
                    );
                }
                // At most MAX_STACKED glyphs at a pen, across the fragments
                // td-layout splits a run into.
                let mut stack = Stack::NEW;
                paint_inlines(&mut p, laid, line, frame, content, ground, &mut tints);
                for (index, f) in line.fragments.iter().enumerate() {
                    if p.cut {
                        break 'layers;
                    }
                    paint_text(
                        &mut p,
                        laid,
                        measure,
                        frame,
                        line,
                        index,
                        f,
                        content,
                        edge,
                        ground,
                        marks,
                        &mut tints,
                        &mut stack,
                        &mut reading,
                    );
                }
                paint_replaced(&mut p, laid, measure, frame, line, content, ground, marks);
                if let Some((style, x)) = marker {
                    if let Some(color) = ground.shown(style.color()) {
                        let font = measure.font(style);
                        let ink = p.colour(color);
                        let bg = p.colour(ground.screen());
                        paint_run(
                            &mut p,
                            measure,
                            frame,
                            font,
                            core::iter::once('…'),
                            x,
                            frame.y(line.y + line.baseline),
                            ink,
                            bg,
                            clip,
                        );
                    }
                }
            }
        }
        // List markers, in their items' style.
        let run = laid.layer_markers(layer);
        for (chunk, span) in run.meeting(top, bottom) {
            for at in run.entries(chunk) {
                let Some(marker) = markers.get(at) else {
                    continue;
                };
                let (box_top, box_bottom) = marker_box(marker);
                let item = laid.geometry_of(marker.item);
                let shifted = match item {
                    Some(at) if !marker.inside => laid.border_frame(at, frame),
                    _ => laid.moved_frame(item, frame),
                };
                let dy = frame.y.saturating_sub(shifted.y) as f64 / scale;
                let frame = &shifted;
                let meets = span.reaches(box_top, box_bottom, top + dy, bottom + dy);
                if !p.pass(meets) {
                    break 'layers;
                }
                if !meets {
                    continue;
                }
                let Some(style) = styled.style(marker.style) else {
                    continue;
                };
                if hidden(style) || item.is_some_and(|at| laid.faded(at)) {
                    continue;
                }
                let clip = item.map_or(Some(frame.pane), |at| {
                    frame.clip(if marker.inside {
                        laid.clip(at)
                    } else {
                        laid.outer_clip(at)
                    })
                });
                let Some(clip) = clip else {
                    continue;
                };
                let Some(ground) = ground_of(&mut p, &mut grounds, laid, item, canvas) else {
                    break 'layers;
                };
                let Some(ink) = ground.shown(style.color()) else {
                    continue;
                };
                let font = measure.font(style);
                let text = marker.text();
                let ink = p.colour(ink);
                let ground = p.colour(ground.screen());
                paint_run(
                    &mut p,
                    measure,
                    frame,
                    font,
                    text.as_str().chars(),
                    marker.x,
                    frame.y(marker.baseline),
                    ink,
                    ground,
                    clip,
                );
            }
        }
        // Overlay the thumbs on this layer's content.
        p.flush();
        if let Some(thumbs) = laid.layer_thumbs(layer) {
            for (chunk, _) in thumbs.meeting(top, bottom) {
                for at in thumbs.entries(chunk).filter_map(|i| u32::try_from(i).ok()) {
                    if !p.work(1) {
                        break 'layers;
                    }
                    for thumb in laid.thumbs(at, frame).into_iter().flatten() {
                        p.fill(thumb, SELECTED, frame.pane);
                    }
                }
            }
        }
    }
    let mut painted = p.finish();
    painted.description_cut = observing && reading.report.is_none();
    painted
}

pub fn reserve(scratch: &mut Scratch, memory: &Budget) -> Result<(), BudgetError> {
    if scratch.glyphs.is_none() {
        scratch.glyphs = Some(td_alloc::BudgetVec::with_capacity(memory, MAX_UNORDERED)?);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use crate::page::tests::{laid, WANT};
    use crate::pipeline::tests::measure;
    use td_font::prose::TextFamily;

    fn frame() -> Frame {
        Frame {
            pane: Rect {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
            x: 0,
            y: 0,
            scale: 1,
            zoom: Default::default(),
            fixed: (0, 0),
        }
    }

    fn draws(markup: &str, marks: Marks) -> (Vec<Draw>, Painted) {
        draws_in(markup, marks, true)
    }

    /// White space is drawn as a space at its pen, a preserved tab and a
    /// no-break space among it, so td-ui's seam reads words apart; a
    /// space inks nothing and is charged no pixels.
    #[test]
    fn white_space_is_drawn_as_spaces_charged_nothing() {
        let (spaced, with) = draws("<pre style=margin:0>a\tb c\u{a0}d</pre>", Marks::default());
        let text = glyphs(&spaced);
        assert_eq!(text.replace(' ', ""), "abcd");
        assert_eq!(text.matches(' ').count(), 3, "{text:?}");
        let (_, without) = draws("<pre style=margin:0>abcd</pre>", Marks::default());
        // The canvas and the four letters alike.
        assert_eq!(with.pixels, without.pixels);
    }

    /// `draws`, the glyphs in order only when `ordered`.
    fn draws_in(markup: &str, marks: Marks, ordered: bool) -> (Vec<Draw>, Painted) {
        let laid = laid(markup);
        let memory = Budget::new(64 << 20).unwrap();
        let mut scratch = if ordered {
            Scratch::new(&memory)
        } else {
            Scratch::new_empty()
        };
        let mut out = Vec::new();
        let painted = paint(
            &laid,
            &mut measure(WANT),
            &frame(),
            frame().pane,
            &marks,
            &mut scratch,
            &mut |d| out.push(d),
        );
        (out, painted)
    }

    fn glyphs(draws: &[Draw]) -> String {
        draws
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { scalar, .. } => Some(scalar),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn line_breaks_paint_only_a_used_soft_hyphen() {
        let text = |width| {
            glyphs(
                &draws(
                    &format!("<div style='width:{width}px'>ab\u{ad}cde</div>"),
                    Marks::default(),
                )
                .0,
            )
        };
        assert_eq!(text(32), "ab-cde");
        assert_eq!(text(100), "abcde");
        assert_eq!(
            glyphs(&draws("ab\u{200b}c\u{2060}d", Marks::default()).0),
            "abcd"
        );
    }

    #[test]
    fn inline_edges_do_not_cover_an_atomic_box() {
        let (out,_)=draws("<body style='margin:20px'><span style='background:#ddbb22;border:1px solid'><i style='display:inline-block;background:#123456;border:2px solid #334455;width:60px'>hi</i></span>",Marks::default());
        assert!(
            fills(&out)
                .iter()
                .any(|(r, c)| *c == 0x123456 && pixel(&out, r.x + 10, r.y + 5) == Some(0x123456)),
            "{:?}",
            fills(&out)
        );
    }

    #[test]
    fn inline_edges_overline_follows_shifted_baselines() {
        let (out,_)=draws("<body style='margin:20px'><span style='text-decoration:overline;color:#112233'>x</span><span style='vertical-align:6px;text-decoration:overline;color:#445566'>y</span>",Marks::default());
        let boxes = fills(&out);
        let y = |color| boxes.iter().find(|(_, c)| *c == color).unwrap().0.y;
        assert_eq!(y(0x112233) - y(0x445566), 6);
    }
    #[test]
    fn inline_edges_resume_after_a_block() {
        let (out,_)=draws("<body style='margin:20px'><span style='background:#334455;color:white'>before<div>mid</div>after</span>",Marks::default());
        assert_eq!(
            fills(&out).iter().filter(|(_, c)| *c == 0x334455).count(),
            2
        );
    }

    #[test]
    fn inline_edges_paint_backgrounds_in_nesting_order() {
        let (out,_)=draws("<body style='margin:20px'><span style='background:#334455'><i style='padding:0 8px'>xy</i></span>",Marks::default());
        assert!(fills(&out)
            .iter()
            .any(|(r, c)| *c == 0x334455 && r.width > 16));
        let (out,_)=draws("<body style='margin:20px'>a<span style='vertical-align:super;border:1px solid #445566'><i style='background:#334455'>xy</i></span>",Marks::default());
        let rects = fills(&out);
        let inside = rects.iter().find(|(_, c)| *c == 0x334455).unwrap().0;
        let border = rects
            .iter()
            .find(|(r, c)| *c == 0x445566 && r.width == 1)
            .unwrap()
            .0;
        assert!(
            inside.y > border.y
                && inside.y + (inside.height as i64) < border.y + border.height as i64,
            "{rects:?}"
        );
    }

    #[test]
    fn inline_edges_paint_at_the_reported_shifted_baseline() {
        let (out, _) = draws(
            "<body style=margin:0>x<span style='vertical-align:6px'>y</span>z",
            Marks::default(),
        );
        let top = |c| {
            out.iter()
                .find_map(|d| match d.primitive {
                    Primitive::Glyph { y, scalar, .. } if scalar == c => Some(y),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(top('x'), top('z'));
        assert_eq!(top('x') - top('y'), 6);
    }

    #[test]
    fn inline_edges_paint_open_ends_over_hard_breaks() {
        let (out,_) = draws(
"<body style='margin:20px'><span style='border:2px solid #405060;background:#102030;padding:3px 6px'>aa<br>b</span>",Marks::default());
        let boxes = fills(&out);
        let sides = boxes
            .iter()
            .filter(|(r, c)| *c == 0x405060 && r.width == 2)
            .count();
        assert_eq!(sides, 2, "{boxes:?}");
        assert_eq!(
            boxes
                .iter()
                .filter(|(r, c)| *c == 0x405060 && r.height == 2)
                .count(),
            4,
            "{boxes:?}"
        );
        assert!(boxes.iter().any(|(r, c)| *c == 0x102030 && r.height > 22));
        assert_eq!(glyphs(&out), "aab");
    }

    #[test]
    fn transform_applies_to_generated_text_and_first_ellipsis_glyph() {
        let rendered = |width| {
            let html=format!("<style>div::before{{content:'ß'}}</style><div style='white-space:nowrap;overflow:hidden;text-overflow:ellipsis;width:{width}px;text-transform:uppercase'>iabcde</div>");
            glyphs(&draws_in(&html, Marks::default(), false).0)
        };
        assert_eq!(rendered(240), "SSIABCDE");
        assert!(!rendered(17).contains('…'));
    }

    #[test]
    fn text_overflow_ellipsis_uses_the_rightmost_edge() {
        let html = "<div style='width:120px;white-space:nowrap;overflow:hidden;\
            text-overflow:ellipsis'>abcdefghijklmnopqrst\
            <img width=1 height=1 style='margin-right:-100px'></div>";
        let page = laid(html);
        let line = &page.lines()[0];
        let f = &line.fragments[0];
        assert!(line.width <= 120.0 && f.x + f.width > 120.0, "{line:?}");
        let shown = glyphs(&draws_in(html, Marks::default(), false).0);
        assert!(shown.ends_with('…'), "{shown}");
    }

    #[test]
    fn text_overflow_ellipsis_only_marks_overflowing_clipped_lines() {
        let render = |css: &str, text: &str| {
            draws_in(
                &format!("<div style='white-space:nowrap;width:80px;{css}'>{text}</div>"),
                Marks::default(),
                false,
            )
            .0
        };
        let long = "abcdefghijklmnopqrstuvwxyz";
        for overflow in ["hidden", "clip", "auto"] {
            let out = render(&format!("overflow:{overflow};text-overflow:ellipsis"), long);
            let shown = glyphs(&out);
            assert!(
                shown.starts_with('a') && shown.ends_with('…'),
                "{overflow} {shown}"
            );
            assert_eq!(shown.matches('…').count(), 1);
            assert!(shown.len() < long.len());
            let end = out
                .iter()
                .find_map(|d| match d.primitive {
                    Primitive::Glyph {
                        scalar: '…', x, ..
                    } => Some(x),
                    _ => None,
                })
                .unwrap();
            for draw in &out {
                if let Primitive::Glyph { scalar, x, .. } = draw.primitive {
                    if scalar != '…' {
                        assert!(x < end);
                        assert!(draw.clip.x + i64::from(draw.clip.width) <= end)
                    }
                }
            }
        }
        for css in [
            "overflow:hidden",
            "overflow:visible;text-overflow:ellipsis",
            "overflow:hidden;text-overflow:clip",
        ] {
            assert!(!glyphs(&render(css, long)).contains('…'));
        }
        let css = "overflow:hidden;text-overflow:ellipsis";
        assert_eq!(glyphs(&render(css, "ok")), "ok");
        let split = glyphs(&render(css, "ok<br>abcdefghijklmnop<br>end"));
        assert_eq!(split.matches('…').count(), 1);
        assert!(split.ends_with("…end"), "{split}");
    }

    #[test]
    fn text_overflow_ellipsis_preserves_the_laid_source() {
        let html = "<p style='margin:0;white-space:nowrap;overflow:hidden;\
            width:80px;text-overflow:ellipsis'>abc<span>defghijklmnop</span></p>";
        let page = laid(html);
        let source = page
            .lines()
            .iter()
            .flat_map(|l| l.fragments.iter())
            .map(|f| text::fragment_text(&page, f))
            .collect::<String>();
        assert_eq!(source, "abcdefghijklmnop");
        let shown = glyphs(&draws_in(html, Marks::default(), false).0);
        assert!(shown.ends_with('…'), "{shown}");
    }

    #[test]
    fn the_canvas_boxes_and_glyphs_are_drawn_glyphs_after_fills() {
        let (out, painted) = draws(
            "<body style='background:#102030;margin:0'><p style='border:2px solid #405060'>hi",
            Marks::default(),
        );
        assert_eq!(painted.drawn, out.len());
        assert!(!painted.cut);
        match out[0].primitive {
            Primitive::Fill { color, .. } => assert_eq!(color, 0x102030),
            _ => panic!("the canvas first"),
        }
        assert!(out.iter().any(|d| matches!(
            d.primitive,
            Primitive::Fill {
                color: 0x405060,
                ..
            }
        )));
        assert_eq!(glyphs(&out), "hi");
        let first_glyph = out
            .iter()
            .position(|d| matches!(d.primitive, Primitive::Glyph { .. }))
            .unwrap();
        assert!(out[first_glyph..]
            .iter()
            .all(|d| matches!(d.primitive, Primitive::Glyph { .. })));
    }

    #[test]
    fn colours_on_the_palette_keys_move_off_them_once_a_page_sets_colours() {
        let ink = td_draw::palette::INK;
        let (plain, _) = draws("<p>x", Marks::default());
        assert!(plain
            .iter()
            .any(|d| matches!(d.primitive, Primitive::Glyph { style, .. } if style.ink == ink)));
        let (styled, _) = draws("<p style=color:#48453f>x", Marks::default());
        assert!(styled.iter().any(
            |d| matches!(d.primitive, Primitive::Glyph { style, .. } if style.ink == ink ^ 1)
        ));
        assert!(matches!(styled[0].primitive, Primitive::Fill { color, .. } if color == PAPER ^ 1));
    }

    #[test]
    fn hidden_text_and_transparent_ink_draw_nothing_and_alpha_blends() {
        let (out, _) = draws(
            "<p style=visibility:hidden>gone<p style='color:rgba(0,0,0,0)'>clear",
            Marks::default(),
        );
        assert_eq!(glyphs(&out), "");
        assert_eq!(
            blend(
                td_css::values::Color {
                    red: 255,
                    green: 255,
                    blue: 255,
                    alpha: 128
                },
                0
            ),
            Some(0x808080)
        );
    }

    /// A `::before` or `::after`'s text is painted in its own colour over
    /// its own inline background and with its own decorations; selecting
    /// the whole page does not mark it, as it holds no place.
    #[test]
    fn generated_text_is_painted_in_its_own_style_and_never_selected() {
        let markup = "<style>p::before{content:'gen';color:#102030;background:#405060;\
                      text-decoration:underline}p::after{content:'!'}</style>\
                      <p style=margin:0>ab";
        let (out, _) = draws(markup, Marks::default());
        assert_eq!(glyphs(&out), "genab!");
        let ink = |out: &[Draw], c: char| {
            out.iter()
                .find_map(|d| match d.primitive {
                    Primitive::Glyph { scalar, style, .. } if scalar == c => Some(style.ink),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(ink(&out, 'g'), 0x102030);
        assert_ne!(ink(&out, 'a'), 0x102030);
        let page = laid(markup);
        let width = page.lines()[0].fragments[0].width.round() as u32;
        let fills = fills(&out);
        // Its background under its three letters, and its underline.
        assert!(fills
            .iter()
            .any(|(r, c)| *c == 0x405060 && r.width == width));
        assert!(fills
            .iter()
            .any(|(r, c)| *c == 0x102030 && r.width == width && r.height == 1));
        let (start, end) = text::page_bounds(&page);
        let (selected, _) = draws(
            markup,
            Marks {
                selection: Some((start, end)),
                ..Marks::default()
            },
        );
        assert_eq!(ink(&selected, 'a'), PAPER);
        assert_eq!(ink(&selected, 'g'), 0x102030);
        assert_ne!(ink(&selected, '!'), PAPER);
        // Not where the selection runs across its element either; but a
        // focused link marks its generated text with the rest of it.
        let across = "<style>p+p::before{content:'gen';color:#102030}</style>\
                      <p style=margin:0>ab<p style=margin:0>cd<a href=/x>ef</a>";
        let page = laid(across);
        let (start, end) = text::page_bounds(&page);
        let (selected, _) = draws(
            across,
            Marks {
                selection: Some((start, end)),
                ..Marks::default()
            },
        );
        assert_eq!(ink(&selected, 'c'), PAPER);
        assert_eq!(ink(&selected, 'g'), 0x102030);
        let link = "<style>a::before{content:'gen';color:#102030}</style><a href=/x>ef</a>";
        let page = laid(link);
        let (focused, _) = draws(
            link,
            Marks {
                link: Some(page.links()[0].0),
                ..Marks::default()
            },
        );
        assert_eq!(ink(&focused, 'g'), PAPER);
        assert_eq!(ink(&focused, 'e'), PAPER);
    }

    /// A block pseudo-element's box lies in its element's: its element's
    /// `overflow` clips it, and an `::after`'s is painted after the
    /// element's children, a `::before`'s before them.
    #[test]
    fn a_block_pseudo_elements_box_lies_in_its_elements() {
        let markup = "<style>#d::before{content:'';display:block;height:100px;\
                      background:#405060}#e::after{content:'';display:block;height:10px;\
                      background:#708090}#e::before{content:'';display:block;height:10px;\
                      background:#506070}</style><body style=margin:0>\
                      <div id=d style=overflow:hidden;height:20px>x</div>\
                      <div id=e><p style=margin:0;background:#102030>y</p></div>";
        let (out, _) = draws(markup, Marks::default());
        let fills = fills(&out);
        let clip = fills.iter().find(|(_, c)| *c == 0x405060).unwrap().0;
        assert!(clip.height <= 20, "{clip:?}");
        let at = |c: u32| fills.iter().position(|(_, x)| *x == c).unwrap();
        assert!(at(0x506070) < at(0x102030));
        assert!(at(0x102030) < at(0x708090));
    }

    /// A line a pseudo-element's own box lays is drawn in that box's clip
    /// and over its ground: an inline element's inline-block `::before`
    /// within an `overflow: hidden` block is clipped by it, a badge
    /// `::after`'s text stands on its own background, and a block
    /// `::before` with `overflow: hidden` clips its own text.
    #[test]
    fn a_pseudo_elements_lines_take_its_own_boxs_clip_and_ground() {
        let glyphs_of = |out: &[Draw], c: char| -> Vec<(Rect, u32)> {
            out.iter()
                .filter_map(|d| match d.primitive {
                    Primitive::Glyph { scalar, style, .. } if scalar == c => {
                        Some((d.clip, style.background))
                    }
                    _ => None,
                })
                .collect()
        };
        let (out, _) = draws(
            "<style>i::before{content:'WWWWWWWWWW';display:inline-block;\
             white-space:nowrap}</style><body style=margin:0>\
             <div style=overflow:hidden;width:30px;height:200px><i>x</i></div>",
            Marks::default(),
        );
        let w = glyphs_of(&out, 'W');
        assert!(!w.is_empty() && w.iter().all(|(clip, _)| clip.x + clip.width as i64 <= 30));
        let (out, _) = draws(
            "<style>span::after{content:'b';display:inline-block;background:#cc0000;\
             color:#ffffff}</style><p>a<span>c</span>",
            Marks::default(),
        );
        let (b, c) = (glyphs_of(&out, 'b'), glyphs_of(&out, 'c'));
        assert!(!b.is_empty() && b.iter().all(|&(_, ground)| ground == 0xcc0000));
        assert!(!c.is_empty() && c.iter().all(|&(_, ground)| ground != 0xcc0000));
        let (out, _) = draws(
            "<style>p::before{content:'WWWWWWWWWW';display:block;overflow:hidden;\
             width:20px;white-space:nowrap}</style><body style=margin:0><p>x",
            Marks::default(),
        );
        let w = glyphs_of(&out, 'W');
        assert!(!w.is_empty() && w.iter().all(|(clip, _)| clip.x + clip.width as i64 <= 20));
    }

    #[test]
    fn unselectable_text_keeps_its_ink_in_a_selected_range() {
        let markup = "<p>a<i style='user-select:none;color:#102030'>b</i>c";
        let bounds = text::page_bounds(&laid(markup));
        let (out, _) = draws(
            markup,
            Marks {
                selection: Some(bounds),
                ..Marks::default()
            },
        );
        assert!(out.iter().any(
            |d| matches!(d.primitive,Primitive::Glyph{scalar:'b',style,..} if style.ink==0x102030)
        ));
        assert!(out.iter().any(
            |d| matches!(d.primitive,Primitive::Glyph{scalar:'c',style,..} if style.ink==PAPER)
        ));
    }

    #[test]
    fn a_selection_is_drawn_selected_in_paper_ink() {
        let laid = laid("<p>abc");
        let (start, end) = text::page_bounds(&laid);
        let (out, _) = draws(
            "<p>abc",
            Marks {
                selection: Some((start, end)),
                ..Marks::default()
            },
        );
        assert!(out.iter().any(|d| matches!(
            d.primitive,
            Primitive::Fill {
                color: SELECTED,
                ..
            }
        )));
        assert!(out
            .iter()
            .all(|d| !matches!(d.primitive, Primitive::Glyph { style, .. } if style.ink != PAPER)));
    }

    fn fills(draws: &[Draw]) -> Vec<(Rect, u32)> {
        draws
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Fill { color, .. } => Some((d.clip, color)),
                _ => None,
            })
            .collect()
    }

    /// A painter over a 400x300 pane into `out`.
    fn painter<'s>(out: &'s mut dyn FnMut(Draw)) -> Painter<'s, 'static> {
        Painter::new(out, &frame(), frame().pane, false, None)
    }

    fn dot(x: i64, y: i64) -> Rect {
        Rect {
            x,
            y,
            width: 1,
            height: 1,
        }
    }

    fn font_style() -> GlyphStyle {
        let laid = laid("<p>x");
        let style = laid
            .styled()
            .style(laid.lines()[0].fragments[0].style)
            .unwrap();
        measure(WANT).font(style).glyph(0, PAPER)
    }

    #[test]
    fn every_page_family_has_its_own_glyph_order() {
        let memory = Budget::new(16 << 20).unwrap();
        let mut scratch = Scratch::new(&memory);
        let mut out = Vec::new();
        let mut sink = |d| out.push(d);
        let mut p = Painter::new(
            &mut sink,
            &frame(),
            frame().pane,
            false,
            scratch.glyphs.as_mut(),
        );
        let mut style = font_style();
        for (id, scalar) in [(255, 'a'), (254, 'b'), (255, 'c')] {
            style.family = TextFamily::Page(id);
            p.glyph(0, 0, scalar, style, frame().pane);
        }
        p.finish();
        assert_eq!(glyphs(&out), "bac");
    }

    #[test]
    fn glyphs_are_drawn_by_family_then_size_then_the_order_they_came_in() {
        let (out, _) = draws(
            "<p style=margin:0>a<span style=font-size:30px>b</span>\
             <span style=font-family:monospace>c</span>d\
             <span style=font-family:serif>e</span><span style=font-size:30px>f</span>",
            Marks::default(),
        );
        // Sans at its size (a, d), Sans at 30px (b, f), Serif, Mono.
        assert_eq!(glyphs(&out), "adbfec");
        let families: Vec<TextFamily> = out
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { style, .. } => Some(style.family),
                _ => None,
            })
            .collect();
        assert_eq!(
            families,
            [
                TextFamily::Sans,
                TextFamily::Sans,
                TextFamily::Sans,
                TextFamily::Sans,
                TextFamily::Serif,
                TextFamily::Mono
            ]
        );
    }

    #[test]
    fn without_the_scratch_glyphs_are_drawn_as_they_come_after_the_fills_before_them() {
        let laid =
            laid("<p style='margin:0;background:#102030'>a<span style=font-size:30px>b</span>c");
        let mut out = Vec::new();
        paint(
            &laid,
            &mut measure(WANT),
            &frame(),
            frame().pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |d| out.push(d),
        );
        assert_eq!(glyphs(&out), "abc");
        let first = out
            .iter()
            .position(|d| matches!(d.primitive, Primitive::Glyph { .. }))
            .unwrap();
        assert!(out[..first].iter().any(|d| matches!(
            d.primitive,
            Primitive::Fill {
                color: 0x102030,
                ..
            }
        )));
    }

    #[test]
    fn at_most_max_stacked_glyphs_are_drawn_at_one_pen() {
        let (out, _) = draws(
            &format!("<p style=letter-spacing:-100px>{}", "a".repeat(20)),
            Marks::default(),
        );
        let pens: Vec<i64> = out
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { x, .. } => Some(x),
                _ => None,
            })
            .collect();
        assert_eq!(pens.len(), MAX_STACKED);
        assert!(pens.iter().all(|&x| x == pens[0]));
        // Counted a pen at a time: another pen starts again.
        let mut stack = Stack::NEW;
        assert!((0..MAX_STACKED).all(|_| stack.admits(5)));
        assert!(!stack.admits(5));
        assert!(stack.admits(6));
        assert!(stack.admits(5));
    }

    #[test]
    fn a_run_of_alt_text_stacks_at_most_max_stacked_glyphs_at_one_pen() {
        let mut measure = measure(WANT);
        let laid = laid("<p>x");
        let style = laid
            .styled()
            .style(laid.lines()[0].fragments[0].style)
            .unwrap();
        let font = measure.font(style);
        let mut out = Vec::new();
        let mut sink = |d| out.push(d);
        let mut p = painter(&mut sink);
        // Every scalar advances a cell on the cell grid: a frame of scale
        // zero puts every pen on one pixel.
        let one = Frame {
            scale: 0,
            ..frame()
        };
        paint_run(
            &mut p,
            &mut measure,
            &one,
            font,
            "a".repeat(20).chars(),
            0.0,
            20,
            0,
            PAPER,
            frame().pane,
        );
        // Each scalar measured is work, drawn or not.
        assert_eq!(p.worked, 20);
        p.finish();
        assert_eq!(glyphs(&out), "a".repeat(MAX_STACKED));
    }

    /// An inline-block's placeholder draws no frame: its box draws its
    /// background and its lines its text, after the line holding it.
    #[test]
    fn an_inline_block_draws_its_box_and_lines_not_a_placeholder() {
        let framed = |out: &[Draw]| fills(out).iter().filter(|(_, c)| *c == BORDER).count();
        let (picture, _) = draws(
            "<body style=margin:0><p style=margin:0>ab <img width=10 height=10> ef",
            Marks::default(),
        );
        assert_eq!(framed(&picture), 4);
        let (out, _) = draws(
            "<body style=margin:0><p style=margin:0>ab <span \
             style='display:inline-block;background:#102030;border:2px solid #405060'>cd</span> ef",
            Marks::default(),
        );
        assert_eq!(framed(&out), 0);
        let colours: Vec<u32> = fills(&out).iter().map(|(_, c)| *c).collect();
        assert!(colours.contains(&0x102030), "{colours:x?}");
        assert!(colours.contains(&0x405060), "{colours:x?}");
        assert_eq!(glyphs(&out).replace(' ', ""), "abefcd");
        // Hidden, it draws nothing, its geometry kept.
        let (hidden, _) = draws(
            "<body style=margin:0><p style=margin:0>ab <span \
             style='display:inline-block;background:#102030;visibility:hidden'>cd</span> ef",
            Marks::default(),
        );
        assert!(!fills(&hidden).iter().any(|(_, c)| *c == 0x102030));
        assert_eq!(glyphs(&hidden).replace(' ', ""), "abef");
    }

    /// An inline drawing with no picture, not painted or refused, draws
    /// no frame, as a browser draws nothing for a broken one, while an
    /// `img` not come beside it is framed; in a link chosen, the link's
    /// frame shows it.
    #[test]
    fn a_drawing_with_no_picture_draws_no_frame_but_its_chosen_links() {
        let framed =
            |out: &[Draw], colour: u32| fills(out).iter().filter(|(_, c)| *c == colour).count();
        let markup = "<body style=margin:0><p style=margin:0><img width=10 height=10>\
                      <a href=x><svg width=10 height=10><rect width=10 height=10 /></svg></a>";
        let (out, _) = draws(markup, Marks::default());
        assert_eq!((framed(&out, BORDER), framed(&out, SELECTED)), (4, 0));
        let link = laid(markup)
            .tree()
            .document()
            .nodes()
            .find(|(_, node)| node.element().is_some_and(|e| e.name.as_str() == "a"))
            .unwrap()
            .0;
        let chosen = Marks {
            link: Some(link),
            ..Marks::default()
        };
        let (out, _) = draws(markup, chosen);
        assert_eq!((framed(&out, BORDER), framed(&out, SELECTED)), (4, 4));
    }

    #[test]
    fn a_clear_or_refused_canvas_draws_only_its_chosen_links_frame() {
        let memory = Budget::new(32 << 20).unwrap();
        let markup = "<a href=x><canvas alt=hello style='width:40px;height:20px'></canvas></a>";
        for revision in [0, 1] {
            let doc = td_html::document::parse(markup).unwrap();
            let tree = crate::tree::Tree::from_snapshot(doc, &memory)
                .unwrap()
                .with_canvases(&memory, None, 0, |_| {
                    Some(crate::canvas::Canvas {
                        width: 1,
                        height: 1,
                        revision,
                        rgba: &[0; 4],
                    })
                })
                .unwrap();
            let link = tree
                .document()
                .nodes()
                .find_map(|(id, _)| tree.link(id))
                .unwrap();
            let laid = crate::pipeline::measure_layout(
                &td_alloc::BudgetShared::new(&memory, tree).unwrap(),
                markup.len(),
                None,
                WANT,
                &mut measure(WANT),
                &core::sync::atomic::AtomicBool::new(false),
                &memory,
                || false,
                None,
            )
            .unwrap();
            assert_eq!(laid.short(), usize::from(revision != 0));
            for chosen in [false, true] {
                let marks = Marks {
                    link: chosen.then_some(link),
                    ..Marks::default()
                };
                let mut out = Vec::new();
                paint(
                    &laid,
                    &mut measure(WANT),
                    &frame(),
                    frame().pane,
                    &marks,
                    &mut Scratch::new_empty(),
                    &mut |d| out.push(d),
                );
                let framed = fills(&out).iter().filter(|(_, c)| *c == SELECTED).count();
                assert_eq!(framed, 4 * usize::from(chosen));
                assert!(!fills(&out).iter().any(|(_, c)| *c == BORDER));
                assert!(glyphs(&out).is_empty());
            }
        }
    }

    #[test]
    fn a_spacer_past_the_picture_limit_leaves_its_table_cell_empty() {
        let many = "<img src=s.gif style=display:none>".repeat(crate::inline::MAX_PICTURES);
        let html = format!(
            "<table><tr><td>{many}<img src=s.gif width=40 height=1></td>\
             <td>comment</td></tr></table>"
        );
        let page = laid(&html);
        assert_eq!(page.tree().past().images, 1);
        let (out, _) = draws(&html, Marks::default());
        assert_eq!(glyphs(&out), "comment");
        assert!(out
            .iter()
            .any(|d| matches!(d.primitive, Primitive::Glyph { scalar: 'c', x, .. } if x >= 40)));
        assert!(!fills(&out).iter().any(|&(_, c)| c == BORDER));
    }

    #[test]
    fn a_refused_spacer_leaves_its_indent_empty() {
        for img in [
            "<img src=s.gif width=40 height=1>",
            "<img src=s.gif width=1 height=40 style=display:block>",
        ] {
            let (out, _) = draws(img, Marks::default());
            assert!(!fills(&out).iter().any(|&(_, c)| c == BORDER), "{img}");
        }
        let (out, _) = draws("<img src=x alt=hello width=80 height=30>", Marks::default());
        assert!(fills(&out).iter().any(|&(_, c)| c == BORDER));
        assert_eq!(glyphs(&out), "hello");
    }

    #[test]
    fn a_stretched_transparent_gif_spacer_stays_clear() {
        use td_picture::{decode_inline, Format, Limits};
        const GIF: &[u8] = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff\
            \x21\xf9\x04\x01\0\0\0\0\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x3b";
        let term = Budget::new(16 << 20).unwrap();
        let limits = Limits {
            body: 1024,
            work: 8 << 20,
        };
        let (picture, natural) = decode_inline(Format::Gif, GIF, &term, limits).unwrap();
        assert_eq!(natural, (1, 1));
        let inline = crate::inline::Inline::new(picture, natural, None);
        assert_eq!(inline.picture().bgra[3], 0);
        let (out, rect) = picture_draws_with(
            "<img src=s.gif width=40 height=1>",
            inline,
            &term,
            |fit| {
                assert!(fit.bgra.as_chunks::<4>().0.iter().all(|bgra| bgra[3] == 0));
            },
            |_| {},
        );
        assert_eq!((rect.width, rect.height), (40, 1));
        assert!(!fills(&out).iter().any(|&(_, c)| c == BORDER));
    }

    /// An `img` whose picture is a clear pixel, measured or empty, draws
    /// nothing in its box, as its pixel would: in a link chosen, its
    /// frame shows the link, but no `alt` text, as there is a picture.
    #[test]
    fn a_blank_picture_in_a_chosen_link_draws_its_frame_not_its_alt() {
        use crate::inline::{Blank, Inline, Set, Shown};
        use crate::memory::Resident;
        use crate::page::Want;
        use crate::pipeline::tests::{again_of, made, relaid};
        use crate::pipeline::Rung;
        use td_alloc::{BudgetShared, BudgetVec};
        use td_pixels::Fitted;
        let root = Budget::new(512 << 20).unwrap();
        let made = made(
            "<body style=margin:0><a href=x><img src=/a.svg alt=hello \
             style='width:40px;height:20px'></a>",
            WANT,
            &root,
        )
        .unwrap();
        let node = made.tree.pictures()[0];
        let link = made
            .tree
            .document()
            .nodes()
            .find(|(_, node)| node.element().is_some_and(|e| e.name.as_str() == "a"))
            .unwrap()
            .0;
        let chosen = Marks {
            link: Some(link),
            ..Marks::default()
        };
        let term = Budget::new(16 << 20).unwrap();
        for blank in [None, Some(Blank::Measured), Some(Blank::Empty)] {
            let bgra = vec![0; 4];
            let charge = term.charge(bgra.len()).unwrap();
            let capacity = bgra.capacity();
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra,
            };
            let picture = Resident::new(fitted, charge, capacity).unwrap();
            let inline = Inline::painted(picture, (0.0, 20.0), None).with_blank(blank);
            let mut shown = BudgetVec::new(&term).unwrap();
            shown
                .try_push(Shown::new(node, BudgetShared::new(&term, inline).unwrap()))
                .unwrap();
            let want = Want {
                pictures: 1,
                ..WANT
            };
            let page = relaid(crate::pipeline::Again {
                pictures: Some(Set::new(shown, &term, 32 << 20).unwrap()),
                ..again_of(&made, Rung::Own, None, false, want, &root)
            })
            .unwrap();
            let laid = page.laid.as_ref().unwrap();
            assert_eq!(laid.blank(node), blank);
            assert_eq!(laid.fitted(node).is_some(), blank.is_none());
            let mut out = Vec::new();
            paint(
                laid,
                &mut measure(want),
                &frame(),
                frame().pane,
                &chosen,
                &mut Scratch::new_empty(),
                &mut |d| out.push(d),
            );
            let framed = fills(&out).iter().filter(|(_, c)| *c == SELECTED).count();
            assert_eq!((framed, glyphs(&out)), (4, String::new()), "{blank:?}");
        }
    }

    /// Whether a replaced box is a drawing is read off its node, not
    /// found walking its ancestors each redraw: painting a drawing deep
    /// in its page, its frame left out, walks none.
    #[test]
    fn a_drawings_frame_is_left_out_walking_no_ancestors() {
        let markup = format!(
            "<body style=margin:0>{}<svg width=10 height=10></svg>",
            "<span>".repeat(200)
        );
        let before = crate::tree::tests::ANCESTORS.with(|n| n.get());
        let (out, _) = draws(&markup, Marks::default());
        assert_eq!(fills(&out).iter().filter(|(_, c)| *c == BORDER).count(), 0);
        let walked = crate::tree::tests::ANCESTORS.with(|n| n.get()) - before;
        assert_eq!(walked, 0);
    }

    /// A fragment and a replaced box looked at are work, though wholly
    /// outside the clip.
    #[test]
    fn fragments_and_replaced_boxes_looked_at_are_work() {
        let laid = laid("<p style=margin:0>ab<img width=10 height=10><img width=10 height=10>");
        let line = &laid.lines()[0];
        assert_eq!((line.fragments.len(), line.replaced.len()), (1, 2));
        let far = Frame {
            x: -10_000,
            ..frame()
        };
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let mut tints = Chain::new(Tint::CLEAR);
        let mut measure = measure(WANT);
        let mut stack = Stack::NEW;
        paint_text(
            &mut p,
            &laid,
            &mut measure,
            &far,
            line,
            0,
            &line.fragments[0],
            frame().pane,
            None,
            Ground::of(PAPER),
            &Marks::default(),
            &mut tints,
            &mut stack,
            &mut Reading {
                frame: far,
                report: None,
                layer: 0,
                scroll: far.scroll(),
                work: 0,
            },
        );
        assert_eq!(p.worked, 1);
        paint_replaced(
            &mut p,
            &laid,
            &mut measure,
            &far,
            line,
            frame().pane,
            Ground::of(PAPER),
            &Marks::default(),
        );
        assert_eq!(p.worked, 3);
        assert_eq!(p.taken, 0);
    }

    /// A text control's line whose text follows scalars it drops (here
    /// tabs) charges its scan for each column it walks to past the first,
    /// and its runs stop at the clip's right edge, short of the box's.
    #[test]
    fn a_text_lines_dropped_scalars_and_runs_past_the_clip_are_work() {
        let text = format!("{}{}", "\t".repeat(5_000), "a".repeat(2_000));
        let laid = laid(&format!(
            "<body style=margin:0><textarea style=width:20000px>{text}</textarea>"
        ));
        let line = &laid.lines()[0];
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        paint_replaced(
            &mut p,
            &laid,
            &mut measure(WANT),
            &frame(),
            line,
            frame().pane,
            Ground::of(PAPER),
            &Marks::default(),
        );
        // Its count, then the first run's start (column 0, no walk) and
        // the second's, out of the clip: two scans, a few steps more.
        let scan = text.len();
        assert!(
            p.worked >= 2 * scan && p.worked < 3 * scan,
            "{} for a scan of {scan}",
            p.worked
        );
    }

    #[test]
    fn past_max_paint_draws_a_paint_is_cut_and_draws_nothing_more() {
        let mut count = 0usize;
        let mut sink = |_| count += 1;
        let mut p = painter(&mut sink);
        for n in 0..MAX_PAINT as i64 + 5 {
            p.fill(dot(n % 400, n / 400 % 300), 0x123456, frame().pane);
        }
        assert!(p.cut);
        assert_eq!(p.taken, MAX_PAINT);
        p.glyph(0, 0, 'a', font_style(), frame().pane);
        assert_eq!(p.taken, MAX_PAINT);
        let painted = p.finish();
        assert!(painted.cut);
        assert_eq!(painted.drawn, MAX_PAINT);
        assert_eq!(count, MAX_PAINT);
    }

    /// The glyphs' order's scratch is grown as a paint fills it, to
    /// `MAX_PAINT`, and kept; where it is not grown the glyphs past it are
    /// drawn as they come, at most `MAX_UNORDERED` of them.
    #[test]
    fn the_glyphs_order_grows_to_max_paint_and_past_it_few_are_unordered() {
        let style = font_style();
        // Glyphs in order are drawn at the finish; others as they come.
        let run = |memory: &Budget, glyphs: usize| {
            let mut scratch = Scratch::new(memory);
            let mut drawn = 0usize;
            let mut sink = |_| drawn += 1;
            let mut p = Painter::new(
                &mut sink,
                &frame(),
                frame().pane,
                false,
                scratch.glyphs.as_mut(),
            );
            // Left of the pane, so no pixels bound them.
            for _ in 0..glyphs {
                p.glyph(-1000, 0, 'a', style, frame().pane);
            }
            let unordered = p.drawn;
            let painted = p.finish();
            let kept = scratch.glyphs.as_ref().map_or(0, |g| g.capacity());
            (unordered, painted, kept)
        };
        let memory = Budget::new(64 << 20).unwrap();
        let (unordered, painted, kept) = run(&memory, 3 * MAX_UNORDERED);
        assert_eq!((unordered, painted.drawn), (0, 3 * MAX_UNORDERED));
        assert!(!painted.cut);
        assert_eq!(kept, MAX_PAINT);
        // A budget with room for the first scratch only.
        let size = std::mem::size_of::<Waiting>();
        let memory = Budget::new(MAX_UNORDERED * size + (64 << 10)).unwrap();
        let (unordered, painted, kept) = run(&memory, 2 * MAX_UNORDERED + 5);
        assert_eq!(unordered, MAX_UNORDERED);
        assert_eq!(painted.drawn, 2 * MAX_UNORDERED);
        assert!(painted.cut);
        assert_eq!(kept, MAX_UNORDERED);
    }

    #[test]
    fn past_panes_times_the_pane_s_pixels_a_paint_is_cut() {
        let most = PANES * 400 * 300;
        let mut out = Vec::new();
        let mut sink = |d| out.push(d);
        let mut p = painter(&mut sink);
        // Each a row lower, so none covers another.
        for n in 0..PANES as i64 + 2 {
            let rect = Rect {
                y: n,
                ..frame().pane
            };
            p.fill(rect, 0x123456, frame().pane);
        }
        assert!(p.cut);
        assert!(p.pixels <= most);
        // Refused, a fill that would cover what is held leaves it held.
        let held = p.holding;
        assert!(held > 0);
        p.fill(frame().pane, 0x654321, frame().pane);
        assert_eq!(p.holding, held);
        let painted = p.finish();
        assert!(painted.cut);
        let drawn: u64 = fills(&out).iter().map(|&(clip, _)| area(clip)).sum();
        assert_eq!(drawn, painted.pixels);
        assert!(drawn <= most);
        // A glyph charges its em square within its clip.
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let style = font_style();
        let em = u64::from(style.size.pixels(Scale::default()));
        p.glyph(10, 10, 'a', style, frame().pane);
        assert_eq!(p.pixels, em * em);
        p.glyph(-2, 10, 'a', style, frame().pane);
        assert_eq!(p.pixels, em * em + (em - 2) * em);
        // A picture charges its pixels within its clip, `BLEND` times
        // them unless it is opaque; a fill covering it gives them back.
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let rect = Rect {
            x: 10,
            y: 10,
            width: 20,
            height: 10,
        };
        p.image(rect, frame().pane, 0, true);
        assert_eq!(p.pixels, 200);
        p.image(rect, frame().pane, 1, false);
        assert_eq!(p.pixels, 200 + 200 * BLEND);
        p.fill(rect, 0x123456, frame().pane);
        assert_eq!(p.pixels, 200);
    }

    #[test]
    fn a_page_of_overlapping_fills_is_cut_by_pixels_and_draws_nothing_after() {
        let page = format!(
            "<style>body{{margin:0}}div{{height:300px;margin-bottom:-299px;\
             background:#123456}}</style>{}<p>after",
            "<div></div>".repeat(40)
        );
        let (out, painted) = draws(&page, Marks::default());
        assert!(painted.cut);
        assert!(painted.pixels <= PANES * 400 * 300);
        assert_eq!(painted.drawn, out.len());
        assert_eq!(glyphs(&out), "");
    }

    /// Each box, line and marker visited counts against `MAX_PAINT`, so a
    /// paint of more of them laid on one another than that is cut though
    /// none draws: blank lines, hidden items.
    #[test]
    fn visits_that_draw_nothing_end_a_paint_at_max_paint() {
        let pages = |n: usize| {
            [
                format!("<pre style=line-height:0> {}</pre>", "\n ".repeat(n)),
                // An item is a box and a marker: half as many items cut a
                // paint only if both count.
                format!(
                    "<ul style='visibility:hidden;line-height:0'>{}",
                    "<li style=margin:0>".repeat(n / 2)
                ),
            ]
        };
        for (page, small) in pages(MAX_PAINT + 10).iter().zip(pages(100)) {
            let laid = laid(page);
            assert!(
                laid.lines().len() > MAX_PAINT
                    || laid.painted().len() + laid.layout.markers.len() > MAX_PAINT
            );
            assert!(laid.painted().len() < MAX_PAINT || laid.lines().is_empty());
            let (out, painted) = draws(page, Marks::default());
            assert!(painted.cut, "{}", &page[..40]);
            assert_eq!(painted.drawn, 1, "the canvas alone");
            assert_eq!(out.len(), 1);
            let (_, painted) = draws(&small, Marks::default());
            assert!(!painted.cut);
        }
    }

    /// A held fill that pokes past any edge of a later fill is drawn; one
    /// it wholly covers is not.
    #[test]
    fn a_fill_past_any_edge_of_a_later_one_is_drawn() {
        let later = Rect {
            x: 10,
            y: 10,
            width: 10,
            height: 10,
        };
        let poking = [
            Rect { x: 9, ..later },
            Rect { y: 9, ..later },
            Rect { width: 11, ..later },
            Rect {
                height: 11,
                ..later
            },
        ];
        for earlier in poking {
            assert!(!covers(later, earlier), "{earlier:?}");
            let mut out = Vec::new();
            let mut sink = |d| out.push(d);
            let mut p = painter(&mut sink);
            p.fill(earlier, 1, frame().pane);
            p.fill(later, 2, frame().pane);
            p.finish();
            let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
            assert_eq!(colours, [1, 2], "{earlier:?}");
        }
        let inside = Rect {
            x: 11,
            y: 11,
            width: 9,
            height: 9,
        };
        let mut out = Vec::new();
        let mut sink = |d| out.push(d);
        let mut p = painter(&mut sink);
        p.fill(inside, 1, frame().pane);
        p.fill(later, 2, frame().pane);
        p.finish();
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        assert_eq!(colours, [2]);
    }

    /// A fill the pixel bound refuses, with room left for a draw, is not
    /// drawn and drops none of the fills it would cover.
    #[test]
    fn a_fill_refused_by_pixels_drops_nothing_it_covers() {
        let mut out = Vec::new();
        let mut sink = |d| out.push(d);
        let mut p = painter(&mut sink);
        p.most = 10;
        p.fill(dot(0, 0), 1, frame().pane);
        let covering = Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        assert!(covers(covering, dot(0, 0)));
        // 16 pixels less the dot's one is past 10.
        p.fill(covering, 2, frame().pane);
        assert!(p.cut);
        assert_eq!((p.taken, p.holding, p.pixels), (1, 1, 1));
        let painted = p.finish();
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        assert_eq!(colours, [1]);
        assert_eq!(painted.pixels, 1);
    }

    /// Each glyph's scalar, its pen and its ink.
    fn glyph_draws(draws: &[Draw]) -> Vec<(char, i64, i64, u32)> {
        draws
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph {
                    scalar,
                    x,
                    y,
                    style,
                    ..
                } => Some((scalar, x, y, style.ink)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn form_controls_draw_what_their_markup_gives_them() {
        let (out, _) = draws(
            "<body style=margin:0><p><input value=hello> <input type=password value=abc> \
             <input placeholder=find> <select><option>one<option selected>two</select> \
             <input type=submit value=Go> <textarea rows=2>top\nnext</textarea>",
            Marks::default(),
        );
        let text = glyphs(&out);
        for shown in ["hello", "•••", "find", "two", "Go", "top", "next"] {
            assert!(text.contains(shown), "{shown}: {text:?}");
        }
        // A password's value, the select's other option: never drawn.
        assert!(!text.contains("abc") && !text.contains("one"), "{text:?}");
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        for colour in [FIELD, BUTTON_FACE, CONTROL_FRAME] {
            assert!(colours.contains(&colour), "{colour:x}: {colours:x?}");
        }
        let ink = |wanted: char| {
            glyph_draws(&out)
                .into_iter()
                .find(|&(c, ..)| c == wanted)
                .map(|(.., ink)| ink)
        };
        assert_eq!(ink('f'), Some(PLACEHOLDER));
        assert_eq!(ink('h'), Some(CONTROL_INK));
    }

    /// A field's, a select's and a button input's text stand on their
    /// line's baseline with the text about them, at their own height and
    /// laid taller.
    #[test]
    fn a_controls_text_stands_on_its_lines_baseline() {
        for markup in [
            "<p style=margin:0>Name <input value=hello> <select><option>one</select> \
             <input type=submit value=Go>",
            "<p style=margin:0>Name <input value=hello style=height:40px> \
             <select style=height:40px><option>one</select> \
             <input type=submit value=Go style=height:40px>",
        ] {
            let (out, _) = draws(&format!("<body style=margin:0>{markup}"), Marks::default());
            let top_of = |wanted: char| {
                glyph_draws(&out)
                    .into_iter()
                    .find(|&(c, ..)| c == wanted)
                    .map(|(_, _, y, _)| y)
            };
            let line = top_of('N');
            assert!(line.is_some());
            // Each a scalar only its control draws: `n` the select's `one`.
            for scalar in ['h', 'n', 'G'] {
                assert_eq!(top_of(scalar), line, "{scalar} in {markup}");
            }
        }
    }

    /// A caller's field: its text and its editing.
    #[derive(Debug)]
    struct Typing {
        node: NodeId,
        text: &'static str,
        editing: Option<crate::controls::Editing>,
    }
    impl crate::controls::State for Typing {
        fn typed(&self, node: NodeId) -> Option<&str> {
            (node == self.node).then_some(self.text)
        }
        fn editing(&self, node: NodeId) -> Option<crate::controls::Editing> {
            self.editing.filter(|_| node == self.node)
        }
    }

    /// A wrapped text area edited: the caret on the boundary of two rows
    /// drawn once, at the second's start; the selection banded on both
    /// rows, each its own part; a row's end in sight at the edge.
    #[test]
    fn a_wrapped_text_area_draws_its_caret_and_selection_by_rows() {
        use crate::controls::Editing;
        let laid = laid("<body style=margin:0><textarea rows=2 style=width:60px>x</textarea>");
        let document = laid.tree().document();
        let area = document
            .nodes()
            .find(|(_, n)| n.element().is_some_and(|e| e.name == "textarea"))
            .map(|(id, _)| id)
            .unwrap();
        let paint_with = |text: &'static str, caret, anchor| {
            let state = Typing {
                node: area,
                text,
                editing: Some(Editing {
                    caret,
                    anchor,
                    shown: false,
                }),
            };
            let marks = Marks {
                controls: Some(&state),
                focus: Some(area),
                ..Marks::default()
            };
            let memory = Budget::new(64 << 20).unwrap();
            let mut scratch = Scratch::new(&memory);
            let mut out = Vec::new();
            paint(
                &laid,
                &mut measure(WANT),
                &frame(),
                frame().pane,
                &marks,
                &mut scratch,
                &mut |d| out.push(d),
            );
            out
        };
        let carets = |out: &[Draw]| {
            fills(out)
                .iter()
                .filter(|&&(rect, colour)| colour == CONTROL_INK && rect.width == 1)
                .map(|&(rect, _)| rect)
                .collect::<Vec<_>>()
        };
        let out = paint_with("aaaaaa bbbbbb", 7, None);
        let first = |wanted: char| {
            glyph_draws(&out)
                .into_iter()
                .find(|&(c, ..)| c == wanted)
                .unwrap()
        };
        let (a, b) = (first('a'), first('b'));
        assert!(b.2 > a.2, "bbbbbb wrapped below");
        assert_eq!(b.1, a.1, "each row from the box's left");
        let caret = carets(&out);
        assert_eq!(caret.len(), 1, "{caret:?}");
        assert!(caret[0].y > a.2 && caret[0].x <= b.1, "{caret:?}");
        // From the third `a` to the third `b`: a band a row.
        let out = paint_with("aaaaaa bbbbbb", 10, Some(3));
        let bands: Vec<Rect> = fills(&out)
            .iter()
            .filter(|&&(rect, colour)| colour == SELECTED && rect.width > 2 && rect.height > 2)
            .map(|&(rect, _)| rect)
            .collect();
        assert_eq!(bands.len(), 2, "{bands:?}");
        assert!(bands[0].y < bands[1].y);
        assert!(bands[1].x <= b.1 + 1, "the second from the row's start");
        // Among spaces hanging far past the edge: drawn at it, in sight.
        let out = paint_with("aaaaaa      bbbbbb", 11, None);
        let caret = carets(&out);
        assert_eq!(caret.len(), 1, "{caret:?}");
        let edge = laid.lines()[0].replaced[0].width as i64 - 3;
        assert!(caret[0].x < edge, "{caret:?} within {edge}");
    }

    /// A text area edited: the typed lines drawn, not the markup's, from
    /// the line that keeps the caret in sight; the selection's band on
    /// each line it crosses in sight, its scalars inked as selected; one
    /// caret, on its line at its column.
    #[test]
    fn a_text_area_being_edited_draws_its_lines_caret_and_selection() {
        use crate::controls::Editing;
        let laid =
            laid("<body style=margin:0><textarea rows=2 style=width:120px>markup</textarea>");
        let document = laid.tree().document();
        let area = document
            .nodes()
            .find(|(_, n)| n.element().is_some_and(|e| e.name == "textarea"))
            .map(|(id, _)| id)
            .unwrap();
        let state = Typing {
            node: area,
            text: "ab\ncd\nef",
            editing: Some(Editing {
                caret: 7,
                anchor: Some(1),
                shown: false,
            }),
        };
        let marks = Marks {
            controls: Some(&state),
            focus: Some(area),
            ..Marks::default()
        };
        let memory = Budget::new(64 << 20).unwrap();
        let mut scratch = Scratch::new(&memory);
        let mut out = Vec::new();
        paint(
            &laid,
            &mut measure(WANT),
            &frame(),
            frame().pane,
            &marks,
            &mut scratch,
            &mut |d| out.push(d),
        );
        let text = glyphs(&out);
        assert!(
            text.contains("cdef") && !text.contains('a') && !text.contains("markup"),
            "{text}"
        );
        let at = |wanted: char| {
            glyph_draws(&out)
                .into_iter()
                .find(|&(c, ..)| c == wanted)
                .unwrap()
        };
        let (c, e, f) = (at('c'), at('e'), at('f'));
        assert!(e.2 > c.2, "ef below cd");
        for selected in [c, at('d'), e] {
            assert_eq!(selected.3, PAPER, "{selected:?}");
        }
        assert_eq!(f.3, CONTROL_INK);
        let r = &laid.lines()[0].replaced[0];
        let inside = |rect: &Rect| rect.x >= r.x as i64 && rect.x < (r.x + r.width) as i64;
        // Past the focused frame's 2 px edges, also the selection's colour.
        let bands: Vec<(i64, u32)> = fills(&out)
            .iter()
            .filter(|&&(rect, colour)| colour == SELECTED && rect.width > 2 && rect.height > 2)
            .map(|&(rect, _)| (rect.x, rect.width))
            .collect();
        assert_eq!(bands, [(3, 16), (3, 8)], "under cd, then e");
        let carets: Vec<Rect> = fills(&out)
            .iter()
            .filter(|&&(rect, colour)| colour == CONTROL_INK && rect.width == 1 && inside(&rect))
            .map(|&(rect, _)| rect)
            .collect();
        assert_eq!(carets.len(), 1, "{carets:?}");
        assert!(carets[0].x > e.1 && carets[0].x <= f.1, "{carets:?}");
        assert!(carets[0].y > c.2, "on ef's line: {carets:?}");
    }

    /// A field edited: the typed text drawn, not the markup's; the caret
    /// a CSS px of ink, at the caret's column; the selection's band under
    /// its columns; a text past the field's width scrolled so its end and
    /// caret show; a password bullets until shown; unfocused, no caret.
    #[test]
    fn a_field_being_edited_draws_its_text_caret_and_selection() {
        use crate::controls::Editing;
        let laid = laid(
            "<body style=margin:0><input value=markup style=width:120px> \
             <input type=password value=x style=width:120px>",
        );
        let document = laid.tree().document();
        let inputs: Vec<NodeId> = document
            .nodes()
            .filter(|(_, n)| n.element().is_some_and(|e| e.name == "input"))
            .map(|(id, _)| id)
            .collect();
        let (field, password) = (inputs[0], inputs[1]);
        let paint_with = |marks: Marks<'_>| {
            let memory = Budget::new(64 << 20).unwrap();
            let mut scratch = Scratch::new(&memory);
            let mut out = Vec::new();
            paint(
                &laid,
                &mut measure(WANT),
                &frame(),
                frame().pane,
                &marks,
                &mut scratch,
                &mut |d| out.push(d),
            );
            out
        };
        let r = &laid.lines()[0].replaced[0];
        let in_field = |rect: &Rect| rect.x >= r.x as i64 && rect.x < (r.x + r.width) as i64;
        let thin = |out: &[Draw], colour| {
            fills(out)
                .iter()
                .filter(|&&(rect, c)| c == colour && rect.width == 1 && in_field(&rect))
                .map(|&(rect, _)| rect.x)
                .collect::<Vec<_>>()
        };
        let state = Typing {
            node: field,
            text: "ab",
            editing: Some(Editing {
                caret: 1,
                anchor: None,
                shown: false,
            }),
        };
        let marks = Marks {
            controls: Some(&state),
            focus: Some(field),
            ..Marks::default()
        };
        let out = paint_with(marks);
        let text = glyphs(&out);
        assert!(text.contains("ab") && !text.contains("markup"), "{text}");
        let a = glyph_draws(&out)
            .into_iter()
            .find(|&(c, ..)| c == 'a')
            .map(|(_, x, ..)| x)
            .unwrap();
        let b = glyph_draws(&out)
            .into_iter()
            .find(|&(c, ..)| c == 'b')
            .map(|(_, x, ..)| x)
            .unwrap();
        let caret = thin(&out, CONTROL_INK);
        assert_eq!(caret.len(), 1, "one caret: {caret:?}");
        assert!(
            caret[0] > a && caret[0] <= b,
            "between a and b: {caret:?} {a} {b}"
        );
        // Unfocused: the text, no caret.
        let out = paint_with(Marks {
            controls: Some(&state),
            ..Marks::default()
        });
        assert!(glyphs(&out).contains("ab"));
        assert!(thin(&out, CONTROL_INK).is_empty());
        // A selection's band under its columns.
        let state = Typing {
            node: field,
            text: "abcd",
            editing: Some(Editing {
                caret: 3,
                anchor: Some(1),
                shown: false,
            }),
        };
        let out = paint_with(Marks {
            controls: Some(&state),
            focus: Some(field),
            ..Marks::default()
        });
        let band: Vec<Rect> = fills(&out)
            .iter()
            .filter(|&&(rect, c)| {
                c == SELECTED && in_field(&rect) && rect.height > 2 && rect.width > 2
            })
            .map(|&(rect, _)| rect)
            .collect();
        assert_eq!(band.len(), 1, "{band:?}");
        let x_of = |scalar| {
            glyph_draws(&out)
                .into_iter()
                .find(|&(c, ..)| c == scalar)
                .map(|(_, x, ..)| x)
                .unwrap()
        };
        assert!(band[0].x <= x_of('b') && band[0].x + i64::from(band[0].width) <= x_of('d') + 1);
        assert!(band[0].x > x_of('a'));
        // Its glyphs as the page's selection's: paper on the band.
        let ink_of = |scalar| {
            glyph_draws(&out)
                .into_iter()
                .find(|&(c, ..)| c == scalar)
                .map(|(.., ink)| ink)
        };
        assert_eq!(
            [ink_of('a'), ink_of('b'), ink_of('c'), ink_of('d')],
            [
                Some(CONTROL_INK),
                Some(PAPER),
                Some(PAPER),
                Some(CONTROL_INK)
            ]
        );
        // A long text scrolled: its end and caret in the field.
        let long = "0123456789".repeat(8);
        let long: &'static str = Box::leak(long.into_boxed_str());
        let state = Typing {
            node: field,
            text: long,
            editing: Some(Editing {
                caret: long.len(),
                anchor: None,
                shown: false,
            }),
        };
        let out = paint_with(Marks {
            controls: Some(&state),
            focus: Some(field),
            ..Marks::default()
        });
        let caret = thin(&out, CONTROL_INK);
        assert_eq!(caret.len(), 1, "the caret shown: {caret:?}");
        let text = glyphs(&out);
        assert!(
            text.ends_with("789") || text.contains("6789"),
            "its end: {text}"
        );
        assert!(!text.starts_with("0123"), "its start scrolled away: {text}");
        // A password: bullets, its characters once shown.
        for (shown, want) in [(false, "••"), (true, "pw")] {
            let state = Typing {
                node: password,
                text: "pw",
                editing: Some(Editing {
                    caret: 2,
                    anchor: None,
                    shown,
                }),
            };
            let out = paint_with(Marks {
                controls: Some(&state),
                focus: Some(password),
                ..Marks::default()
            });
            assert!(glyphs(&out).contains(want), "{shown}: {}", glyphs(&out));
        }
    }

    /// A caller's state: every box cleared, a select showing `chosen`.
    #[derive(Debug)]
    struct Held {
        chosen: NodeId,
    }
    impl crate::controls::State for Held {
        fn checked(&self, _: &crate::tree::Tree, _: NodeId) -> Option<bool> {
            Some(false)
        }
        fn chosen(&self, _: &td_html::document::Document, _: NodeId) -> Option<NodeId> {
            Some(self.chosen)
        }
    }

    #[test]
    fn block_and_inline_controls_paint_local_edits_over_a_snapshot() {
        use crate::controls::{Public, State};
        #[derive(Debug)]
        struct Local;
        impl State for Local {
            fn checked(&self, _: &crate::tree::Tree, _: NodeId) -> Option<bool> {
                Some(false)
            }
            fn typed(&self, _: NodeId) -> Option<&str> {
                Some("local")
            }
        }
        for (display, value, expected) in [("block", "live", "live"), ("inline-block", "", "hint")]
        {
            let markup = format!("<body style=margin:0><input style=display:{display} value=original placeholder=hint> <input style=display:{display} type=checkbox>");
            let page = Budget::new(64 << 20).unwrap();
            let doc = td_html::document::parse(&markup).unwrap();
            let first = doc
                .nodes()
                .find(|(_, n)| n.element().is_some_and(|e| e.name == "input"))
                .unwrap()
                .0;
            let tree = crate::tree::Tree::from_snapshot_with_controls(doc, &page, |id| {
                Some(if id == first {
                    Public::Text(value)
                } else {
                    Public::Checkbox(true)
                })
            })
            .unwrap();
            let laid = crate::page::tests::laid_tree(
                (page, tree),
                markup.len(),
                WANT,
                &mut measure(WANT),
                |_, _| None,
                None,
                None,
            );
            let paint_with = |controls: Option<&dyn State>| {
                let memory = Budget::new(64 << 20).unwrap();
                let mut out = Vec::new();
                paint(
                    &laid,
                    &mut measure(WANT),
                    &frame(),
                    frame().pane,
                    &Marks {
                        controls,
                        ..Marks::default()
                    },
                    &mut Scratch::new(&memory),
                    &mut |d| out.push(d),
                );
                let checked = fills(&out).iter().any(|&(_, c)| c == CONTROL_INK);
                (glyphs(&out), checked)
            };
            let (text, checked) = paint_with(None);
            assert!(
                text.contains(expected) && checked,
                "{display} {text:?} {checked}"
            );
            let (text, checked) = paint_with(Some(&Local));
            assert!(
                text.contains("local") && !checked,
                "{display} {text:?} {checked}"
            );
        }
    }

    /// The caller's state is painted over the markup's, and the focused
    /// control framed in the selection's colour.
    #[test]
    fn a_control_is_painted_as_its_state_holds_it_and_framed_when_focused() {
        let laid = laid(
            "<body style=margin:0><p style=margin:0><input type=checkbox checked> \
             <select><option>one<option>two</select>",
        );
        let document = laid.tree().document();
        let find = |name: &str| {
            document
                .nodes()
                .find(|(_, n)| n.element().is_some_and(|e| e.name == name))
                .map(|(id, _)| id)
                .unwrap()
        };
        let (select, check) = (find("select"), find("input"));
        let two = crate::controls::step_option(document, select, None, false).unwrap();
        let held = Held { chosen: two };
        let paint_with = |marks: Marks<'_>| {
            let memory = Budget::new(64 << 20).unwrap();
            let mut scratch = Scratch::new(&memory);
            let mut out = Vec::new();
            paint(
                &laid,
                &mut measure(WANT),
                &frame(),
                frame().pane,
                &marks,
                &mut scratch,
                &mut |d| out.push(d),
            );
            out
        };
        let plain = paint_with(Marks::default());
        assert!(glyphs(&plain).contains("one"));
        assert_eq!(
            fills(&plain)
                .iter()
                .filter(|&&(_, c)| c == CONTROL_INK)
                .count(),
            1 + 4,
            "the check and the arrow"
        );
        let changed = paint_with(Marks {
            controls: Some(&held),
            focus: Some(check),
            ..Marks::default()
        });
        let text = glyphs(&changed);
        assert!(text.contains("two") && !text.contains("one"), "{text:?}");
        assert_eq!(
            fills(&changed)
                .iter()
                .filter(|&&(_, c)| c == CONTROL_INK)
                .count(),
            4,
            "the arrow alone"
        );
        let frames: Vec<Rect> = fills(&changed)
            .iter()
            .filter(|&&(_, c)| c == SELECTED)
            .map(|&(r, _)| r)
            .collect();
        assert_eq!(frames.len(), 4, "the focused box's four sides");
        assert!(
            frames.iter().all(|r| r.width.min(r.height) == 2),
            "twice as thick: {frames:?}"
        );
        // Hovered, not focused: no frame.
        let hovered = paint_with(Marks {
            link: Some(check),
            ..Marks::default()
        });
        assert!(!fills(&hovered).iter().any(|&(_, c)| c == SELECTED));
    }

    /// A file input's choice as a caller holds it.
    #[derive(Debug)]
    struct Chosen(usize);
    impl crate::controls::State for Chosen {
        fn file(&self, node: NodeId, index: usize) -> Option<crate::controls::ChosenFile<'_>> {
            (index < self.0).then_some(crate::controls::ChosenFile {
                name: if index == 0 { "notes.txt" } else { "other.txt" },
                media: "text/plain",
                len: 0,
                at: (node, index),
            })
        }
    }

    /// A file input shows its button's label, a rule in the frame's
    /// colour, then `No file chosen` in the placeholder's grey, else the
    /// one file's name, else how many, in its ink.
    #[test]
    fn a_file_input_shows_the_files_chosen() {
        let laid = laid("<body style=margin:0><p style=margin:0><input type=file>");
        let paint_with = |marks: Marks<'_>| {
            let memory = Budget::new(64 << 20).unwrap();
            let mut scratch = Scratch::new(&memory);
            let mut out = Vec::new();
            paint(
                &laid,
                &mut measure(WANT),
                &frame(),
                frame().pane,
                &marks,
                &mut scratch,
                &mut |d| out.push(d),
            );
            out
        };
        let ink_of = |out: &[Draw], wanted: char| {
            glyph_draws(out)
                .into_iter()
                .filter(|&(c, ..)| c == wanted)
                .map(|(.., ink)| ink)
                .next_back()
        };
        let none = paint_with(Marks::default());
        let text = glyphs(&none);
        assert!(text.contains("Choose file"), "{text:?}");
        assert!(text.contains("No file chosen"), "{text:?}");
        assert_eq!(ink_of(&none, 'N'), Some(PLACEHOLDER));
        assert_eq!(ink_of(&none, 'C'), Some(CONTROL_INK));
        // The rule: the frame's colour, one px wide, inside the box.
        assert!(
            fills(&none)
                .iter()
                .any(|&(r, c)| c == CONTROL_FRAME && r.width == 1 && r.x > 1),
            "{:?}",
            fills(&none)
        );
        let one = Chosen(1);
        let shown = paint_with(Marks {
            controls: Some(&one),
            ..Marks::default()
        });
        let text = glyphs(&shown);
        assert!(
            text.contains("notes.txt") && !text.contains("No file"),
            "{text:?}"
        );
        assert_eq!(ink_of(&shown, 'n'), Some(CONTROL_INK));
        let many = Chosen(12);
        let text = glyphs(&paint_with(Marks {
            controls: Some(&many),
            ..Marks::default()
        }));
        assert!(
            text.contains("12 files") && !text.contains("notes"),
            "{text:?}"
        );
    }

    #[test]
    fn forge_bdi_highlights_include_interior_marks_without_bridging_gaps() {
        assert!(joins_highlight(8, 32, 24, 24));
        assert!(joins_highlight(8, 32, 0, 8));
        assert!(joins_highlight(8, 32, 32, 40));
        assert!(!joins_highlight(8, 32, 0, 0));
        assert!(!joins_highlight(8, 32, 0, 4));
    }

    #[test]
    fn mixed_prose_uses_direction_numbers_brackets_and_joining() {
        for (markup, expected) in [
            ("<p>Aאב12.34גדZ", "Aדג12.34באZ"),
            ("<p dir=rtl><em>אב(abc)</em>", "(abc)בא"),
            ("<p dir=rtl><em dir=ltr>אב(abc)</em>", "בא(abc)"),
            ("<p dir=auto>אב(12)ג", "ג(12)בא"),
            ("<p dir=rtl>Aב12", "12בA"),
            ("<p dir=rtl>אב 12,345.6 גד", "דג 12,345.6 בא"),
            ("<p>ببب", "\u{fe90}\u{fe92}\u{fe91}"),
            ("<p>باپ", "پ\u{fe8e}\u{fe91}"),
            ("<p>پب", "\u{fe90}\u{fb58}"),
            ("<p>ت١٢٫٣ب", "ب١٢٫٣ت"),
        ] {
            let (out, _) = draws(markup, Marks::default());
            let mut glyphs = glyph_draws(&out);
            glyphs.sort_by_key(|g| g.1);
            assert_eq!(
                glyphs.iter().map(|g| g.0).collect::<String>(),
                expected,
                "{markup}"
            );
        }
    }

    #[test]
    fn joined_ink_does_not_change_the_reading_stream() {
        let laid = laid("<p>Aبب(אב)Z");
        let mut text = String::new();
        let mut out = Vec::new();
        let memory = Budget::new(64 << 20).unwrap();
        paint_described(
            &laid,
            &mut measure(WANT),
            &frame(),
            frame().pane,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d| out.push(d),
            Some(&mut |e| {
                text.push(e.scalar);
                true
            }),
        );
        assert_eq!(text, "Aبب(אב)Z");
        assert!(glyphs(&out).contains("\u{fe91}\u{fe90}"));
    }

    #[test]
    fn forge_bdi_paints_each_name_within_its_own_span() {
        let (out, _) = draws("<p>X<bdi>אב</bdi>→<bdi>גד</bdi>Y", Marks::default());
        let mut glyphs = glyph_draws(&out);
        glyphs.sort_by_key(|g| g.1);
        assert_eq!(glyphs.iter().map(|g| g.0).collect::<String>(), "Xבא→דגY");
    }

    #[test]
    fn forge_scheme_follows_the_palette_unless_only_one_is_supported() {
        let (out, _) = draws(
            "<body style='color-scheme:light dark'><input value=A><button>D</button> \
             <div style='color-scheme:only dark'><input value=B><input placeholder=E> \
             <input type=submit value=F></div><input style='color-scheme:light' value=C>",
            Marks::default(),
        );
        let backgrounds = fills(&out);
        for color in [FIELD, BUTTON_FACE, 0x222222, 0x343434, 0xffffff] {
            assert!(backgrounds.iter().any(|&(_, c)| c == color), "{color:x}");
        }
        let drawn = glyph_draws(&out);
        for (letter, ink) in [
            ('A', CONTROL_INK),
            ('B', 0xf2f2f2),
            ('C', 0x191919),
            ('D', CONTROL_INK),
            ('E', 0xbcbcbc),
            ('F', 0xf2f2f2),
        ] {
            assert!(drawn
                .iter()
                .any(|&(c, .., color)| c == letter && color == ink));
        }
    }

    /// A control's text is td's ink on its ground whatever the page's
    /// colours. Native controls retain the theme keys even on a styled page.
    #[test]
    fn a_control_on_a_dark_page_keeps_its_own_ink() {
        let (out, _) = draws(
            "<body style='margin:0;background:#111;color:#fff'><p><input value=hello> \
             <select><option>one</select> <textarea>area</textarea> \
             <input type=submit value=Go> <button>x</button><input placeholder=q>",
            Marks::default(),
        );
        let drawn = glyph_draws(&out);
        for word in ["hello", "one", "area", "Go", "x"] {
            for scalar in word.chars() {
                let ink = drawn
                    .iter()
                    .find(|&&(c, ..)| c == scalar)
                    .map(|&(.., ink)| ink);
                assert_eq!(
                    ink,
                    Some(if word == "x" {
                        CONTROL_INK ^ 1
                    } else {
                        CONTROL_INK
                    }),
                    "{word}: {scalar}"
                );
            }
        }
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        assert!(colours.contains(&FIELD), "{colours:x?}");
        assert!(colours.contains(&BUTTON_FACE));
        assert!(drawn
            .iter()
            .any(|&(c, .., ink)| c == 'q' && ink == PLACEHOLDER));
    }

    /// A `button` is td-page's sheet's inline-block: its face, its frame
    /// and its content as its label, on its line's baseline.
    #[test]
    fn a_button_draws_its_face_frame_and_label_on_its_line() {
        let (out, _) = draws(
            "<body style=margin:0><p style=margin:0>a<button>b</button>c",
            Marks::default(),
        );
        let mut seen: Vec<char> = glyphs(&out).chars().collect();
        seen.sort_unstable();
        assert_eq!(seen, ['a', 'b', 'c'], "its content painted after its line");
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        for colour in [BUTTON_FACE, CONTROL_FRAME] {
            assert!(colours.contains(&colour), "{colour:x}: {colours:x?}");
        }
        let tops: Vec<i64> = glyph_draws(&out).iter().map(|&(_, _, y, _)| y).collect();
        assert!(tops.windows(2).all(|w| w[0] == w[1]), "{tops:?}");
        assert!(!fills(&out).iter().any(|&(_, c)| c == SELECTED));
    }

    /// A focused `button` element is framed over its border box in the
    /// selection's colour, twice as thick, as a focused control is; the
    /// boxes its pseudo-elements lay in it are not framed.
    #[test]
    fn a_focused_button_is_framed_as_a_control_is() {
        let pseudo = "<style>button::before{content:'';display:block;height:3px} \
                      button::after{content:'z';display:inline-block;padding:1px}</style>";
        for head in ["", pseudo] {
            let html = format!("{head}<body style=margin:0><p style=margin:0>a<button>b</button>c");
            let laid = laid(&html);
            let button = laid
                .tree()
                .document()
                .nodes()
                .find(|(_, n)| n.element().is_some_and(|e| e.name == "button"))
                .map(|(id, _)| id)
                .unwrap();
            let border = laid.control_box(button).unwrap();
            let (out, _) = draws(
                &html,
                Marks {
                    focus: Some(button),
                    ..Marks::default()
                },
            );
            let frames: Vec<Rect> = fills(&out)
                .iter()
                .filter(|&&(_, c)| c == SELECTED)
                .map(|&(r, _)| r)
                .collect();
            assert_eq!(frames.len(), 4, "its four sides: {frames:?} {head}");
            assert!(frames.iter().all(|r| r.width.min(r.height) == 2));
            let left = frames.iter().map(|r| r.x).min().unwrap();
            let top = frames.iter().map(|r| r.y).min().unwrap();
            assert_eq!(
                (left, top),
                (border.x.floor() as i64, border.y.floor() as i64)
            );
        }
    }

    #[test]
    fn underline_offset_follows_the_inherited_font_relative_length() {
        let y = |markup| {
            let (out, _) = draws(markup, Marks::default());
            fills(&out)
                .iter()
                .find(|(r, c)| *c == 0x102030 && r.height == 1)
                .unwrap()
                .0
                .y
        };
        assert_eq!(y("<p style='color:#102030;text-decoration:underline;text-underline-offset:.25em'><span>x</span></p>")-y("<p style='color:#102030;text-decoration:underline'><span>x</span></p>"),3);
    }

    #[test]
    fn a_check_box_is_filled_only_checked() {
        let fills_of = |markup: &str| {
            let (out, _) = draws(markup, Marks::default());
            fills(&out)
                .iter()
                .filter(|&&(_, c)| c == CONTROL_INK)
                .count()
        };
        let checked = fills_of("<body style=margin:0><input type=checkbox checked>");
        let clear = fills_of("<body style=margin:0><input type=checkbox>");
        assert_eq!((checked, clear), (1, 0));
    }

    /// A disabled control's check and text are greyed, as a placeholder's;
    /// one in a disabled fieldset's first legend is not.
    #[test]
    fn a_disabled_controls_marks_are_greyed() {
        let (out, _) = draws(
            "<body style=margin:0><input type=checkbox checked disabled> \
             <fieldset disabled><legend><input value=L></legend><input value=X></fieldset>",
            Marks::default(),
        );
        let fills_in = |colour| fills(&out).iter().filter(|&&(_, c)| c == colour).count();
        assert_eq!(fills_in(CONTROL_INK), 0);
        assert!(fills_in(PLACEHOLDER) >= 1);
        let ink = |scalar| {
            glyph_draws(&out)
                .into_iter()
                .find(|&(c, ..)| c == scalar)
                .map(|(.., ink)| ink)
        };
        assert_eq!(ink('X'), Some(PLACEHOLDER));
        assert_eq!(ink('L'), Some(CONTROL_INK));
    }

    /// A password's line breaks are no bullets; a text area with no text
    /// draws its placeholder in the placeholder's ink.
    #[test]
    fn a_passwords_breaks_are_no_bullets_and_an_areas_placeholder_shows() {
        let (out, _) = draws(
            "<body style=margin:0><input type=password value='a&#10;b'> \
             <textarea placeholder=Note></textarea>",
            Marks::default(),
        );
        assert_eq!(glyphs(&out).matches('•').count(), 2);
        let ink = glyph_draws(&out)
            .into_iter()
            .find(|&(c, ..)| c == 'N')
            .map(|(.., ink)| ink);
        assert_eq!(ink, Some(PLACEHOLDER));
        // A value's control characters are no text (`field_scalars`):
        // what follows 300 is drawn; what follows `MAX_FIELD_SCAN` of
        // them, past the scan, is not; nor what follows `MAX_FIELD` bytes
        // of text.
        let drawn = |before: &str| {
            let value = format!("{before}abc");
            let (out, _) = draws(
                &format!("<body style=margin:0><input value='{value}'>"),
                Marks::default(),
            );
            glyphs(&out).contains("abc")
        };
        assert!(drawn(&"&#1;".repeat(300)));
        assert!(!drawn(&"&#1;".repeat(crate::controls::MAX_FIELD_SCAN)));
        assert!(!drawn(&"x".repeat(crate::controls::MAX_FIELD)));
        // A wide field in a wide pane draws its every scalar, past paint's
        // bound of a run.
        let laid = laid(&format!(
            "<body style=margin:0><input value='{}' style=width:8000px>",
            "i".repeat(400)
        ));
        let wide = Frame {
            pane: Rect {
                width: 8000,
                ..frame().pane
            },
            ..frame()
        };
        let memory = Budget::new(64 << 20).unwrap();
        let mut scratch = Scratch::new(&memory);
        let mut out = Vec::new();
        paint(
            &laid,
            &mut measure(WANT),
            &wide,
            wide.pane,
            &Marks::default(),
            &mut scratch,
            &mut |d| out.push(d),
        );
        assert_eq!(glyphs(&out).matches('i').count(), 400);
    }

    /// A text area scrolled so its first lines are above the pane draws
    /// the lines in the pane, none of those above it.
    #[test]
    fn a_text_area_passes_by_the_lines_above_the_pane() {
        let many = "x".repeat(100) + "\n";
        let markup = format!(
            "<body style=margin:0><textarea style=width:2000px;height:30000px>{}</textarea>",
            many.repeat(4000)
        );
        let laid = laid(&markup);
        let memory = Budget::new(64 << 20).unwrap();
        let mut scratch = Scratch::new(&memory);
        let mut out = Vec::new();
        // The 300 px pane over lines well down the area.
        let shown = Frame {
            y: -18_000,
            ..frame()
        };
        paint(
            &laid,
            &mut measure(WANT),
            &shown,
            shown.pane,
            &Marks::default(),
            &mut scratch,
            &mut |d| out.push(d),
        );
        // The rows a 300 px pane holds, 100 scalars each, and no more.
        let drawn = glyphs(&out).matches('x').count();
        assert!(drawn > 0 && drawn <= 20 * 100, "{drawn}");
    }

    /// A text area draws the lines its box shows, from its top: none past
    /// its bottom however many it has, and all of them in a taller box
    /// than its rows.
    #[test]
    fn a_text_area_draws_the_lines_its_box_shows() {
        let lines = "x\n".repeat(1000);
        let short = format!(
            "<body style=margin:0><textarea rows=1000 style=height:20px>{lines}</textarea>"
        );
        let (out, _) = draws(&short, Marks::default());
        assert_eq!(glyphs(&out).matches('x').count(), 1);
        let tall = format!(
            "<body style=margin:0><textarea rows=2 style=height:250px>{}</textarea>",
            "x\n".repeat(10)
        );
        let (out, _) = draws(&tall, Marks::default());
        assert_eq!(glyphs(&out).matches('x').count(), 10);
    }

    /// A select's label stops short of its arrow, which it draws within
    /// its frame.
    #[test]
    fn a_selects_label_stops_short_of_its_arrow() {
        let (out, _) = draws(
            "<body style=margin:0><select style=width:60px><option>abcdefghijklmnop</select>",
            Marks::default(),
        );
        // Its arrow's room, 16 px, and its frame and padding, 3 px, at
        // its right.
        let right = 60 - 3 - 16;
        let drawn = glyph_draws(&out);
        assert!(!drawn.is_empty());
        assert!(drawn.iter().all(|&(_, x, ..)| x < right), "{drawn:?}");
        let arrow = fills(&out)
            .iter()
            .filter(|&&(_, c)| c == CONTROL_INK)
            .count();
        assert_eq!(arrow, 4);
        // Too narrow for any label, it still draws its arrow.
        let (out, _) = draws(
            "<body style=margin:0><select style=width:20px><option>abc</select>",
            Marks::default(),
        );
        let arrow = fills(&out)
            .iter()
            .filter(|&&(_, c)| c == CONTROL_INK)
            .count();
        assert_eq!(arrow, 4);
    }

    /// A button's label is centred in it.
    #[test]
    fn a_buttons_label_is_centred() {
        let (out, _) = draws(
            "<body style=margin:0><input type=submit value=Go style=width:200px>",
            Marks::default(),
        );
        let first = glyph_draws(&out).first().map(|&(_, x, ..)| x);
        assert!(first.is_some_and(|x| x > 80 && x < 100), "{first:?}");
    }

    /// A block-level control is painted over its border box, as an inline
    /// one is: the page's background and border are not drawn about it.
    #[test]
    fn a_block_level_control_is_drawn_whole_not_framed_twice() {
        let (out, _) = draws(
            "<body style=margin:0><input value=hello style='display:block;width:200px;\
             height:28px;padding:6px;border:2px solid #cccccc;background:#f8f8f8'>",
            Marks::default(),
        );
        assert!(glyphs(&out).contains("hello"));
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        assert!(
            !colours.contains(&0xf8_f8f8) && !colours.contains(&0xcc_cccc),
            "{colours:x?}"
        );
        assert!(colours.contains(&CONTROL_FRAME), "{colours:x?}");
    }

    /// A translucent box is blended over its nearest opaque ancestor's
    /// background, not the canvas.
    #[test]
    fn a_translucent_box_is_blended_over_its_ground() {
        let (out, _) = draws(
            "<body style=margin:0><div style=background:#000080>\
             <div style='background:rgba(255,0,0,0.5);height:10px'></div>",
            Marks::default(),
        );
        let red = td_css::values::Color {
            red: 255,
            green: 0,
            blue: 0,
            alpha: 128,
        };
        let over = blend(red, 0x00_0080).unwrap();
        assert_ne!(Some(over), blend(red, PAPER));
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        assert_eq!(colours.last(), Some(&over), "{colours:x?}");
    }

    /// Each glyph's ink and the background it is blended over.
    fn inks(draws: &[Draw]) -> Vec<(char, u32, u32)> {
        draws
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { scalar, style, .. } if scalar != ' ' => {
                    Some((scalar, style.ink, style.background))
                }
                _ => None,
            })
            .collect()
    }

    /// A box of `opacity` shows with what lies in it as one group at its
    /// opacity: its background over the ground outside, and its text
    /// over its background, the two then over that ground, so black
    /// text on red at half shows grey on pink, not darker pink.
    #[test]
    fn opacity_shows_a_box_and_its_content_as_one_group() {
        const BASE: u32 = 0x204060;
        let half = |c: u32| blend(straight(c, 128), BASE).unwrap();
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='opacity:0.5;\
             background:#ff0000;color:#000000;height:20px'>x</div>",
            Marks::default(),
        );
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        assert_eq!(colours, [BASE, half(0xff0000)], "{colours:x?}");
        assert_eq!(inks(&out), [('x', half(0), half(0xff0000))]);
        // A border within the group shows at its opacity too.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='opacity:0.5;\
             border:2px solid #00ff00;height:20px'></div>",
            Marks::default(),
        );
        assert!(fills(&out).iter().any(|&(_, c)| c == half(0x00ff00)));
        assert!(!fills(&out).iter().any(|&(_, c)| c == 0x00ff00));
        // Nested groups multiply, the text over the page's ground.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style=opacity:0.5>\
             <div style=opacity:0.5><p style='margin:0;color:#ffffff'>y</div></div>",
            Marks::default(),
        );
        let quarter = blend(straight(0xffffff, times(128, 128)), BASE).unwrap();
        assert_eq!(inks(&out), [('y', quarter, BASE)]);
        // An inline background within a group is laid in it: the text on
        // it is over red, the two at half over the page.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style=opacity:0.5>\
             <p style='margin:0;color:#000000'><span style='background:#ff0000'>r</span>",
            Marks::default(),
        );
        assert!(fills(&out).iter().any(|&(_, c)| c == half(0xff0000)));
        assert_eq!(inks(&out), [('r', half(0), half(0xff0000))]);
        // A translucent one too: the text covers it within the group.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style=opacity:0.5>\
             <p style='margin:0;color:#000000'>\
             <span style='background:rgba(255,0,0,0.5)'>s</span>",
            Marks::default(),
        );
        let o = 128.0 / 255.0;
        let tinted = channels(BASE)
            .iter()
            .zip([(255.0, 16), (0.0, 8), (0.0, 0)])
            .fold(0u32, |out, (b, (red, shift))| {
                let a = 128.0 / 255.0 * o;
                out | ((b * (1.0 - a) + red * a).round() as u32) << shift
            });
        assert_eq!(inks(&out), [('s', half(0), tinted)]);
        // Wholly transparent, nothing of it is drawn.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='opacity:0;\
             background:#ff0000;height:20px'>z</div>",
            Marks::default(),
        );
        assert!(fills(&out).iter().all(|&(_, c)| c == BASE));
        assert_eq!(glyphs(&out), "");
    }

    /// An inline box's opacity fades its text and its background; groups
    /// nest however deep, each laid over the backgrounds within the one
    /// outside it.
    #[test]
    fn inline_and_deep_opacity_still_fade() {
        const BASE: u32 = 0x204060;
        let (out, _) = draws(
            "<body style='margin:0;background:#204060;color:#ffffff'><p style=margin:0>a\
             <span style=opacity:0.5>b<span style='background:#000000'>c</span></span>",
            Marks::default(),
        );
        let inks = inks(&out);
        assert_eq!(inks.first(), Some(&('a', 0xffffff, BASE)));
        let half = |c: u32| blend(straight(c, 128), BASE).unwrap();
        assert_eq!(inks.get(1), Some(&('b', half(0xffffff), BASE)));
        assert!(fills(&out).iter().any(|&(_, c)| c == half(0)));
        // Five groups deep, a background in the fourth: the text is laid
        // over it at the fifth's opacity, and the fourth over the page at
        // the four outer ones', not the background faded with the text.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060;color:#000000'>\
             <div style=opacity:0.5><div style=opacity:0.5><div style=opacity:0.5>\
             <div style='opacity:0.5;background:#ffffff'><div style=opacity:0.5>\
             <p style=margin:0>d",
            Marks::default(),
        );
        let o = 128.0 / 255.0;
        let outer = o * o * o * o;
        let mix = |inside: f64| {
            channels(BASE)
                .iter()
                .zip([16, 8, 0])
                .fold(0u32, |out, (b, shift)| {
                    out | ((b * (1.0 - outer) + inside * outer).round() as u32) << shift
                })
        };
        let grey = 255.0 * (1.0 - o);
        assert_eq!(self::inks(&out), [('d', mix(grey), mix(255.0))]);
        // Ten deep, with no background, the text at their product.
        let (out, _) = draws(
            &format!(
                "<body style='margin:0;background:#204060;color:#ffffff'>{}<p>e",
                "<div style=opacity:0.5>".repeat(10)
            ),
            Marks::default(),
        );
        let faint = o.powi(10);
        let base = channels(BASE);
        let ink = [0, 1, 2]
            .iter()
            .zip([16, 8, 0])
            .fold(0u32, |out, (&i, shift)| {
                out | ((base[i] * (1.0 - faint) + 255.0 * faint).round() as u32) << shift
            });
        assert_eq!(self::inks(&out), [('e', ink, BASE)]);
    }

    /// Lines and markers are culled by their glyphs' ink, drawn from
    /// td-ui's `top_at` down its line box at their size, which a tight or
    /// overlapping `line-height` makes pass td-layout's line box: what a
    /// paint of the whole page draws over the pane, a culled one draws,
    /// at either edge, at several sizes, and few more.
    #[test]
    fn culled_lines_draw_every_glyph_whose_ink_meets_the_pane() {
        let mut measure = measure(WANT);
        let height = i64::from(measure.metrics().line().height);
        let glyphs_in = |laid: &Laid, frame: &Frame, measure: &mut Measure| {
            let mut out = Vec::new();
            let memory = Budget::new(64 << 20).unwrap();
            let painted = paint(
                laid,
                measure,
                frame,
                frame.pane,
                &Marks::default(),
                &mut Scratch::new(&memory),
                &mut |d| {
                    if let Primitive::Glyph { x, y, scalar, .. } = d.primitive {
                        out.push((y, x, scalar));
                    }
                },
            );
            assert!(!painted.cut);
            out.sort_unstable();
            out
        };
        let mut pages = Vec::new();
        for size in ["8px", "16px", "30px"] {
            for line_height in ["0", "2px", "8px", "1", "1.2"] {
                pages.push(format!(
                    "<pre style='margin:0;font-size:{size};line-height:{line_height}'>{}</pre>",
                    "abcd\n".repeat(200)
                ));
            }
            pages.push(format!(
                "<style>p{{margin:0 0 -6px;line-height:4px;font-size:{size}}}</style>{}",
                "<p>abcd".repeat(200)
            ));
            pages.push(format!(
                "<ul style='margin:0;line-height:2px;font-size:{size}'>{}</ul>",
                "<li>ab".repeat(200)
            ));
        }
        for page in &pages {
            let laid = laid(page);
            let end = laid.lines().last().map_or(0, |l| (l.y + l.height) as i64);
            let mut any = false;
            // Past the top edge, centred, and the page's end past the bottom.
            for y in [-100, 150 - end / 2, 290 - end] {
                let scrolled = Frame { y, ..frame() };
                let drawn = glyphs_in(&laid, &scrolled, &mut measure);
                let whole = Frame {
                    pane: Rect {
                        height: 1 << 20,
                        y: -(1 << 19),
                        ..frame().pane
                    },
                    ..scrolled
                };
                let pane = frame().pane;
                let meets = |&(y, _, _): &(i64, i64, char)| {
                    y < pane.y + i64::from(pane.height) && y + height > pane.y
                };
                let all = glyphs_in(&laid, &whole, &mut measure);
                let wanted: Vec<_> = all.iter().filter(|g| meets(g)).collect();
                let seen: Vec<_> = drawn.iter().filter(|g| meets(g)).collect();
                assert_eq!(seen, wanted, "{} at {y}", &page[..60]);
                // Past them, the lines whose boxes meet it, a few at each
                // edge.
                assert!(drawn.len() - seen.len() <= 16, "{} at {y}", &page[..60]);
                any |= !wanted.is_empty();
            }
            assert!(any, "{}", &page[..60]);
        }
    }

    /// A list marker is drawn on its item's first line's baseline,
    /// td-layout's absolute `MarkerFragment::baseline`, however far down
    /// the page.
    #[test]
    fn markers_are_drawn_on_their_items_baselines() {
        let (out, _) = draws(
            "<ul style=margin:0>\
             <li>a<li>b<li>c<li>d<li>e<li>f<li>g<li>h<li>i<li>j",
            Marks::default(),
        );
        let mut tops: Vec<(char, i64)> = Vec::new();
        for d in &out {
            if let Primitive::Glyph { y, scalar, .. } = d.primitive {
                tops.push((scalar, y));
            }
        }
        let bullets: Vec<i64> = tops.iter().filter(|g| g.0 == '•').map(|g| g.1).collect();
        let letters: Vec<i64> = tops
            .iter()
            .filter(|g| g.0 != '•' && g.0 != ' ')
            .map(|g| g.1)
            .collect();
        assert_eq!(bullets.len(), 10);
        assert_eq!(bullets, letters);
    }

    /// At most `MAX_STACKED` glyphs are drawn at one pen in a line, across
    /// the fragments td-layout splits a long run into.
    #[test]
    fn glyphs_stacked_at_one_pen_are_bounded_across_a_line_s_fragments() {
        let page = format!(
            "<pre style='margin:0;letter-spacing:-100px'>x{}</pre>",
            "a".repeat(2 * td_layout::MAX_FRAGMENT_SCALARS)
        );
        let laid = laid(&page);
        assert!(laid.lines()[0].fragments.len() > 1);
        let (out, _) = draws(&page, Marks::default());
        assert_eq!(glyphs(&out).chars().count(), MAX_STACKED);
    }

    /// A fixed box, and what it holds, is drawn where the page lies
    /// unscrolled whatever the scroll; an absolute one scrolls away.
    #[test]
    fn a_fixed_box_stays_put_as_the_page_scrolls() {
        let page = |position: &str| {
            laid(&format!(
                "<body style=margin:0><div style='position:{position};top:0;left:0;\
                 width:40px;height:20px;background:#ff0000'>F</div>\
                 <p style='margin:0;height:3000px'>x</p>"
            ))
        };
        let draw = |laid: &Laid| {
            let mut out = Vec::new();
            let memory = Budget::new(64 << 20).unwrap();
            paint(
                laid,
                &mut measure(WANT),
                &Frame { y: -600, ..frame() },
                frame().pane,
                &Marks::default(),
                &mut Scratch::new(&memory),
                &mut |d| out.push(d),
            );
            out
        };
        let fixed = draw(&page("fixed"));
        let red = fixed[fill_at(&fixed, 0xff0000)].clip;
        assert_eq!((red.y, red.height), (0, 20));
        let glyph = |out: &[Draw]| {
            out.iter().find_map(|d| match d.primitive {
                Primitive::Glyph { scalar: 'F', y, .. } => Some(y),
                _ => None,
            })
        };
        assert!(glyph(&fixed).is_some_and(|y| (0..20).contains(&y)));
        let absolute = draw(&page("absolute"));
        assert!(!fills(&absolute).iter().any(|&(_, c)| c == 0xff0000));
        assert_eq!(glyph(&absolute), None);
        // A positioned box in it that makes no context stays put with
        // it, and pins nothing of the page around it, which scrolls.
        let menu = laid(
            "<body style=margin:0><div style='position:fixed;top:0;left:0;\
             width:40px;height:20px;background:#ff0000'>\
             <div style='position:relative'>F</div></div>\
             <div style=height:610px></div>\
             <div style='height:20px;background:#00ff00'></div>\
             <p style='margin:0;height:3000px'>x</p>",
        );
        let out = draw(&menu);
        let green = out[fill_at(&out, 0x00ff00)].clip;
        assert_eq!((green.y, green.height), (10, 20));
        assert!(glyph(&out).is_some_and(|y| (0..20).contains(&y)));
    }

    /// Of a chunk of lines meeting the damage, only those whose ink can
    /// meet it are visited and drawn, not the chunk's lines above or
    /// below it.
    #[test]
    fn only_the_lines_meeting_the_damage_are_drawn() {
        let laid = laid(&format!(
            "<pre style='margin:0;line-height:10px'>{}</pre>",
            "xxxxxxxxxx\n".repeat(64)
        ));
        // Lines 60 to 63 at the pane's top.
        let at = Frame { y: -600, ..frame() };
        let mut glyphs = 0;
        let memory = Budget::new(64 << 20).unwrap();
        paint(
            &laid,
            &mut measure(WANT),
            &at,
            frame().pane,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d| {
                if let Primitive::Glyph { .. } = d.primitive {
                    glyphs += 1;
                }
            },
        );
        // The four, and a line on either side its ink may reach from.
        assert!((40..=60).contains(&glyphs), "{glyphs}");
    }

    /// The boxes of a chunk meeting the damage that do not meet it are
    /// passed by, not visited: with them, the lines visited after them
    /// pass `MAX_PAINT`, and the text after those is drawn.
    #[test]
    fn boxes_beside_the_damage_are_passed_by() {
        let unit = format!(
            "<div style='height:2000px;margin-bottom:-2000px'></div>{}",
            "<div></div>".repeat(31)
        );
        let units = 6_500;
        let lines = 70_000;
        assert!(32 * units + lines > MAX_PAINT);
        let page = format!(
            "<style>body,div{{margin:0}}</style>{}<pre style=line-height:0>{}hello",
            unit.repeat(units),
            " \n".repeat(lines)
        );
        let (out, painted) = draws(&page, Marks::default());
        assert!(!painted.cut);
        assert_eq!(glyphs(&out), "hello");
    }

    /// A line's fragments wholly before its clip are passed by their x,
    /// so it replays at most td-layout's `MAX_FRAGMENT_SCALARS` before
    /// the clip: lines whose scalars together pass `MAX_PAINT_WORK`,
    /// scrolled to their ends, are painted whole. Lines laid on one
    /// another, each replaying that much to meet the clip, are still cut.
    #[test]
    fn wide_lines_scrolled_to_their_ends_paint_whole_and_stacked_ones_are_cut() {
        let paint_right = |page: &str| {
            let laid = laid(page);
            let width = laid.lines().iter().map(|l| l.width).fold(0.0, f64::max) as i64;
            let at = Frame {
                x: 400 - width,
                ..frame()
            };
            let mut drawn = String::new();
            let memory = Budget::new(64 << 20).unwrap();
            let painted = paint(
                &laid,
                &mut measure(WANT),
                &at,
                frame().pane,
                &Marks::default(),
                &mut Scratch::new(&memory),
                &mut |d| {
                    if let Primitive::Glyph { scalar, .. } = d.primitive {
                        drawn.push(scalar);
                    }
                },
            );
            (painted, drawn)
        };
        let long = 60_000;
        let lines = MAX_PAINT_WORK / long + 2;
        let wide = format!(
            "<pre style='margin:0;line-height:10px'>{}</pre>",
            format!("{}z\n", "a".repeat(long - 1)).repeat(lines)
        );
        let (painted, drawn) = paint_right(&wide);
        assert!(!painted.cut);
        assert_eq!(drawn.matches('z').count(), lines);
        let most = td_layout::MAX_FRAGMENT_SCALARS;
        let stacked = format!(
            "<pre style='margin:0;line-height:0'>{}</pre>",
            format!("{}z\n", " ".repeat(2 * most - 1)).repeat(MAX_PAINT_WORK / most + 64)
        );
        let (painted, drawn) = paint_right(&stacked);
        assert!(painted.cut);
        assert!(drawn.matches('z').count() < MAX_PAINT_WORK / most);
    }

    /// Grounds asked for in any order are the nearest opaque ancestor's,
    /// and asked for in tree order a paint steps through each geometry
    /// once; inline tints the same.
    #[test]
    fn grounds_and_tints_are_walked_once_a_paint_in_tree_order() {
        // A debug build's frames laying 200 nested blocks want more than
        // a test thread's stack.
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(grounds_and_tints_walked)
            .unwrap()
            .join()
            .unwrap();
    }

    fn grounds_and_tints_walked() {
        let mut page = String::from("<style>*{margin:0}</style>");
        for n in 0..200 {
            page.push_str(match n % 7 {
                0 => "<div style=background:#000010>",
                3 => "<div style='background:rgba(0,0,0,0.5)'>",
                _ => "<div>",
            });
            for _ in 0..3 {
                page.push_str(match n % 5 {
                    0 => "<p style=background:#100000></p>",
                    _ => "<p></p>",
                });
            }
        }
        let laid = laid(&page);
        let canvas = canvas(&laid, 1.0).0;
        let walked = |at: u32| {
            let mut at = Some(at);
            while let Some(here) = at {
                if let Some(c) = laid
                    .geometry(here)
                    .and_then(|g| laid.styled().style(g.style))
                    .and_then(|s| colour_of(s, Property::BackgroundColor))
                    .filter(|c| c.alpha == 255)
                {
                    let c = rgb(c);
                    return c;
                }
                at = laid.parent(here);
            }
            canvas
        };
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let mut grounds = Chain::new(Ground::of(canvas));
        let painted = laid.painted();
        assert!(painted.len() > 800);
        for &at in painted {
            let ground = ground_of(&mut p, &mut grounds, &laid, Some(at), canvas);
            assert_eq!(ground, Some(Ground::of(walked(at))));
        }
        // Each a step to its parent, held.
        assert_eq!(p.worked, painted.len());
        let mut grounds = Chain::new(Ground::of(canvas));
        for &at in painted.iter().rev() {
            let ground = ground_of(&mut p, &mut grounds, &laid, Some(at), canvas);
            assert_eq!(ground, Some(Ground::of(walked(at))));
        }
        // 200 spans deep, translucent and opaque, each over a fragment.
        let mut page = String::from("<p style=margin:0>");
        for n in 0..200 {
            page.push_str(match n % 9 {
                0 => "<span style=background:#000010>a",
                4 => "<span style='background:rgba(255,0,0,0.5)'>b",
                _ => "<span>c",
            });
        }
        let inline = crate::page::tests::laid(&page);
        let styled = inline.styled();
        let mut p = painter(&mut sink);
        let mut tints = Chain::new(Tint::CLEAR);
        let mut fragments = 0;
        for line in inline.lines() {
            for f in line.fragments.iter() {
                let index = styled.box_of(f.node).unwrap();
                let tint = inline_tint(&mut p, &mut tints, styled, index).unwrap();
                // As the backgrounds walked up from the innermost.
                let mut want = Tint::CLEAR;
                let mut chain = Vec::new();
                let mut at = styled.node_of(index).unwrap().parent;
                while let Some(id) = at {
                    let b = styled.node_of(id.index()).unwrap();
                    if b.kind != td_layout::BoxKind::Inline {
                        break;
                    }
                    chain.push(b.style);
                    at = b.parent;
                }
                for style in chain.iter().rev() {
                    if let Some(c) =
                        colour_of(styled.style(*style).unwrap(), Property::BackgroundColor)
                    {
                        want = want.with(c);
                    }
                }
                assert_eq!(tint.over(0x123456), want.over(0x123456));
                fragments += 1;
            }
        }
        assert_eq!(fragments, 200);
        // Each span a step, and the first the block's ancestors.
        assert!((200..210).contains(&p.worked), "{}", p.worked);
    }

    #[test]
    fn a_fill_under_a_later_one_that_covers_it_is_not_drawn() {
        // Every box at one place, each covering the last.
        let page = format!(
            "<style>body{{margin:0}}div{{height:3000px;margin-bottom:-3000px;\
             background:#123456}}</style>{}",
            "<div></div>".repeat(200)
        );
        let (out, painted) = draws(&page, Marks::default());
        assert!(!painted.cut);
        assert_eq!(fills(&out), [(frame().pane, 0x123456)]);
        assert_eq!(painted.pixels, 400 * 300);
        // Borders the same: each side drawn once.
        let page = format!(
            "<style>body{{margin:0}}div{{height:3000px;margin-bottom:-3020px;\
             border:10px solid #654321}}</style>{}",
            "<div></div>".repeat(200)
        );
        let (out, painted) = draws(&page, Marks::default());
        assert!(!painted.cut);
        let sides = fills(&out).iter().filter(|&&(_, c)| c == 0x654321).count();
        assert_eq!(sides, 3, "{:?}", fills(&out));
        // What a fill does not wholly cover is drawn.
        let mut out = Vec::new();
        let mut sink = |d| out.push(d);
        let mut p = painter(&mut sink);
        p.fill(dot(0, 0), 1, frame().pane);
        p.fill(dot(1, 0), 2, frame().pane);
        p.fill(
            Rect {
                x: 1,
                y: 0,
                width: 5,
                height: 5,
            },
            3,
            frame().pane,
        );
        p.finish();
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        assert_eq!(colours, [1, 3]);
    }

    #[test]
    fn past_held_fills_the_oldest_is_drawn_first() {
        let mut out = Vec::new();
        let mut sink = |d| out.push(d);
        let mut p = painter(&mut sink);
        for n in 0..HELD as i64 + 3 {
            p.fill(dot(n, 0), n as u32, frame().pane);
        }
        assert_eq!(p.holding, HELD);
        p.finish();
        let colours: Vec<u32> = fills(&out).iter().map(|&(_, c)| c).collect();
        assert_eq!(colours, (0..HELD as u32 + 3).collect::<Vec<_>>());
    }

    #[test]
    fn a_line_s_glyphs_stop_at_its_box_s_clip() {
        let (out, painted) = draws(
            &format!(
                "<body style=margin:0><div style='width:40px;overflow:hidden;\
                 white-space:nowrap'>{}",
                "a".repeat(200)
            ),
            Marks::default(),
        );
        assert!(!painted.cut);
        let drawn: Vec<(i64, Rect)> = out
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { x, .. } => Some((x, d.clip)),
                _ => None,
            })
            .collect();
        let em = i64::from(font_style().size.pixels(Scale::default()));
        assert!(drawn.len() >= 5, "{drawn:?}");
        for &(x, clip) in &drawn {
            assert!(x <= 40 + em, "{x}");
            assert!(clip.x + i64::from(clip.width) <= 40);
        }
    }

    #[test]
    fn a_find_match_on_a_dark_page_is_drawn_in_the_theme_s_ink_on_its_ground() {
        let page = "<body style='background:#000;color:#fff'><p>abc";
        let laid = laid(page);
        let f = &laid.lines()[0].fragments[0];
        let b = text::Place::new(&laid, f.node, f.range.start + 1);
        let c = text::Place::new(&laid, f.node, f.range.start + 2);
        let hits = [Hit { start: b, end: c }];
        let (out, _) = draws(
            page,
            Marks {
                hits: &hits,
                ..Marks::default()
            },
        );
        let inks: Vec<(char, u32, u32)> = out
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { scalar, style, .. } => {
                    Some((scalar, style.ink, style.background))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            inks,
            [
                ('a', 0xffffff, 0),
                ('b', INK, INACTIVE_SELECTION),
                ('c', 0xffffff, 0)
            ]
        );
        assert!(fills(&out).iter().any(|&(_, c)| c == INACTIVE_SELECTION));
    }

    #[test]
    fn the_canvas_is_the_root_s_background_else_the_body_s() {
        let canvas_of = |page: &str| canvas(&laid(page), 1.0).0;
        assert_eq!(canvas_of("<p>x"), PAPER);
        assert_eq!(canvas_of("<body style=background:#333333>"), 0x333333);
        assert_eq!(
            canvas_of("<html style=background:#111111><body style=background:#333333>"),
            0x111111
        );
        // A box shown before the body is not the body.
        assert_eq!(
            canvas_of(
                "<head style='display:block;background:#222222'><title>t</title></head>\
                 <body style=background:#333333>"
            ),
            0x333333
        );
        assert_eq!(
            canvas_of("<head style='display:block;background:#222222'></head><p>x"),
            PAPER
        );
    }

    #[test]
    fn every_inline_ancestor_s_background_shows_through_the_translucent_ones() {
        // Ten transparent spans inside an opaque one: the opaque one shows.
        let page = format!(
            "<p style=margin:0><span style=background:#ff0000>{}x",
            "<span style=background:transparent>".repeat(10)
        );
        let (out, _) = draws(&page, Marks::default());
        assert!(fills(&out).iter().any(|&(_, c)| c == 0xff0000));
        let ground = out.iter().find_map(|d| match d.primitive {
            Primitive::Glyph { style, .. } => Some(style.background),
            _ => None,
        });
        assert_eq!(ground, Some(0xff0000));
        // A translucent one over an opaque one, as blended in turn.
        let page = "<p style=margin:0><span style=background:#0000ff>\
                    <span style='background:rgba(255,0,0,0.5)'>x";
        let (out, _) = draws(page, Marks::default());
        let red = td_css::values::Color {
            red: 255,
            green: 0,
            blue: 0,
            alpha: 128,
        };
        let want = blend(red, 0x0000ff).unwrap();
        assert!(fills(&out).iter().any(|&(_, c)| c == want), "{want:06x}");
        // None, no fill.
        let plain = laid("<p>x");
        let index = plain
            .styled()
            .box_of(plain.lines()[0].fragments[0].node)
            .unwrap();
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let mut tints = Chain::new(Tint::CLEAR);
        let tint = inline_tint(&mut p, &mut tints, plain.styled(), index).unwrap();
        assert_eq!(tint.over(0x123456), None);
    }

    /// The colour a paint leaves at pixel (`x`, `y`): the last fill
    /// over it.
    fn pixel(draws: &[Draw], x: i64, y: i64) -> Option<u32> {
        fills(draws)
            .iter()
            .rev()
            .find(|(clip, _)| clip.contains(x, y))
            .map(|&(_, c)| c)
    }

    /// Whether `c` lies between `a` and `b` in each channel.
    fn between(c: u32, a: u32, b: u32) -> bool {
        [16, 8, 0].iter().all(|&shift| {
            let (c, a, b) = ((c >> shift) & 255, (a >> shift) & 255, (b >> shift) & 255);
            c >= a.min(b) && c <= a.max(b)
        })
    }

    /// A rounded box's background fills its rounded border edge: its
    /// corners show the ground, the pixels its curves cross are mixed
    /// between the two, and its inside and straight edges are its colour.
    #[test]
    fn a_rounded_background_is_cut_to_its_corners() {
        const BASE: u32 = 0x204060;
        const RED: u32 = 0xff0000;
        let (out, painted) = draws(
            "<body style='margin:0;background:#204060'><div style='width:40px;\
             height:20px;background:#ff0000;border-radius:10px'></div>",
            Marks::default(),
        );
        assert!(!painted.cut);
        // The corner pixels lie outside the circle, its centre (10, 10).
        for (x, y) in [(0, 0), (39, 0), (0, 19), (39, 19)] {
            assert_eq!(pixel(&out, x, y), Some(BASE), "({x}, {y})");
        }
        for (x, y) in [(5, 5), (10, 0), (20, 10), (1, 10), (38, 10), (34, 14)] {
            assert_eq!(pixel(&out, x, y), Some(RED), "({x}, {y})");
        }
        // The curve crosses (3, 2): partly covered, mixed.
        let mixed = pixel(&out, 3, 2).unwrap();
        assert!(mixed != RED && mixed != BASE && between(mixed, BASE, RED));
        // The row of (3, 2) mixes each pixel the curve crosses and fills
        // what lies within it at once.
        let row: Vec<_> = fills(&out)
            .into_iter()
            .filter(|(clip, _)| clip.y == 2 && clip.height == 1)
            .collect();
        assert!(row.iter().any(|&(clip, c)| c == RED && clip.width >= 20));
        // 50% of a 40 by 20 box is an ellipse: its top centre is filled,
        // the pixels well inside its corners are not.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='width:40px;\
             height:20px;background:#ff0000;border-radius:50%'></div>",
            Marks::default(),
        );
        assert_eq!(pixel(&out, 20, 0), Some(RED));
        assert_eq!(pixel(&out, 20, 10), Some(RED));
        assert_eq!(pixel(&out, 2, 2), Some(BASE));
        assert_eq!(pixel(&out, 37, 17), Some(BASE));
    }

    /// A rounded border fills the ring between its rounded edges, each
    /// side in its colour, joined at a corner's diagonal; without a
    /// background its inside is not filled.
    #[test]
    fn a_rounded_border_is_a_ring_of_its_sides() {
        const BASE: u32 = 0x204060;
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='width:32px;\
             height:32px;border:4px solid;border-color:#00ff00 #0000ff #ff00ff #ffff00;\
             border-radius:12px'></div>",
            Marks::default(),
        );
        // Each side in its colour.
        assert_eq!(pixel(&out, 20, 1), Some(0x00ff00));
        assert_eq!(pixel(&out, 38, 20), Some(0x0000ff));
        assert_eq!(pixel(&out, 20, 38), Some(0xff00ff));
        assert_eq!(pixel(&out, 1, 20), Some(0xffff00));
        // Inside the padding edge only the page's ground: no fill of
        // the box's.
        assert_eq!(pixel(&out, 20, 20), Some(BASE));
        assert!(!fills(&out)
            .iter()
            .any(|&(clip, c)| c == BASE && clip.contains(20, 20) && clip.width < 400));
        assert_eq!(pixel(&out, 0, 0), Some(BASE));
        // The inner corner is rounded too, its radius 8: the pixel just
        // inside the inner box's corner is border, mixed or whole.
        let inner = pixel(&out, 5, 5).unwrap();
        assert_ne!(inner, BASE);
        // In a corner each side takes the ring on its side of the line
        // from the outer corner through the inner one, its curved part
        // too.
        assert_eq!(pixel(&out, 7, 3), Some(0x00ff00));
        assert_eq!(pixel(&out, 3, 7), Some(0xffff00));
        assert_eq!(pixel(&out, 6, 4), Some(0x00ff00));
        assert_eq!(pixel(&out, 4, 6), Some(0xffff00));
        assert_eq!(pixel(&out, 33, 4), Some(0x00ff00));
        assert_eq!(pixel(&out, 35, 6), Some(0x0000ff));
        assert_eq!(pixel(&out, 35, 33), Some(0x0000ff));
        assert_eq!(pixel(&out, 33, 35), Some(0xff00ff));
    }

    /// A rounded box's rows are each charged the spans they sample, and
    /// one that draws nothing is not painted at all.
    #[test]
    fn rounded_rows_are_charged_their_spans() {
        let shape = |filled, side| rounded::Rounded {
            outer: [0.0, 0.0, 100.0, 200.0],
            radii: [(50.0, 100.0); 4],
            inner: [2.0, 2.0, 98.0, 198.0],
            inner_radii: [(48.0, 98.0); 4],
            ground: 0x204060,
            background: 0xff0000,
            filled,
            sides: [side; 4],
            parted: false,
            picture: None,
            beneath: None,
            shade: None,
        };
        let worked = |shape: &rounded::Rounded| {
            let mut sink = |_| {};
            let mut p = painter(&mut sink);
            rounded::paint(&mut p, shape, frame().pane);
            p.worked
        };
        // 200 rows, each in a corner: 33 units a row, its 32 spans.
        let filled = worked(&shape(true, 0x00ff00));
        assert!(filled >= 200 * 33, "{filled}");
        assert_eq!(worked(&shape(false, 0x204060)), 0);
        assert!(worked(&shape(false, 0x00ff00)) >= 200 * 33);
    }

    /// A rounded box is painted a row at a time only where its corners
    /// are: between them its rows are one fill each part, and rows past
    /// the pane are not visited, however tall the box.
    #[test]
    fn a_tall_rounded_box_paints_only_the_rows_shown() {
        let (out, painted) = draws(
            "<body style='margin:0;background:#204060'><div style='width:40px;\
             height:100000px;background:#ff0000;border:2px solid #00ff00;\
             border-radius:6px'></div>",
            Marks::default(),
        );
        assert!(!painted.cut);
        // Rows 0 to 6 a few fills each, then one band of three.
        assert!(fills(&out).len() < 120, "{}", fills(&out).len());
        assert!(fills(&out)
            .iter()
            .any(|&(clip, c)| c == 0xff0000 && clip.height > 200));
    }

    #[test]
    fn a_fitted_picture_moves_inside_its_clipped_link() {
        let markup =
            "<body style=margin:0><div id=port style='height:16px;width:100px;overflow:auto'>\
            <div style='height:60px'></div><a href=x><img src=a width=20 height=20></a></div>";
        let term = Budget::new(16 << 20).unwrap();
        let (draws, image) = picture_draws_with(
            markup,
            square_picture(&term),
            &term,
            |_| {},
            |page| {
                let port = page
                    .geometry_of(page.tree().target("port").unwrap())
                    .unwrap();
                assert!(page.scroll_box(port, 0.0, 60.0));
            },
        );
        assert!(image.y < 16 && image.y >= 0);
        let clip = draws
            .iter()
            .find(|d| matches!(d.primitive, Primitive::Image { .. }))
            .unwrap()
            .clip;
        assert_eq!(clip.y + i64::from(clip.height), 16);
    }

    /// A picture in a box with rounded corners is cut to them: what lies
    /// outside the box covers its corners, the pixels the curve crosses
    /// mixing the two, and its inside is left to the picture, block-level
    /// or in a line alike.
    /// `markup`'s draws, its one `img` given a 20 px square opaque green
    /// picture, from the picture's draw on, and the picture's box.
    fn picture_draws(markup: &str) -> (Vec<Draw>, Rect) {
        let term = Budget::new(16 << 20).unwrap();
        picture_draws_with(markup, square_picture(&term), &term, |_| {}, |_| {})
    }

    fn square_picture(term: &Budget) -> crate::inline::Inline {
        use crate::inline::Inline;
        use crate::memory::Resident;
        use td_pixels::Fitted;
        let bgra = [0u8, 255, 0, 255].repeat(400);
        let charge = term.charge(bgra.len()).unwrap();
        let capacity = bgra.capacity();
        let fitted = Fitted {
            width: 20,
            height: 20,
            bgra,
        };
        let picture = Resident::new(fitted, charge, capacity).unwrap();
        Inline::new(picture, (20, 20), None)
    }

    fn picture_draws_with(
        markup: &str,
        inline: crate::inline::Inline,
        term: &Budget,
        inspect: impl FnOnce(&td_pixels::Fitted),
        move_page: impl FnOnce(&mut Laid),
    ) -> (Vec<Draw>, Rect) {
        use crate::inline::{Set, Shown};
        use crate::page::Want;
        use crate::pipeline::tests::{again_of, made, relaid};
        use crate::pipeline::Rung;
        use td_alloc::{BudgetShared, BudgetVec};
        let root = Budget::new(512 << 20).unwrap();
        let made = made(markup, WANT, &root).unwrap();
        let node = made.tree.pictures()[0];
        let mut shown = BudgetVec::new(term).unwrap();
        shown
            .try_push(Shown::new(node, BudgetShared::new(term, inline).unwrap()))
            .unwrap();
        let want = Want {
            pictures: 1,
            ..WANT
        };
        let page = relaid(crate::pipeline::Again {
            pictures: Some(Set::new(shown, term, 32 << 20).unwrap()),
            ..again_of(&made, Rung::Own, None, false, want, &root)
        })
        .unwrap();
        let mut laid = page
            .laid
            .as_ref()
            .unwrap()
            .with_box_scrolling(&root, &[], None)
            .unwrap();
        move_page(&mut laid);
        let mut out = Vec::new();
        paint(
            &laid,
            &mut measure(want),
            &frame(),
            frame().pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |d| out.push(d),
        );
        let image = out
            .iter()
            .position(|d| matches!(d.primitive, Primitive::Image { .. }))
            .unwrap();
        let Primitive::Image { rect, id } = out[image].primitive else {
            panic!("not a picture")
        };
        inspect(laid.fitted_by(id).unwrap().0);
        (out.split_off(image), rect)
    }

    #[test]
    fn object_fit_centres_the_bitmap_and_clips_to_its_box() {
        for (fit, expected, clip) in [
            ("contain", (10, 0, 20, 20), (10, 0, 20, 20)),
            ("cover", (0, -10, 40, 40), (0, 0, 40, 20)),
            ("none", (10, 0, 20, 20), (10, 0, 20, 20)),
            ("scale-down", (10, 0, 20, 20), (10, 0, 20, 20)),
            ("fill", (0, 0, 40, 20), (0, 0, 40, 20)),
        ] {
            let html = format!(
                "<body style='margin:0'><img src=/a.png \
                style='display:block;width:40px;height:20px;object-fit:{fit}'>"
            );
            let (draws, rect) = picture_draws(&html);
            let as_tuple = |r: Rect| (r.x, r.y, r.width, r.height);
            assert_eq!(as_tuple(rect), expected, "{fit}");
            assert_eq!(as_tuple(draws[0].clip), clip, "{fit}");
        }
    }

    #[test]
    fn object_fit_scale_down_only_shrinks_inline_pictures() {
        for (width, height, want) in [(60, 40, 20), (10, 40, 10), (50, 16, 16)] {
            let html = format!(
                "<body style='margin:0'><img src=/a.png \
                style='width:{width}px;height:{height}px;object-fit:scale-down'>"
            );
            let (_, rect) = picture_draws(&html);
            assert_eq!((rect.width, rect.height), (want, want));
            assert_eq!(rect.x, (i64::from(width) - i64::from(want)) / 2);
        }
    }

    /// A picture in a box with rounded corners and a border, or padding
    /// on a background, shows the box's own paint in its corners: the
    /// ring of its border, its background, and the ground only past them.
    #[test]
    fn a_pictures_corners_show_its_box() {
        const BASE: u32 = 0x204060;
        let (after, rect) = picture_draws(
            "<body style='margin:0;background:#204060'><img src=/a.png \
             style='display:block;width:20px;height:20px;border:3px solid #cc0000;\
             border-radius:50%'>",
        );
        assert_eq!((rect.x, rect.y), (3, 3));
        let corner = pixel(&after, 3, 3).unwrap();
        assert!(
            corner != BASE && between(corner, BASE, 0xcc0000),
            "{corner:06x}"
        );
        assert_eq!(pixel(&after, 4, 5), Some(0xcc0000));
        assert_eq!(pixel(&after, 6, 3), Some(0xcc0000));
        assert_eq!(pixel(&after, 13, 13), None);
        let (after, rect) = picture_draws(
            "<body style='margin:0;background:#204060'><img src=/a.png \
             style='display:block;width:20px;height:20px;padding:4px;background:#0000ff;\
             border-radius:50%'>",
        );
        assert_eq!((rect.x, rect.y), (4, 4));
        let corner = pixel(&after, 4, 4).unwrap();
        assert!(
            corner != BASE && between(corner, BASE, 0x0000ff),
            "{corner:06x}"
        );
        assert_eq!(pixel(&after, 5, 6), Some(0x0000ff));
        assert_eq!(pixel(&after, 14, 14), None);
        // With no background, the wedges within the box show the ground,
        // not its shadow, which lies outside it.
        let (after, rect) = picture_draws(
            "<body style='margin:0;background:#204060'><img src=/a.png \
             style='display:block;margin:10px;width:20px;height:20px;padding:4px;\
             border-radius:50%;box-shadow:0 0 0 2px #cccccc'>",
        );
        assert_eq!((rect.x, rect.y), (14, 14));
        assert_eq!(pixel(&after, 15, 16), Some(BASE));
    }

    /// Making a box's shadows is charged though none of them meets the
    /// clip: 32 shadows far above the pane.
    #[test]
    fn shadows_off_the_pane_are_charged_their_making() {
        let caster = shadow::Caster {
            outer: [100.0, -5_000.0, 200.0, -4_900.0],
            radii: [(0.0, 0.0); 4],
        };
        let worked = shadow_work(&[black_shadow(4.0); 32], &caster);
        assert!(worked >= 32 * 3, "{worked}");
    }

    #[test]
    fn a_picture_is_cut_to_its_rounded_corners() {
        const BASE: u32 = 0x204060;
        const GREEN: u32 = 0x00ff00;
        for markup in [
            "<body style='margin:0;background:#204060'><img src=/a.png \
             style='display:block;width:20px;height:20px;border-radius:50%'>",
            "<body style='margin:0;background:#204060'><p style=margin:0><img \
             src=/a.png style='width:20px;height:20px;border-radius:10px'>",
        ] {
            let (after, rect) = picture_draws(markup);
            let after = &after[..];
            let at = |x: i64, y: i64| pixel(after, rect.x + x, rect.y + y);
            // The corners show the page's ground over the picture.
            for (x, y) in [(0, 0), (19, 0), (0, 19), (19, 19)] {
                assert_eq!(at(x, y), Some(BASE), "{markup} ({x}, {y})");
            }
            // Inside, nothing is laid over the picture.
            for (x, y) in [(10, 10), (10, 1), (1, 10), (5, 5)] {
                assert_eq!(at(x, y), None, "{markup} ({x}, {y})");
            }
            // Where the curve crosses a pixel, the two are mixed.
            let mixed = at(3, 2).unwrap();
            assert!(
                mixed != BASE && mixed != GREEN && between(mixed, BASE, GREEN),
                "{markup} {mixed:06x}"
            );
        }
    }

    /// How dark a colour is against `BASE`'s brightest channel: its
    /// distance from it, summed over the channels.
    fn depth(c: u32, base: u32) -> u32 {
        [16, 8, 0]
            .iter()
            .map(|&s| ((c >> s) & 255).abs_diff((base >> s) & 255))
            .sum()
    }

    /// A hard shadow is the box's border edge offset and spread, in its
    /// colour, drawn only outside the box; an inset one draws nothing.
    #[test]
    fn a_hard_shadow_is_the_box_offset_outside_it() {
        const BASE: u32 = 0x204060;
        let (out, painted) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:40px;\
             width:40px;height:20px;box-shadow:5px 5px #000000, inset 9px 9px red'></div>",
            Marks::default(),
        );
        assert!(!painted.cut);
        // The box lies at (40, 40) to (80, 60), its shadow 5 px on.
        assert_eq!(pixel(&out, 82, 62), Some(0));
        assert_eq!(pixel(&out, 50, 64), Some(0));
        assert_eq!(pixel(&out, 84, 45), Some(0));
        for (x, y) in [(60, 50), (79, 59), (90, 50), (42, 62), (82, 42), (86, 66)] {
            assert_eq!(pixel(&out, x, y), Some(BASE), "({x}, {y})");
        }
        assert!(!fills(&out).iter().any(|&(_, c)| c == 0xff0000));
        // Spread grows it each way, here past the box on all sides.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:40px;\
             width:40px;height:20px;box-shadow:0 0 0 3px #000000'></div>",
            Marks::default(),
        );
        for (x, y) in [(38, 38), (81, 61), (60, 37), (37, 50)] {
            assert_eq!(pixel(&out, x, y), Some(0), "({x}, {y})");
        }
        assert_eq!(pixel(&out, 60, 50), Some(BASE));
        assert_eq!(pixel(&out, 36, 50), Some(BASE));
        // The first shadow listed lies on top.
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:40px;\
             width:40px;height:20px;box-shadow:5px 5px #ff0000, 10px 10px #00ff00'></div>",
            Marks::default(),
        );
        assert_eq!(pixel(&out, 82, 62), Some(0xff0000));
        assert_eq!(pixel(&out, 88, 68), Some(0x00ff00));
    }

    /// A blurred shadow fades from about half its colour at the box's
    /// edge to nothing three deviations out, darker nearer.
    #[test]
    fn a_blurred_shadow_fades_away_from_the_box() {
        const BASE: u32 = 0x204060;
        let (out, painted) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:60px;\
             width:40px;height:40px;box-shadow:0 0 20px #000000'></div>",
            Marks::default(),
        );
        assert!(!painted.cut);
        // The box lies at (60, 60) to (100, 100); a deviation is 10 px.
        let shade = |x| pixel(&out, x, 80).map_or(0, |c| depth(c, BASE));
        let near = shade(100);
        assert!(near > depth(0, BASE) * 4 / 10 && near < depth(0, BASE) * 6 / 10);
        assert!(shade(100) > shade(105));
        assert!(shade(105) > shade(112));
        assert!(shade(112) > shade(120));
        assert_eq!(shade(135), 0);
        // Nothing within the box.
        assert_eq!(pixel(&out, 80, 80), Some(BASE));
        // Its corner is rounded by the blur: along the diagonal it fades
        // faster than straight out.
        assert!(pixel(&out, 106, 106).map_or(0, |c| depth(c, BASE)) < shade(106));
    }

    /// A rounded box's shadow follows its corners.
    #[test]
    fn a_rounded_box_casts_a_rounded_shadow() {
        const BASE: u32 = 0x204060;
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:40px;\
             width:40px;height:40px;border-radius:10px;box-shadow:0 0 0 4px #000000'></div>",
            Marks::default(),
        );
        // The spread's corner is a circle of 14 about (50, 50).
        assert_eq!(pixel(&out, 37, 37), Some(BASE));
        assert_eq!(pixel(&out, 60, 37), Some(0));
        assert_eq!(pixel(&out, 37, 60), Some(0));
        assert_eq!(pixel(&out, 41, 41), Some(0));
    }

    #[test]
    fn a_menu_with_layered_shadows_still_paints_its_choices() {
        let (out, painted) = draws(
            "<body style='margin:0'><div style='margin:48px;background:white;\
             width:192px;height:176px;border-radius:12px;\
             box-shadow:0 0 0 1px #40506040,0 6px 12px -3px #2028300a,\
             0 6px 18px #2028301f'>Month<br>Year</div>",
            Marks::default(),
        );
        assert!(!painted.cut);
        assert_eq!(glyphs(&out), "MonthYear");
    }

    #[test]
    fn a_wide_dialog_keeps_its_text_above_a_hard_ring_and_two_blurs() {
        let page = laid(
            "<body style='margin:0'><div style='margin:48px;background:white;\
            width:640px;height:188px;border-radius:12px;\
            box-shadow:0 0 0 1px #40506040,0 6px 12px -3px #2028300a,\
            0 6px 18px #2028301f'>Settings<br>Labels</div>",
        );
        let mut view = frame();
        view.pane.width = 800;
        let memory = Budget::new(64 << 20).unwrap();
        let mut out = Vec::new();
        let painted = paint(
            &page,
            &mut measure(WANT),
            &view,
            view.pane,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d| out.push(d),
        );
        assert!(!painted.cut);
        assert_eq!(glyphs(&out), "SettingsLabels");
    }

    /// Shadows lie one over another, each at its share: two half-black
    /// rings make three quarters, and two soft layers a deeper shade than
    /// either. Where they leave the ground as it is, nothing is filled.
    #[test]
    fn shadows_are_laid_one_over_another() {
        const BASE: u32 = 0x204060;
        let quarter = channels(BASE)
            .iter()
            .zip([16, 8, 0])
            .fold(0u32, |out, (b, s)| out | ((b * 0.25).round() as u32) << s);
        let ring = |shadows: &str| {
            let (out, _) = draws(
                &format!(
                    "<body style='margin:0;background:#204060'><div style='margin:40px;\
                     width:40px;height:20px;box-shadow:{shadows}'></div>"
                ),
                Marks::default(),
            );
            pixel(&out, 38, 50).unwrap()
        };
        let twice = ring("0 0 0 4px rgba(0,0,0,0.5), 0 0 0 4px rgba(0,0,0,0.5)");
        assert!(depth(twice, quarter) <= 3, "{twice:06x}");
        let one = "0 4px 6px -1px rgba(0,0,0,0.3)";
        let two = format!("{one}, 0 2px 4px -2px rgba(0,0,0,0.3)");
        let (single, double) = (ring(one), ring(&two));
        assert!(depth(double, BASE) > depth(single, BASE));
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:60px;\
             width:40px;height:40px;box-shadow:0 0 30px rgba(0,0,0,0.1)'></div>",
            Marks::default(),
        );
        // The canvas and the body's background, and no shadow's fill of
        // the ground.
        let grounds = fills(&out).iter().filter(|&&(_, c)| c == BASE).count();
        assert!(grounds <= 2, "{grounds}");
    }

    /// In a rounded box's corner rows each row leaves out the box's own
    /// extent there, so no row's notch shows the ground; a box of no area
    /// still casts its spread.
    #[test]
    fn a_cell_of_rows_stops_at_the_box() {
        // A 9 px deviation steps rows two at a time from 33: the cell
        // reaching the box's top at 60 stops there.
        const BASE: u32 = 0x204060;
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:60px;\
             width:40px;height:40px;box-shadow:0 0 18px #000000'></div>",
            Marks::default(),
        );
        for x in [60, 75, 99] {
            assert_ne!(pixel(&out, x, 59), Some(BASE), "{x}");
            assert_ne!(pixel(&out, x, 100), Some(BASE), "{x}");
        }
        assert_eq!(pixel(&out, 75, 60), Some(BASE));
    }

    /// A hard shadow follows elliptical corners: beside a pill's ends it
    /// is the ellipse's, not a circle's of the radii's mean.
    #[test]
    fn a_hard_shadow_follows_elliptical_corners() {
        const BASE: u32 = 0x204060;
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:40px;\
             width:200px;height:40px;border-radius:50%;box-shadow:0 4px 0 #000000'></div>",
            Marks::default(),
        );
        // Below the box's bottom left, the shadow's ellipse is centred at
        // (140, 64) with radii 100 by 20: at row 81 it reaches x 92.
        assert_eq!(pixel(&out, 60, 81), Some(BASE));
        assert_eq!(pixel(&out, 140, 82), Some(0));
    }

    /// The work `shadows` cast by `caster` charge on the default frame.
    fn shadow_work(shadows: &[td_css::values::Shadow], caster: &shadow::Caster) -> usize {
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let shade = shadow::Shade::of(&mut p, shadows, 1.0, caster, Ground::of(0x204060)).unwrap();
        shadow::paint(&mut p, &shade, caster, frame().pane);
        p.worked
    }

    fn black_shadow(blur: f64) -> td_css::values::Shadow {
        td_css::values::Shadow {
            x: 0.0,
            y: 0.0,
            blur,
            spread: 0.0,
            color: td_css::values::Color::BLACK,
            inset: false,
        }
    }

    /// Each cell pays for every shadow's share there: two rounded shadows
    /// cost about twice one.
    #[test]
    fn shadows_are_charged_their_shares() {
        let caster = shadow::Caster {
            outer: [100.0, 100.0, 200.0, 200.0],
            radii: [(30.0, 30.0); 4],
        };
        let one = black_shadow(16.0);
        let (single, double) = (
            shadow_work(&[one], &caster),
            shadow_work(&[one, one], &caster),
        );
        assert!(double * 10 > single * 18, "{single} {double}");
        assert!(single > 20_000, "{single}");
    }

    #[test]
    fn a_hard_shadow_leaves_all_four_corner_slots_free() {
        let caster = shadow::Caster {
            outer: [100.0, 100.0, 200.0, 200.0],
            radii: [(20.0, 20.0); 4],
        };
        let shadows = [10.0, 9.0, 8.0, 7.0, 6.0, 0.0].map(black_shadow);
        // Five reaches cut the row twice. Four corners share vertical
        // weights. Each cell has four left ends, a fifth corner
        // sampled directly and one test outside the hard shadow.
        let setup = 3 * 6 + 2 + 3 * 6 + 2 * 5;
        let worked = setup + 4 * 48 + 2 * (4 * 21 + 80 + 1);
        for available in [MAX_PAINT_WORK, worked - 1] {
            let mut out = Vec::new();
            let mut sink = |d| out.push(d);
            let mut p = painter(&mut sink);
            p.worked = MAX_PAINT_WORK - available;
            let shade =
                shadow::Shade::of(&mut p, &shadows, 1.0, &caster, Ground::of(0xffffff)).unwrap();
            shadow::paint(
                &mut p,
                &shade,
                &caster,
                Rect {
                    width: 2,
                    ..dot(110, 98)
                },
            );
            p.flush();
            assert_eq!(p.cut, available < worked);
            if !p.cut {
                assert_eq!(p.worked, worked);
                for x in [110, 111] {
                    let direct = shade.at(x as f64 + 0.5, 98.5);
                    assert_ne!(direct, 0xffffff);
                    assert_eq!(pixel(&out, x, 98), Some(direct));
                }
            }
        }
    }

    /// A rounded box's curve mixes its colour with the shadow beneath it,
    /// not the ground: a focus ring's corner shows no notch of the page.
    #[test]
    fn a_rounded_box_s_curve_lies_over_its_shadow() {
        let (out, _) = draws(
            "<body style='margin:0;background:#ffffff'><div style='margin:40px;width:100px;\
             height:40px;border-radius:8px;background:#ffffff;box-shadow:0 0 0 3px #0000ff'>",
            Marks::default(),
        );
        // Row 42's curve crosses pixels 41 and 42; pixel 40 lies outside.
        assert_eq!(pixel(&out, 40, 42), Some(0x0000ff));
        let crossed = pixel(&out, 42, 42).unwrap();
        assert!(
            crossed >> 16 < 200 && crossed & 0xff == 0xff,
            "{crossed:06x}"
        );
        assert_eq!(pixel(&out, 60, 60), Some(0xffffff));
    }

    /// A box's entry in the index by height spans its shadows that show,
    /// not a transparent one.
    #[test]
    fn only_shadows_that_show_widen_a_box_s_span() {
        let below = |colour: &str| {
            let laid = laid(&format!(
                "<body style='margin:0'><div style='height:20px;box-shadow:0 300px {colour}'>"
            ));
            laid.box_spans().iter().fold(0.0f64, |b, s| b.max(s.below))
        };
        assert!(below("#000000") > 300.0);
        assert!(below("transparent") < 1.0);
    }

    /// A crossed pixel over shadows pays for their shares there too.
    #[test]
    fn a_curve_over_shadows_is_charged_their_shares() {
        let caster = shadow::Caster {
            outer: [0.0, 0.0, 100.0, 200.0],
            radii: [(50.0, 100.0); 4],
        };
        let mut sink = |_| {};
        let mut maker = painter(&mut sink);
        let shade = shadow::Shade::of(
            &mut maker,
            &[black_shadow(16.0)],
            1.0,
            &caster,
            Ground::of(0x204060),
        )
        .unwrap();
        let shape = |shade| rounded::Rounded {
            outer: caster.outer,
            radii: caster.radii,
            inner: caster.outer,
            inner_radii: caster.radii,
            ground: 0x204060,
            background: 0xff0000,
            filled: true,
            sides: [0xff0000; 4],
            parted: false,
            picture: None,
            beneath: None,
            shade,
        };
        let worked = |shape: &rounded::Rounded| {
            let mut sink = |_| {};
            let mut p = painter(&mut sink);
            rounded::paint(&mut p, shape, frame().pane);
            p.worked
        };
        let (bare, shaded) = (worked(&shape(None)), worked(&shape(Some(&shade))));
        assert!(shaded > bare * 2, "{bare} {shaded}");
    }

    /// Each row pays for its setup, each shadow's spans and the sorting of
    /// its cuts, though the box covers every cell it would sample: a box
    /// taller than the pane, rounded 1 px by half its height, so each row
    /// is its own, its hard shadows within it but at its sides.
    #[test]
    fn a_shadows_rows_are_charged_their_setup() {
        let caster = shadow::Caster {
            outer: [-100.0, -100.0, 500.0, 400.0],
            radii: [(1.0, 250.0); 4],
        };
        let one = black_shadow(0.0);
        let shadows = [one; 8];
        let worked = shadow_work(&shadows, &caster);
        // 300 rows, each 2 units and 3 a shadow, and sorting 18 cuts.
        assert!(worked >= 300 * (2 + 3 * 8 + 18), "{worked}");
    }

    #[test]
    fn an_underline_past_the_line_paints_when_only_it_is_damaged() {
        let page=laid("<p style='margin:0;color:#102030;text-decoration:underline;text-underline-offset:40px'>abc");
        let l = &page.lines()[0];
        let y = frame().y(l.y + l.baseline) + 40;
        let damage = Rect {
            x: 0,
            y,
            width: 400,
            height: 1,
        };
        let memory = Budget::new(64 << 20).unwrap();
        let mut painted = false;
        paint(
            &page,
            &mut measure(WANT),
            &frame(),
            damage,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d| {
                painted |= matches!(
                    d.primitive,
                    Primitive::Fill {
                        color: 0x102030,
                        ..
                    }
                ) && d.clip.y == y;
            },
        );
        assert!(painted);
    }

    /// A box whose shadow reaches damage it does not meet is visited for
    /// its shadow.
    #[test]
    fn a_shadow_past_its_box_is_painted_in_damage_beside_it() {
        let laid = laid(
            "<body style='margin:0;background:#204060'><div style='margin:40px;\
             width:40px;height:20px;box-shadow:0 30px #000000'></div>",
        );
        let damage = Rect {
            x: 0,
            y: 70,
            width: 400,
            height: 30,
        };
        let memory = Budget::new(64 << 20).unwrap();
        let mut out = Vec::new();
        paint(
            &laid,
            &mut measure(WANT),
            &frame(),
            damage,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d| out.push(d),
        );
        assert_eq!(pixel(&out, 50, 80), Some(0));
    }

    #[test]
    fn a_corners_rows_each_leave_out_the_box() {
        const BASE: u32 = 0x204060;
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:100px;\
             width:60px;height:60px;border-radius:16px;box-shadow:0 0 64px #000000'></div>",
            Marks::default(),
        );
        // Outside the curve of the top left corner, centre (116, 116).
        for y in 100..116 {
            let dy = 116.0 - (y as f64 + 0.5);
            let edge = 116.0 - (256.0 - dy * dy).max(0.0).sqrt();
            let x = (edge - 1.5).floor() as i64;
            if x >= 100 {
                assert_ne!(pixel(&out, x, y), Some(BASE), "({x}, {y})");
            }
        }
        assert_eq!(pixel(&out, 130, 130), Some(BASE));
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:40px;\
             width:0;height:0;box-shadow:0 0 0 4px #000000'></div>",
            Marks::default(),
        );
        assert_eq!(pixel(&out, 38, 38), Some(0));
    }

    /// However tall the box, a shadow costs the rows shown, its straight
    /// part a band each side, and its falloff a cell at a time.
    #[test]
    fn a_tall_shadow_paints_only_the_rows_shown() {
        let (out, painted) = draws(
            "<body style='margin:0;background:#204060'><div style='margin:60px;\
             width:100px;height:100000px;box-shadow:0 0 40px #000000'></div>",
            Marks::default(),
        );
        assert!(!painted.cut);
        assert!(fills(&out).len() < 1500, "{}", fills(&out).len());
        // The straight part of each side is one band of a cell a column.
        let banded = fills(&out)
            .iter()
            .filter(|&&(clip, c)| c != 0x204060 && clip.height > 150)
            .count();
        assert!(banded >= 2, "{banded}");
    }

    /// The red channel of a colour.
    fn red(c: u32) -> u32 {
        c >> 16 & 255
    }

    /// `markup`'s draws, the box being a `div` at the page's top left.
    fn painted_box(style: &str) -> Vec<Draw> {
        let markup =
            format!("<body style='margin:0;background:#204060'><div style='{style}'></div>");
        let (out, painted) = draws(&markup, Marks::default());
        assert!(!painted.cut, "{style}");
        out
    }

    /// A gradient down the box is a band of rows a level, from its first
    /// colour at the top to its last at the bottom.
    #[test]
    fn a_linear_gradient_runs_along_its_line() {
        let out =
            painted_box("width:50px;height:100px;background:linear-gradient(#000000, #ff0000)");
        let at = |x, y| red(pixel(&out, x, y).unwrap());
        assert!(at(10, 0) <= 4, "{}", at(10, 0));
        assert!(at(10, 99) >= 251, "{}", at(10, 99));
        assert!(at(10, 50).abs_diff(128) <= 3, "{}", at(10, 50));
        for y in 1..100 {
            assert!(at(25, y) >= at(25, y - 1));
        }
        let gradient = fills(&out)
            .into_iter()
            .filter(|&(clip, c)| c != 0x204060 && clip.width == 50)
            .count();
        assert!(gradient <= 130, "{gradient}");
        // Across it, the rows are one band.
        let out = painted_box(
            "width:50px;height:100px;background:linear-gradient(to right, #ff0000, #0000ff)",
        );
        assert!(red(pixel(&out, 0, 10).unwrap()) >= 250);
        assert!(red(pixel(&out, 49, 90).unwrap()) <= 5);
        assert!(fills(&out)
            .iter()
            .all(|&(clip, c)| c == 0x204060 || clip.height == 100));
        // A shared position is a hard edge.
        let out = painted_box(
            "width:40px;height:10px;\
             background:linear-gradient(to right, #ff0000 50%, #0000ff 50%)",
        );
        assert_eq!(pixel(&out, 19, 5), Some(0xff0000));
        assert_eq!(pixel(&out, 20, 5), Some(0x0000ff));
        // At an angle: 45deg rises toward the top right.
        let out = painted_box(
            "width:40px;height:40px;background:linear-gradient(45deg, #000000, #ff0000)",
        );
        let at = |x, y| red(pixel(&out, x, y).unwrap());
        assert!(at(0, 39) <= 10, "{}", at(0, 39));
        assert!(at(39, 0) >= 245, "{}", at(39, 0));
        assert!(at(0, 0).abs_diff(128) <= 8 && at(39, 39).abs_diff(128) <= 8);
        assert!(at(10, 30) < at(20, 20) && at(20, 20) < at(30, 10));
    }

    /// A hint moves the middle colour to it; a repeating gradient
    /// repeats its stops along the line.
    #[test]
    fn hints_and_repeating_gradients() {
        let out = painted_box(
            "width:100px;height:10px;\
             background:linear-gradient(to right, #000000, 10%, #ff0000)",
        );
        let at = |x| red(pixel(&out, x, 5).unwrap());
        assert!(at(9).abs_diff(128) <= 16, "{}", at(9));
        assert!(at(50) > 200);
        // A stop goes no further back than a hint before it.
        let out = painted_box(
            "width:100px;height:10px;\
             background:linear-gradient(to right, #000000, 60%, #ff0000 40%)",
        );
        assert_eq!(pixel(&out, 50, 5), Some(0));
        assert_eq!(pixel(&out, 70, 5), Some(0xff0000));
        // A stop with no position lies half way between its neighbours.
        let out = painted_box(
            "width:100px;height:10px;\
             background:linear-gradient(to right, #000000, #ff0000, #000000 80%)",
        );
        let at = |x| red(pixel(&out, x, 5).unwrap());
        assert!(at(40) >= 250, "{}", at(40));
        assert!(at(20).abs_diff(128) <= 8, "{}", at(20));
        assert!(at(90) <= 2);
        let out = painted_box(
            "width:60px;height:10px;background:repeating-linear-gradient(to right, \
             #ff0000 0 10px, #0000ff 10px 20px)",
        );
        for (x, colour) in [
            (5, 0xff0000),
            (15, 0x0000ff),
            (25, 0xff0000),
            (55, 0x0000ff),
        ] {
            assert_eq!(pixel(&out, x, 5), Some(colour), "{x}");
        }
    }

    /// A radial gradient spreads from its centre to its ending shape and
    /// holds its last colour past it.
    #[test]
    fn a_radial_gradient_spreads_from_its_centre() {
        let out = painted_box(
            "width:40px;height:40px;\
             background:radial-gradient(circle 20px at 20px 20px, #ff0000, #000000)",
        );
        let at = |x, y| red(pixel(&out, x, y).unwrap());
        assert!(at(20, 20) >= 245);
        assert!(at(39, 20) <= 12, "{}", at(39, 20));
        assert_eq!(pixel(&out, 0, 0), Some(0));
        assert!(at(10, 20).abs_diff(128) <= 8, "{}", at(10, 20));
        assert!(at(19, 10).abs_diff(at(10, 19)) <= 2);
        // An ellipse's farthest corner by default: the corners are its
        // last colour, the centre its first.
        let out =
            painted_box("width:80px;height:40px;background:radial-gradient(#ff0000, #000000)");
        assert!(red(pixel(&out, 40, 20).unwrap()) >= 245);
        assert!(red(pixel(&out, 0, 0).unwrap()) <= 10);
    }

    /// A gradient lies within the padding edge, rounded with it, over
    /// the background colour, which a translucent one lets through.
    #[test]
    fn a_gradient_lies_over_the_colour_within_the_padding_edge() {
        let out = painted_box(
            "width:40px;height:40px;background:#0000ff \
             linear-gradient(rgba(255,0,0,0.5), rgba(255,0,0,0.5))",
        );
        assert_eq!(pixel(&out, 20, 20), Some(0x80007f));
        let out = painted_box(
            "width:40px;height:40px;border-radius:20px;\
             background:linear-gradient(#ff0000, #ff0000)",
        );
        assert_eq!(pixel(&out, 0, 0), Some(0x204060));
        assert_eq!(pixel(&out, 20, 20), Some(0xff0000));
        let out = painted_box(
            "width:40px;height:40px;border:5px solid #00ff00;\
             background:linear-gradient(#ff0000, #ff0000)",
        );
        assert_eq!(pixel(&out, 2, 20), Some(0x00ff00));
        assert_eq!(pixel(&out, 6, 20), Some(0xff0000));
    }

    /// However large the box, a gradient costs the rows shown, a level
    /// a band where it runs down them and a few rows at a time at an
    /// angle.
    #[test]
    fn a_large_gradient_paints_in_bounded_fills() {
        let out =
            painted_box("width:300px;height:100000px;background:linear-gradient(#000000, #ff0000)");
        assert!(fills(&out).len() < 300, "{}", fills(&out).len());
        let out = painted_box(
            "width:400px;height:300px;\
             background:linear-gradient(30deg, #000000, #ff0000, #00ff00, #0000ff)",
        );
        assert!(fills(&out).len() < 2 * AIM_FILLS, "{}", fills(&out).len());
    }
    const AIM_FILLS: usize = 4_096;

    /// Layers lie one over another: a translucent black over blue shows
    /// darker blue. A box's gradients give its text their colour at its
    /// middle as a ground, and the root's or body's the canvas.
    #[test]
    fn layers_compose_and_give_the_ground() {
        let out = painted_box(
            "width:40px;height:40px;background:linear-gradient(rgba(0,0,0,0.4), \
             rgba(0,0,0,0.4)), linear-gradient(#3366cc, #3366cc)",
        );
        let c = pixel(&out, 20, 20).unwrap();
        assert!(depth(c, 0x1f3d7a) <= 3, "{c:06x}");
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='background:#1e5799;\
             background:linear-gradient(#1e5799, #1e5799);color:#ffffff'>x</div>",
            Marks::default(),
        );
        assert_eq!(inks(&out), [('x', 0xffffff, 0x1e5799)]);
        let (out, _) = draws(
            "<body style='margin:0;background:linear-gradient(#ff0000, #ff0000)'>y",
            Marks::default(),
        );
        assert_eq!(fills(&out).first().map(|&(_, c)| c), Some(0xff0000));
    }

    /// A repeating gradient finer than two pixels is its mean colour, and
    /// one of no period its colours' mean; however fine its stripes, a
    /// box's gradients make at most `MOST_FILLS` fills.
    #[test]
    fn fine_gradients_are_bounded() {
        let out = painted_box(
            "width:300px;height:200px;\
             background:repeating-linear-gradient(45deg, #000000 0 1px, #ff0000 1px 2px)",
        );
        let striped = fills(&out)
            .into_iter()
            .filter(|&(_, c)| c != 0x204060)
            .collect::<Vec<_>>();
        assert!(striped.len() <= 4, "{}", striped.len());
        assert!(red(striped[0].1).abs_diff(128) <= 2, "{:06x}", striped[0].1);
        let out = painted_box(
            "width:40px;height:40px;\
             background:repeating-linear-gradient(#ff0000 10px, #0000ff 10px)",
        );
        assert_eq!(pixel(&out, 20, 20), Some(0x800080));
        let laid = laid(
            "<body style='margin:0'><div style='width:2560px;height:1440px;\
             background:repeating-linear-gradient(45deg, #000000 0 2px, #ff0000 2px 4px)'>",
        );
        let big = Frame {
            pane: Rect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            ..frame()
        };
        let mut count = 0usize;
        let painted = paint(
            &laid,
            &mut measure(WANT),
            &big,
            big.pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |_| count += 1,
        );
        assert!(!painted.cut);
        assert!(count <= gradient::MOST_FILLS as usize + 3000, "{count}");
    }

    /// What `markup` paints at a scale of two device pixels a CSS px.
    fn draws_at_two(markup: &str) -> Vec<Draw> {
        let laid = laid(markup);
        let two = Frame {
            scale: 2,
            ..frame()
        };
        let memory = Budget::new(64 << 20).unwrap();
        let mut out = Vec::new();
        let painted = paint(
            &laid,
            &mut measure(WANT),
            &two,
            two.pane,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d| out.push(d),
        );
        assert!(!painted.cut);
        out
    }

    /// A gradient's px are CSS px: at a scale of two each spans two
    /// device pixels, in its stops, its centre and its size, and in
    /// whether it repeats finer than a pixel.
    #[test]
    fn a_gradients_px_are_css_px_at_any_scale() {
        let out = draws_at_two(
            "<body style='margin:0;background:#204060'><div style='width:60px;height:10px;\
             background:repeating-linear-gradient(to right, #ff0000 0 10px, #0000ff 10px 20px)'>",
        );
        for (x, colour) in [(16, 0xff0000), (24, 0x0000ff), (44, 0xff0000)] {
            assert_eq!(pixel(&out, x, 10), Some(colour), "{x}");
        }
        let out = draws_at_two(
            "<body style='margin:0;background:#204060'><div style='width:100px;height:100px;\
             background:radial-gradient(circle 20px at 30px 30px, #ff0000 50%, #0000ff 50%)'>",
        );
        assert_eq!(pixel(&out, 75, 60), Some(0xff0000));
        assert_eq!(pixel(&out, 60, 85), Some(0x0000ff));
        // A period of 1.5 CSS px is 3 device pixels: its stripes are
        // painted, and its text's ground is the colour at the middle, not
        // the mean.
        let out = draws_at_two(
            "<body style='margin:0;background:#204060'><div style='height:30px;color:#ffffff;\
             background:repeating-linear-gradient(#000000 0 0.75px, #00ff00 0.75px 1.5px)'>x",
        );
        assert_eq!(pixel(&out, 100, 30), Some(0));
        assert_eq!(pixel(&out, 100, 32), Some(0x00ff00));
        assert_eq!(inks(&out).first().map(|&(_, _, ground)| ground), Some(0));
    }

    /// A gradient over a translucent background colour is laid over that
    /// colour as it shows on the ground.
    #[test]
    fn a_gradient_lies_over_a_translucent_colour() {
        let out = painted_box(
            "width:40px;height:40px;background:rgba(0,0,255,0.5) \
             linear-gradient(rgba(255,0,0,0.5), rgba(255,0,0,0.5))",
        );
        let c = pixel(&out, 20, 20).unwrap();
        assert!(depth(c, 0x881058) <= 2, "{c:06x}");
    }

    /// In a rounded box an angled gradient takes the corners' rows one
    /// at a time: none is painted where the curve leaves its row out.
    #[test]
    fn an_angled_gradient_keeps_to_each_corner_row() {
        let out = painted_box(
            "width:600px;height:400px;border-radius:16px;background:linear-gradient(45deg, \
             #000000, #ff0000, #00ff00, #0000ff, #ffffff, #000000, #ff0000, #00ff00)",
        );
        // Row 0's curve starts near x 12, row 1's near 9.
        for x in [4, 8, 10] {
            assert_eq!(pixel(&out, x, 0), Some(0x204060), "{x}");
        }
        assert_eq!(pixel(&out, 6, 1), Some(0x204060));
        assert_ne!(pixel(&out, 20, 1), Some(0x204060));
    }

    /// Fills stay within MOST_FILLS on every path: fine stripes across a
    /// rounded box take its corner rows one at a time.
    #[test]
    fn fine_stripes_in_a_rounded_box_are_bounded() {
        let laid = laid(
            "<body style='margin:0'><div style='width:2560px;height:1440px;border-radius:50%;\
             background:repeating-linear-gradient(to right, #000000 0 1.5px, #ff0000 1.5px 3px)'>",
        );
        let big = Frame {
            pane: Rect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            ..frame()
        };
        let mut count = 0usize;
        let painted = paint(
            &laid,
            &mut measure(WANT),
            &big,
            big.pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |_| count += 1,
        );
        assert!(!painted.cut);
        assert!(count <= gradient::MOST_FILLS as usize + 3000, "{count}");
    }

    /// A gradient's run costs a unit a layer, and making its layers a
    /// unit a stop: sixteen layers cost about sixteen times one.
    #[test]
    fn a_gradient_is_charged_its_layers() {
        let worked = |layer: &str, layers: usize| {
            let list = vec![layer; layers].join(", ");
            let laid = laid(&format!(
                "<body style='margin:0'><div style='width:200px;height:100px;background:{list}'>"
            ));
            let (images, edges) = laid
                .painted()
                .iter()
                .find_map(|&at| {
                    let g = laid.geometry(at)?;
                    let style = laid.styled().style(g.style)?;
                    match style.get(Property::BackgroundImage) {
                        Some(ComputedValue::Images(images)) => Some((
                            images,
                            [
                                g.border.x,
                                g.border.y,
                                g.border.x + g.border.width,
                                g.border.y + g.border.height,
                            ],
                        )),
                        _ => None,
                    }
                })
                .unwrap();
            let mut fills = 0usize;
            let mut sink = |_| fills += 1;
            let mut p = painter(&mut sink);
            let area = gradient::Area {
                edges,
                radii: [(0.0, 0.0); 4],
                scale: 1.0,
            };
            gradient::paint(&mut p, images, &area, Ground::of(0x204060), frame().pane);
            let worked = p.worked;
            let _painted = p.finish();
            (worked, gradient::cost(images), fills)
        };
        let linear = "linear-gradient(to right, #000000, #ff000080)";
        let ((one, made_one, _), (sixteen, made_sixteen, _)) =
            (worked(linear, 1), worked(linear, 16));
        assert_eq!((made_one, made_sixteen), (3, 48));
        assert!(sixteen > one * 12, "{one} {sixteen}");
        // A radial layer's run costs two: its square roots.
        let (radial, _, fills) = worked("radial-gradient(#000000, #ff0000)", 1);
        assert!(radial >= 2 * fills, "{radial} {fills}");
    }

    /// Levels bunched in a short stretch of the line make no more than
    /// MOST_FILLS: the runs widen against the fills left.
    #[test]
    fn bunched_levels_stay_within_most_fills() {
        let mut stops = String::from("#000000 0");
        for k in 1..63 {
            let colour = if k % 2 == 0 { "#000000" } else { "#ffffff" };
            stops.push_str(&format!(", {colour} {:.4}%", f64::from(k) * 0.0229));
        }
        stops.push_str(", #000000 100%");
        let laid = laid(&format!(
            "<body style='margin:0'><div style='width:2560px;height:100000px;\
             background:linear-gradient(170deg, {stops})'>"
        ));
        let big = Frame {
            pane: Rect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            ..frame()
        };
        let mut count = 0usize;
        paint(
            &laid,
            &mut measure(WANT),
            &big,
            big.pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |_| count += 1,
        );
        assert!(count <= gradient::MOST_FILLS as usize + 2, "{count}");
    }

    /// A pixel centred exactly on a position two stops share takes the
    /// later stop's colour.
    #[test]
    fn a_pixel_on_a_shared_stop_takes_the_later_colour() {
        let out = painted_box(
            "width:4px;height:4px;\
             background:linear-gradient(to right, #000000 0, #ff0000 37.5%, #0000ff 37.5%, #0000ff)",
        );
        assert_ne!(pixel(&out, 0, 2), Some(0x0000ff));
        assert_eq!(pixel(&out, 1, 2), Some(0x0000ff));
    }

    /// A gradient that shows nothing, outside the clip, costs nothing.
    #[test]
    fn a_gradient_out_of_sight_costs_nothing() {
        let laid = laid(
            "<body style='margin:0'><div style='width:200px;height:100px;\
             background:linear-gradient(to right, #000000, #ff0000)'>",
        );
        let images = laid
            .painted()
            .iter()
            .find_map(|&at| {
                let g = laid.geometry(at)?;
                match laid.styled().style(g.style)?.get(Property::BackgroundImage) {
                    Some(ComputedValue::Images(images)) => Some(images),
                    _ => None,
                }
            })
            .unwrap();
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let area = gradient::Area {
            edges: [0.0, 1000.0, 200.0, 1100.0],
            radii: [(0.0, 0.0); 4],
            scale: 1.0,
        };
        gradient::paint(&mut p, images, &area, Ground::of(0x204060), frame().pane);
        assert_eq!(p.worked, 0);
    }

    /// A list of URLs and `none` alone, which td-css now keeps as a list,
    /// paints as `none` does: no gradient made, no work, the canvas
    /// `PAPER`.
    #[test]
    fn urls_alone_paint_as_none() {
        let page = |background: &str| {
            format!(
                "<body style='margin:0'><div style='width:50px;height:20px;\
                 background:{background}'>x"
            )
        };
        let (with, painted) = draws(&page("url(a.png), none, url(b) #00f"), Marks::default());
        let (without, plain) = draws(&page("#00f"), Marks::default());
        assert_eq!(fills(&with), fills(&without));
        assert_eq!(painted, plain);
        assert_eq!(
            canvas(&laid("<body style='background:url(a.png)'>x"), 1.0),
            (PAPER, 0)
        );
        let laid = laid(&page("url(a.png)"));
        let div = laid
            .painted()
            .iter()
            .copied()
            .rev()
            .find(|&at| {
                laid.geometry(at)
                    .and_then(|g| laid.styled().style(g.style))
                    .is_some_and(|s| s.get(Property::BackgroundImage).is_some())
            })
            .unwrap();
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let mut grounds = Chain::new(Ground::of(PAPER));
        ground_of(&mut p, &mut grounds, &laid, Some(div), PAPER);
        // A unit a step, as a box with no background image.
        assert!(p.worked <= 3, "{}", p.worked);
    }

    /// A box's ground pays for making its gradients' colour at its middle,
    /// and the canvas for the body's, once: the body's ground is the canvas.
    #[test]
    fn a_ground_pays_for_its_gradients() {
        let layer = "linear-gradient(#000000, #ff000080)";
        let list = vec![layer; 16].join(", ");
        let laid = laid(&format!(
            "<body style='margin:0;background:{list}'><div style='background:{list}'>x"
        ));
        let (_, made) = canvas(&laid, 1.0);
        // Sixteen layers of two stops: a unit a layer and a stop.
        assert_eq!(made, 48);
        let div = laid
            .painted()
            .iter()
            .copied()
            .rev()
            .find(|&at| {
                laid.geometry(at)
                    .and_then(|g| laid.styled().style(g.style))
                    .is_some_and(|s| s.get(Property::BackgroundImage).is_some())
            })
            .unwrap();
        let mut sink = |_| {};
        let mut p = painter(&mut sink);
        let mut grounds = Chain::new(Ground::of(PAPER));
        ground_of(&mut p, &mut grounds, &laid, Some(div), PAPER);
        // The div 48 and a unit a step; the body none again.
        assert!((48..96).contains(&p.worked), "{}", p.worked);
    }

    /// A ground's gradient colour is found on the edges paint rounds to:
    /// a 1 px box at 0.6 px is painted at pixel 1, its middle's colour
    /// the one paint gives that pixel.
    #[test]
    fn a_grounds_middle_is_on_the_painted_pixels() {
        let (out, _) = draws(
            "<body style='margin:0;background:#204060'><div style='margin-left:0.6px;\
             width:1px;color:#ffffff;\
             background:linear-gradient(to right, #ff0000 70%, #0000ff 70%)'>x",
            Marks::default(),
        );
        assert_eq!(pixel(&out, 1, 2), Some(0xff0000));
        assert_eq!(
            inks(&out).first().map(|&(_, _, ground)| ground),
            Some(0xff0000)
        );
    }

    /// The draw of the first fill of `color`, or of glyph `scalar`.
    fn fill_at(out: &[Draw], color: u32) -> usize {
        out.iter()
            .position(|d| matches!(d.primitive, Primitive::Fill { color: c, .. } if c == color))
            .unwrap_or_else(|| panic!("no fill {color:06x}"))
    }
    fn glyph_at(out: &[Draw], scalar: char) -> usize {
        out.iter()
            .position(|d| matches!(d.primitive, Primitive::Glyph { scalar: s, .. } if s == scalar))
            .unwrap_or_else(|| panic!("no glyph {scalar}"))
    }

    /// A positioned box paints after the in-flow content of its context,
    /// that content's glyphs included; `z-index` orders positioned boxes,
    /// a negative one beneath the in-flow blocks, and a translucent box
    /// stacks as `z-index: 0` (CSS 2.2 appendix E).
    #[test]
    fn positioned_boxes_paint_in_stacking_order() {
        let (out, _) = draws(
            "<body style=margin:0><p style=margin:0>under</p>\
             <div style='position:absolute;top:0;left:0;width:20px;height:10px;\
             background:#ff0000'>Q</div>",
            Marks::default(),
        );
        assert!(glyph_at(&out, 'u') < fill_at(&out, 0xff0000));
        assert!(fill_at(&out, 0xff0000) < glyph_at(&out, 'Q'));
        // A positioned list's markers paint in its layer, over its ground.
        let (out, _) = draws(
            "<body style=margin:0><ul style='position:relative;margin:0;background:#ff0000'>\
             <li>x</ul>",
            Marks::default(),
        );
        assert!(fill_at(&out, 0xff0000) < glyph_at(&out, '\u{2022}'));
        let (out, _) = draws(
            "<body style=margin:0>\
             <div style='position:relative;z-index:-1;width:50px;height:10px;\
             background:#ff0000'></div>\
             <div style='margin-top:-10px;width:30px;height:10px;background:#ffff00'></div>\
             <div style='position:absolute;z-index:2;top:20px;width:30px;height:10px;\
             background:#0000ff'></div>\
             <div style='position:absolute;z-index:1;top:20px;width:40px;height:10px;\
             background:#00ff00'></div>\
             <div style='position:relative;width:60px;height:10px;background:#00ffff'></div>\
             <div style='opacity:0.5;width:70px;height:10px;margin-top:-10px;\
             background:#ff00ff'></div>",
            Marks::default(),
        );
        // The translucent box's colour is composed as a group: found by
        // its width alone.
        let translucent = out
            .iter()
            .position(|d| matches!(d.primitive, Primitive::Fill { .. }) && d.clip.width == 70)
            .unwrap();
        let order = [0xff0000, 0xffff00, 0x00ffff, 0, 0x00ff00, 0x0000ff].map(|color| {
            if color == 0 {
                translucent
            } else {
                fill_at(&out, color)
            }
        });
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        // A context's negative child lies over the context's own ground
        // and under its content (appendix E steps 1 to 3, then 7).
        let (out, _) = draws(
            "<style>.b::before{content:'';position:absolute;inset:0;z-index:-1;\
             background:#0000ff}</style><body style=margin:0>\
             <p style='margin:0;background:#00ff00;height:5px'></p>\
             <div class=b style='position:relative;z-index:1;width:40px;margin-top:-5px;\
             background:#ffffff'>Go</div>",
            Marks::default(),
        );
        let order = [
            fill_at(&out, 0x00ff00),
            fill_at(&out, 0xffffff),
            fill_at(&out, 0x0000ff),
            glyph_at(&out, 'G'),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        // A fixed box makes a context with `z-index: auto`.
        let (out, _) = draws(
            "<style>.b::before{content:'';position:absolute;inset:0;z-index:-1;\
             background:#0000ff}</style><body style=margin:0>\
             <div class=b style='position:fixed;top:0;width:40px;height:10px;\
             background:#ffffff'></div>",
            Marks::default(),
        );
        assert!(fill_at(&out, 0xffffff) < fill_at(&out, 0x0000ff));
    }

    /// The body's background, propagated to the canvas, is painted once,
    /// under the root context's negative layers (CSS 2.2 §14.2); one the
    /// root's own background keeps on the body is the body's, painted
    /// over them as an in-flow block's (appendix E, step 4).
    #[test]
    fn the_canvas_lies_under_the_roots_negative_layers() {
        let page = |root: &str| {
            draws(
                &format!(
                    "<html style='{root}'><body style='background:#ffffff;margin:0;height:100px'>\
                     <div style='position:absolute;z-index:-1;top:0;width:20px;\
                     height:10px;background:#ff0000'>Q</div>"
                ),
                Marks::default(),
            )
            .0
        };
        let out = page("");
        let white: Vec<usize> = (0..out.len())
            .filter(|&at| {
                matches!(
                    out[at].primitive,
                    Primitive::Fill {
                        color: 0xffffff,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(white, [0], "the canvas alone");
        assert!(fill_at(&out, 0xff0000) < glyph_at(&out, 'Q'));
        let out = page("background:#00ff00");
        assert_eq!(fill_at(&out, 0x00ff00), 0);
        assert!(fill_at(&out, 0xff0000) < fill_at(&out, 0xffffff));
    }

    /// `opacity: 0` paints nothing of a box or what it holds, as a tooltip
    /// hidden so; a positioned box is clipped by its containing block's
    /// overflow, not by the boxes between.
    #[test]
    fn a_faded_box_paints_nothing_and_clips_follow_the_containing_block() {
        let (out, _) = draws(
            "<body style=margin:0><p>seen<span style='position:absolute;opacity:0;\
             background:#ff0000'>tip <b>more</b></span>",
            Marks::default(),
        );
        assert_eq!(glyphs(&out), "seen");
        assert!(!fills(&out).iter().any(|&(_, c)| c == 0xff0000));
        // Nor a faded item's marker.
        let (out, _) = draws(
            "<body style=margin:0><ul style=opacity:0><li>x</ul><p>y",
            Marks::default(),
        );
        assert_eq!(glyphs(&out), "y");
        let height = |outer: &str, position: &str| {
            let (out, _) = draws(
                &format!(
                    "<body style=margin:0><div style='overflow:hidden;height:10px;{outer}'>\
                     <div><div style='position:{position};top:0;width:50px;height:50px;\
                     background:#ff0000'></div></div></div>"
                ),
                Marks::default(),
            );
            fills(&out)
                .iter()
                .find(|&&(_, c)| c == 0xff0000)
                .map(|(r, _)| r.height)
                .unwrap()
        };
        assert_eq!(height("", "absolute"), 50);
        assert_eq!(height("position:relative", "absolute"), 10);
        assert_eq!(height("", "relative"), 10);
        // A fixed box is clipped by none.
        assert_eq!(height("position:relative", "fixed"), 50);
        // A positioned table cell is no containing block, as td-layout
        // takes none: the next is.
        let (out, _) = draws(
            "<body style=margin:0><table style=border-spacing:0><tr>\
             <td style='position:relative;overflow:hidden;height:10px;padding:0'>\
             <div style='position:absolute;top:0;width:50px;height:50px;\
             background:#ff0000'></div></td></tr></table>",
            Marks::default(),
        );
        let red = fills(&out).into_iter().find(|&(_, c)| c == 0xff0000);
        assert_eq!(red.map(|(r, _)| r.height), Some(50));
    }
}
