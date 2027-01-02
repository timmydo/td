//! Absolutely and fixed positioned boxes (DESIGN.md §5, "Positioning"):
//! the containing blocks open as a layout descends, where such a box is
//! laid and placed out of flow, and the boxes placed against a containing
//! block whose height was not yet known, moved once it is.
use super::{dimensions, keyword, length, lookup, Dimensions, Engine, Kind, Place, Rect};
use crate::inline::{coordinate, FontMetrics};
use crate::{positioned, BoxId, BoxKind, BoxNode, Error};
use td_alloc::BudgetVec;
use td_css::{ComputedStyle, Property};

/// A block box being laid, as its absolutely positioned descendants see
/// it: its padding box, its height where already known, whether it is
/// positioned (a containing block) and where its lines and markers
/// start; and how many boxes placed against it wait for its height.
#[derive(Clone, Copy)]
pub(super) struct Frame {
    id: BoxId,
    positioned: bool,
    x: f64,
    y: f64,
    width: f64,
    height: Option<f64>,
    lines: usize,
    markers: usize,
    waiting: u32,
}

/// An absolutely positioned box laid apart where its inline sequence
/// starts: its containing block (a frame's index, None for the initial
/// containing block), its margin box's left edge where its insets give
/// it (else its static position's), its resolved vertical margins (None
/// for auto), its vertical padding and borders, its content height as
/// laid, and whether it is a picture, whose height that is.
#[derive(Clone, Copy)]
pub(super) struct Plan {
    id: BoxId,
    frame: Option<u32>,
    left: Option<f64>,
    margin: (Option<f64>, Option<f64>),
    decoration: f64,
    content: f64,
    replaced: bool,
}

/// A box placed against a containing block of unknown height, at that
/// height 0: its plan, its static position's top, the border box top it
/// was placed at, its geometry's range and its own overflow there.
#[derive(Clone, Copy)]
pub(super) struct Waiting {
    plan: Plan,
    static_y: f64,
    top: f64,
    boxes: (usize, usize),
    bounds: Option<Rect>,
}

/// The containing block's padding box: x, y, width and height.
type Block = (f64, f64, f64, f64);

/// Whether an absolutely positioned box's vertical place or size waits
/// for its containing block's height: a percentage or calc() top, a
/// bottom under an auto top, a height of the block's, or both insets
/// set about an auto height or an auto vertical margin.
fn waits_for_height(style: &ComputedStyle) -> bool {
    let set = |p| length(style, p, Some(0.0)).is_some();
    let relative = |p| length(style, p, None).is_none() && set(p);
    let both = set(Property::Top) && set(Property::Bottom);
    relative(Property::Top)
        || (!set(Property::Top) && set(Property::Bottom))
        || relative(Property::Bottom)
        || relative(Property::Height)
        || relative(Property::MinHeight)
        || relative(Property::MaxHeight)
        || (both && !set(Property::Height))
        || (both && !(set(Property::MarginTop) && set(Property::MarginBottom)))
}

/// The content height and minimum and maximum of a box `decoration`
/// thick vertically, against a containing block `height` tall, where
/// known (else a percentage of it is auto): its set height (None for
/// auto) and its bounds, each by its box-sizing.
fn heights(style: &ComputedStyle, height: Option<f64>, decoration: f64) -> (Option<f64>, f64, f64) {
    let border_box = keyword(style, Property::BoxSizing) == "border-box";
    let content = |v: f64| {
        if border_box {
            (v - decoration).max(0.0)
        } else {
            v.max(0.0)
        }
    };
    let low = length(style, Property::MinHeight, height).map_or(0.0, content);
    let high = length(style, Property::MaxHeight, height).map_or(f64::INFINITY, content);
    let set = length(style, Property::Height, height).map(content);
    (set, low, high)
}

/// A size within its bounds, a minimum winning over a smaller maximum
/// (CSS 2.2 §10.4, §10.7).
fn within(h: f64, low: f64, high: f64) -> f64 {
    h.min(high).max(low)
}

/// CSS 2.2 §10.6.4 and §10.6.5 for a box of `plan` in a containing
/// block `block`, its static position's top `static_y`: its border box's
/// top and its content height.
fn vertical(style: &ComputedStyle, plan: &Plan, block: Block, static_y: f64) -> (f64, f64) {
    let (_, y, _, height) = block;
    let top = length(style, Property::Top, Some(height));
    let bottom = length(style, Property::Bottom, Some(height));
    let (set, low, high) = heights(style, Some(height), plan.decoration);
    // A picture's height is its replaced one, as laid.
    let mut set = if plan.replaced {
        Some(plan.content)
    } else {
        set.map(|h| within(h, low, high))
    };
    if let (None, Some(t), Some(b)) = (set, top, bottom) {
        // A height the insets leave that its bounds change is taken as
        // set, the rules applied again (CSS 2.2 §10.7): auto margins then
        // share what is left.
        let free = height
            - t
            - b
            - plan.margin.0.unwrap_or(0.0)
            - plan.margin.1.unwrap_or(0.0)
            - plan.decoration;
        let bounded = within(free.max(0.0), low, high);
        if bounded != free.max(0.0) {
            set = Some(bounded);
        }
    }
    let content = match (set, top, bottom) {
        (Some(h), _, _) => h,
        // Both insets about an auto height: it fills what they leave,
        // its auto margins 0.
        (None, Some(t), Some(b)) => within(
            height
                - t
                - b
                - plan.margin.0.unwrap_or(0.0)
                - plan.margin.1.unwrap_or(0.0)
                - plan.decoration,
            low,
            high,
        )
        .max(0.0),
        (None, _, _) => within(plan.content, low, high),
    };
    let border = content + plan.decoration;
    let edge = match (top, bottom) {
        (Some(t), Some(b)) if set.is_some() => {
            // None auto: auto margins share what is left, else the bottom
            // is ignored.
            let free = height - t - b - border;
            let margin_top = match plan.margin {
                (None, None) => free / 2.0,
                (None, Some(below)) => free - below,
                (Some(above), _) => above,
            };
            y + t + margin_top
        }
        (Some(t), _) => y + t + plan.margin.0.unwrap_or(0.0),
        (None, Some(b)) => y + height - b - plan.margin.1.unwrap_or(0.0) - border,
        (None, None) => static_y + plan.margin.0.unwrap_or(0.0),
    };
    (edge, content)
}

impl<M: FontMetrics> Engine<'_, '_, '_, '_, M> {
    /// The block box `id`, `dims` in its container, its border box's top
    /// left at `at` with its relative offset, begins to be laid: a frame
    /// its absolutely positioned descendants may find their containing
    /// block in, its padding box and its height where already known.
    /// Apart, so `block`'s frame, which nests as deep as boxes, stays as
    /// small as it was.
    #[cold]
    #[inline(never)]
    pub(super) fn open_frame(
        &mut self,
        id: BoxId,
        b: &BoxNode,
        dims: &Dimensions,
        at: (f64, f64),
    ) -> Result<(), Error> {
        let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
        let height = dims
            .height
            .map(|h| within(h, dims.min_height, dims.max_height) + dims.padding.vertical());
        self.counters.admit_growth(&mut self.frames)?;
        self.frames.try_push(Frame {
            id,
            positioned: positioned(style),
            x: at.0 + dims.border.left,
            y: at.1 + dims.border.top,
            width: dims.width + dims.padding.horizontal(),
            height,
            lines: self.lines.len(),
            markers: self.markers.len(),
            waiting: 0,
        })?;
        Ok(())
    }
    /// The block box `id`, `dims` in its container, is laid, its content
    /// `height` tall and its content box's top left at `content`: what
    /// waited for its height is placed, and a flex or grid container's
    /// absolutely positioned children, none of them an item, are laid.
    #[cold]
    #[inline(never)]
    pub(super) fn frame_laid(
        &mut self,
        id: BoxId,
        b: &BoxNode,
        dims: &Dimensions,
        height: f64,
        content: (f64, f64),
        depth: usize,
    ) -> Result<(), Error> {
        self.frame_height(id, height + dims.padding.vertical())?;
        let apart = (self.styled.has_flex() && self.flex_container(b)?)
            || (self.styled.has_grid() && self.grid_container(b)?);
        if apart {
            self.lay_absolute_children(b, content, depth)?;
        }
        Ok(())
    }
    /// The frame open for `id` learns its padding box's height: the
    /// boxes placed against it waiting for that move there.
    fn frame_height(&mut self, id: BoxId, height: f64) -> Result<(), Error> {
        let at = self.frames.len().checked_sub(1).ok_or(Error::Invalid)?;
        let frame = self.frames.get_mut(at).ok_or(Error::Invalid)?;
        if frame.id != id {
            return Err(Error::Invalid);
        }
        frame.height = Some(height);
        if frame.waiting != 0 {
            self.settle_waiting(at)?;
        }
        Ok(())
    }
    /// The frame open for `id` closes.
    pub(super) fn close_frame(&mut self, id: BoxId) -> Result<(), Error> {
        let frame = self.frames.pop().ok_or(Error::Invalid)?;
        if frame.id != id || frame.waiting != 0 {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    /// The containing block of the absolutely positioned box `b`: the
    /// frame of its nearest positioned ancestor that is a block being
    /// laid; a positioned inline's, the block holding it; None, the
    /// initial containing block, for a fixed box or one with neither.
    fn containing(&mut self, b: &BoxNode) -> Result<Option<usize>, Error> {
        let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
        if keyword(style, Property::Position) == "fixed" {
            return Ok(None);
        }
        // The frames are open block ancestors, innermost last: walk the
        // ancestors and the frames together.
        let mut frame = self.frames.len();
        let mut found_inline = false;
        let mut up = b.parent;
        while let Some(id) = up {
            self.counters.step(1)?;
            let a = *self.styled.box_node(id).ok_or(Error::Invalid)?;
            let open = frame
                .checked_sub(1)
                .and_then(|at| self.frames.get(at).map(|f| (at, *f)))
                .filter(|(_, f)| f.id == id);
            if let Some((at, f)) = open {
                frame = at;
                if found_inline || f.positioned {
                    return Ok(Some(at));
                }
            } else if a.kind == BoxKind::Inline {
                let style = self.styled.style(a.style).ok_or(Error::Invalid)?;
                found_inline |= positioned(style);
            }
            up = a.parent;
        }
        Ok(None)
    }
    /// A containing block's padding box, its height 0 where not yet known.
    fn block_of(&self, frame: Option<usize>) -> Result<(Block, bool), Error> {
        match frame {
            None => Ok(((0.0, 0.0, self.request.width, self.request.height), true)),
            Some(at) => {
                let f = self.frames.get(at).ok_or(Error::Invalid)?;
                Ok((
                    (f.x, f.y, f.width, f.height.unwrap_or(0.0)),
                    f.height.is_some(),
                ))
            }
        }
    }
    /// The absolutely positioned box `id`'s dimensions and plan in its
    /// containing block (CSS 2.2 §10.3.7, §10.3.8): its width from its
    /// insets, its set width or shrink-to-fit, its horizontal margins
    /// solved, its height where its block's is known.
    fn absolute_plan(&mut self, id: BoxId, depth: usize) -> Result<(Dimensions, Plan), Error> {
        let b = *self.styled.box_node(id).ok_or(Error::Invalid)?;
        let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
        let frame = self.containing(&b)?;
        let ((x, _, width, height), known) = self.block_of(frame)?;
        let definite = known.then_some(height);
        let mut dims = dimensions(
            self.styled,
            &b,
            style,
            width,
            definite,
            lookup(self.request, &b),
        )?;
        let decor = dims.decoration();
        let left = length(style, Property::Left, Some(width));
        let right = length(style, Property::Right, Some(width));
        let margin = |p| length(style, p, Some(width));
        let (mut ml, mut mr) = (margin(Property::MarginLeft), margin(Property::MarginRight));
        let border_box = keyword(style, Property::BoxSizing) == "border-box";
        let content = |v: f64| {
            if border_box {
                (v - decor.horizontal()).max(0.0)
            } else {
                v.max(0.0)
            }
        };
        let low = length(style, Property::MinWidth, Some(width)).map_or(0.0, content);
        let high = length(style, Property::MaxWidth, Some(width)).map_or(f64::INFINITY, content);
        let ratio = super::preferred_ratio(style, None);
        let set = if b.kind == BoxKind::Image
            || (ratio.is_some() && length(style, Property::Height, definite).is_some())
        {
            Some(dims.width)
        } else {
            length(style, Property::Width, Some(width)).map(|w| within(content(w), low, high))
        };
        let mut set = set;
        if let (None, Some(l), Some(r)) = (set, left, right) {
            // A width the insets leave that its bounds change is taken as
            // set, the rules applied again (CSS 2.2 §10.4): auto margins
            // then share what is left.
            let free = (width - l - r - ml.unwrap_or(0.0) - mr.unwrap_or(0.0) - decor.horizontal())
                .max(0.0);
            let bounded = within(free, low, high);
            if bounded != free {
                set = Some(bounded);
            }
        }
        let w = match (set, left, right) {
            (Some(w), Some(l), Some(r)) => {
                // None auto: auto margins share what is left, never below
                // 0 on the left; else the right inset is ignored.
                let free = width - l - r - w - decor.horizontal();
                match (ml, mr) {
                    (None, None) if free >= 0.0 => (ml, mr) = (Some(free / 2.0), Some(free / 2.0)),
                    (None, None) => (ml, mr) = (Some(0.0), Some(free)),
                    (None, Some(m)) => ml = Some(free - m),
                    (Some(m), None) => mr = Some(free - m),
                    (Some(_), Some(_)) => {}
                }
                w
            }
            (Some(w), _, _) => w,
            (None, Some(l), Some(r)) => within(
                width - l - r - ml.unwrap_or(0.0) - mr.unwrap_or(0.0) - decor.horizontal(),
                low,
                high,
            )
            .max(0.0),
            (None, _, _) => {
                // Shrink-to-fit in what the insets set leave.
                let lead = self.inside_marker(id, &b)?;
                let (least, most) = self.box_content(&b, lead, depth + 1)?;
                let room = (width
                    - left.unwrap_or(0.0)
                    - right.unwrap_or(0.0)
                    - ml.unwrap_or(0.0)
                    - mr.unwrap_or(0.0)
                    - decor.horizontal())
                .max(0.0);
                let fit = (most as f64 / 64.0).min((least as f64 / 64.0).max(room));
                within(fit, low, high)
            }
        };
        let (ml, mr) = (ml.unwrap_or(0.0), mr.unwrap_or(0.0));
        let margin_box = ml + w + decor.horizontal() + mr;
        let left_edge = match (left, right) {
            (Some(l), _) => Some(x + l),
            (None, Some(r)) => Some(x + width - r - margin_box),
            (None, None) => None,
        };
        dims.width = w;
        dims.margin.left = ml;
        dims.margin.right = mr;
        let vertical_margin = (margin(Property::MarginTop), margin(Property::MarginBottom));
        dims.margin.top = vertical_margin.0.unwrap_or(0.0);
        dims.margin.bottom = vertical_margin.1.unwrap_or(0.0);
        dims.relative = (0.0, 0.0);
        if b.kind != BoxKind::Image {
            let (set, low, high) = heights(style, definite, decor.vertical());
            let top = length(style, Property::Top, definite);
            let bottom = length(style, Property::Bottom, definite);
            dims.min_height = low;
            dims.max_height = high;
            dims.height = match (set, top, bottom) {
                (Some(h), _, _) => Some(within(h, low, high)),
                // Both insets about an auto height fill what they leave,
                // the block's height known.
                (None, Some(t), Some(b)) if known => Some(
                    within(
                        height - t - b - dims.margin.vertical() - decor.vertical(),
                        low,
                        high,
                    )
                    .max(0.0),
                ),
                _ => ratio.map(|r| dims.ratio_height(style, r)),
            };
        }
        if !coordinate(dims.width) || !coordinate(margin_box) {
            return Err(Error::Limit("MAX_COORDINATE"));
        }
        let plan = Plan {
            id,
            frame: frame.map(|f| u32::try_from(f).unwrap_or(u32::MAX)),
            left: left_edge,
            margin: vertical_margin,
            decoration: decor.vertical(),
            content: 0.0,
            replaced: b.kind == BoxKind::Image,
        };
        Ok((dims, plan))
    }
    /// Lays the absolutely positioned box `id` met in an inline sequence
    /// starting at `y`, apart, as a float is laid: its border box's top
    /// left at the container's left edge and `y`, no relative offset of
    /// its ancestors (its containing block holds them), kept as an item
    /// of no size to be placed where its insets, or its static position,
    /// put it (`place_absolutes`).
    #[cold]
    #[inline(never)]
    pub(super) fn lay_absolute(
        &mut self,
        id: BoxId,
        place: &Place,
        y: f64,
        depth: usize,
    ) -> Result<(), Error> {
        let (dims, plan) = self.absolute_plan(id, depth)?;
        let (laid, bounds, ranges) =
            self.lay_out_of_flow(id, dims, (place.container.x, y), depth)?;
        let mut plan = plan;
        plan.content = laid;
        let index = u32::try_from(self.plans.len()).map_err(|_| Error::Invalid)?;
        self.counters.admit_growth(&mut self.plans)?;
        self.plans.try_push(plan)?;
        let x = place.container.x + dims.margin.left;
        let item = super::float::Item::new(
            (0.0, 0.0),
            Kind::Absolute { plan: index },
            (x, y + dims.margin.top),
            ranges,
            bounds,
        )?;
        self.counters.admit_growth(&mut self.nested)?;
        self.nested.try_push(item)?;
        Ok(())
    }
    /// Lays the box `id` out of flow, `dims` in its containing block,
    /// its margin box's top left at `at`: no outside marker waiting for
    /// its lines, no relative offset of its ancestors. Its content
    /// height, its own overflow, and its lines', boxes' and markers'
    /// ranges.
    #[allow(clippy::type_complexity)]
    fn lay_out_of_flow(
        &mut self,
        id: BoxId,
        dims: Dimensions,
        at: (f64, f64),
        depth: usize,
    ) -> Result<
        (
            f64,
            Option<Rect>,
            ((usize, usize), (usize, usize), (usize, usize)),
        ),
        Error,
    > {
        let b = *self.styled.box_node(id).ok_or(Error::Invalid)?;
        let (lines, markers, boxes) = (self.lines.len(), self.markers.len(), self.boxes.len());
        let first_line = core::mem::replace(&mut self.first_line, false);
        let waiting = core::mem::replace(&mut self.waiting, BudgetVec::new(self.memory)?);
        let last_baseline = self.last_baseline.take();
        let outer = (self.left, self.top, self.right, self.bottom);
        (self.left, self.top, self.right, self.bottom) = (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        );
        let laid = self.block(
            id,
            b,
            dims,
            (at.0, at.1 + dims.margin.top),
            (0.0, 0.0),
            depth + 1,
        );
        let own = (self.left, self.top, self.right, self.bottom);
        (self.left, self.top, self.right, self.bottom) = outer;
        self.waiting = waiting;
        self.first_line = first_line;
        self.last_baseline = last_baseline;
        let laid = laid? - dims.decoration().vertical();
        let bounds = (own.0 <= own.2).then_some(Rect {
            x: own.0,
            y: own.1,
            width: own.2 - own.0,
            height: own.3 - own.1,
        });
        Ok((
            laid,
            bounds,
            (
                (lines, self.lines.len()),
                (boxes, self.boxes.len()),
                (markers, self.markers.len()),
            ),
        ))
    }
    /// Each absolutely positioned item of the sequence, from `base`, gets
    /// its place: its border box's top left from its insets or its
    /// static position (where the sequence met it, with the block's
    /// relative `offset`). One whose place waits for its containing
    /// block's height is placed at a height of 0 and waits.
    #[cold]
    #[inline(never)]
    pub(super) fn place_absolutes(&mut self, base: usize, offset: (f64, f64)) -> Result<(), Error> {
        for at in base..self.nested.len() {
            let item = *self.nested.get(at).ok_or(Error::Invalid)?;
            let Kind::Absolute { plan } = item.kind else {
                continue;
            };
            self.counters.step(1)?;
            let plan = *self.plans.get(plan as usize).ok_or(Error::Invalid)?;
            let met = item.placed().unwrap_or(item.laid);
            let (static_x, static_y) = (met.0 + offset.0, met.1 + offset.1);
            let frame = plan.frame.map(|f| f as usize);
            let (block, known) = self.block_of(frame)?;
            let b = *self.styled.box_node(plan.id).ok_or(Error::Invalid)?;
            let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
            let geometry = self
                .boxes
                .get(item.boxes().1.wrapping_sub(1))
                .ok_or(Error::Invalid)?;
            let x = plan.left.unwrap_or(static_x) + geometry.margin.left;
            let (y, _) = vertical(style, &plan, block, static_y);
            if !coordinate(x) || !coordinate(y) {
                return Err(Error::Limit("MAX_COORDINATE"));
            }
            let item = self.nested.get_mut(at).ok_or(Error::Invalid)?;
            item.place((x, y));
            if !known && waits_for_height(style) {
                let waiting = Waiting {
                    plan,
                    static_y,
                    top: y,
                    boxes: item.boxes(),
                    bounds: item.bounds.map(|r| Rect {
                        x: r.x + x - item.laid.0,
                        y: r.y + y - item.laid.1,
                        ..r
                    }),
                };
                item.bounds = None;
                let frame = frame.ok_or(Error::Invalid)?;
                self.frames.get_mut(frame).ok_or(Error::Invalid)?.waiting += 1;
                self.counters.admit_growth(&mut self.waiting_absolutes)?;
                self.waiting_absolutes.try_push(waiting)?;
            }
        }
        Ok(())
    }
    /// Lays the absolutely positioned children of the flex or grid
    /// container `b`, none of them an item, once its content is laid,
    /// each at once where its insets or its static position, the
    /// container's content box's top left `at`, put it.
    #[cold]
    #[inline(never)]
    pub(super) fn lay_absolute_children(
        &mut self,
        b: &BoxNode,
        at: (f64, f64),
        depth: usize,
    ) -> Result<(), Error> {
        let mut next = b.first_child;
        while let Some(id) = next {
            self.counters.step(1)?;
            let c = *self.styled.box_node(id).ok_or(Error::Invalid)?;
            next = c.next_sibling;
            if !self.styled.box_is_absolute(id.0) {
                continue;
            }
            let (dims, mut plan) = self.absolute_plan(id, depth)?;
            let laid_at = (plan.left.unwrap_or(at.0), at.1);
            let (laid, bounds, ranges) = self.lay_out_of_flow(id, dims, laid_at, depth)?;
            plan.content = laid;
            let (boxes, lines, markers) = (ranges.1, ranges.0, ranges.2);
            let frame = plan.frame.map(|f| f as usize);
            let (block, known) = self.block_of(frame)?;
            let style = self.styled.style(c.style).ok_or(Error::Invalid)?;
            let (y, _) = vertical(style, &plan, block, at.1);
            let dy = y - (at.1 + dims.margin.top);
            self.shift(boxes, lines, markers, dy, None)?;
            let moved = bounds.map(|r| Rect { y: r.y + dy, ..r });
            if !known && waits_for_height(style) {
                self.frames
                    .get_mut(frame.ok_or(Error::Invalid)?)
                    .ok_or(Error::Invalid)?
                    .waiting += 1;
                self.counters.admit_growth(&mut self.waiting_absolutes)?;
                self.waiting_absolutes.try_push(Waiting {
                    plan,
                    static_y: at.1,
                    top: y,
                    boxes,
                    bounds: moved,
                })?;
            } else if let Some(rect) = moved {
                self.bounds(rect)?;
            }
        }
        Ok(())
    }
    /// Moves by `dy` the boxes of `boxes`, and the lines of `lines` with
    /// the markers on them, or, with `subtree`, those of the lines from
    /// `lines.0` on whose block lies in that range of boxes.
    fn shift(
        &mut self,
        boxes: (usize, usize),
        lines: (usize, usize),
        markers: (usize, usize),
        dy: f64,
        subtree: Option<(usize, usize)>,
    ) -> Result<(), Error> {
        if dy == 0.0 {
            return Ok(());
        }
        self.counters.step(
            boxes.1.saturating_sub(boxes.0)
                + lines.1.saturating_sub(lines.0)
                + markers.1.saturating_sub(markers.0),
        )?;
        for g in self.boxes.get_mut(boxes.0..boxes.1).ok_or(Error::Invalid)? {
            g.content.y += dy;
            g.border.y += dy;
            if !coordinate(g.border.y) {
                return Err(Error::Limit("MAX_COORDINATE"));
            }
        }
        let inside = |line: &crate::inline::Line| match subtree {
            None => true,
            Some((from, to)) => line.block().is_some_and(|b| (from..to).contains(&b.0)),
        };
        for at in lines.0..lines.1 {
            let line = self.lines.get_mut(at).ok_or(Error::Invalid)?;
            if !inside(line) {
                continue;
            }
            line.y += dy;
            for image in &mut line.replaced {
                image.y += dy;
            }
            if !coordinate(line.y + line.height) {
                return Err(Error::Limit("MAX_COORDINATE"));
            }
        }
        for at in markers.0..markers.1 {
            let marker = *self.markers.get(at).ok_or(Error::Invalid)?;
            let moves = match marker.line {
                Some(line) => {
                    let line = line as usize;
                    (lines.0..lines.1).contains(&line) && self.lines.get(line).is_some_and(inside)
                }
                None if subtree.is_none() => true,
                // An item that laid no line: moved with it where its box
                // is among those moved, each looked at a unit.
                None => {
                    let moved = self.boxes.get(boxes.0..boxes.1).unwrap_or(&[]);
                    let found = moved
                        .iter()
                        .position(|g| g.pseudo.is_none() && g.node == marker.item);
                    self.counters.step(found.map_or(moved.len(), |at| at + 1))?;
                    found.is_some()
                }
            };
            if moves {
                let marker = self.markers.get_mut(at).ok_or(Error::Invalid)?;
                marker.y += dy;
                marker.baseline += dy;
            }
        }
        Ok(())
    }
    /// The boxes waiting for frame `at`'s height go where it puts them:
    /// each moved, its lines, those of its own box's subtree among the
    /// frame's, with it, and its own box made as tall as its insets now
    /// make it.
    #[cold]
    #[inline(never)]
    fn settle_waiting(&mut self, at: usize) -> Result<(), Error> {
        let frame = *self.frames.get(at).ok_or(Error::Invalid)?;
        let block = (
            frame.x,
            frame.y,
            frame.width,
            frame.height.ok_or(Error::Invalid)?,
        );
        let mut index = 0;
        while index < self.waiting_absolutes.len() {
            self.counters.step(1)?;
            let waiting = *self.waiting_absolutes.get(index).ok_or(Error::Invalid)?;
            if waiting.plan.frame != u32::try_from(at).ok() {
                index += 1;
                continue;
            }
            take(&mut self.waiting_absolutes, index);
            let b = *self
                .styled
                .box_node(waiting.plan.id)
                .ok_or(Error::Invalid)?;
            let style = self.styled.style(b.style).ok_or(Error::Invalid)?;
            let (top, content) = vertical(style, &waiting.plan, block, waiting.static_y);
            let dy = top - waiting.top;
            let end = self.subtree_end(waiting.plan.id)?;
            self.shift(
                waiting.boxes,
                (frame.lines, self.lines.len()),
                (frame.markers, self.markers.len()),
                dy,
                Some((waiting.plan.id.0, end)),
            )?;
            // Its own box, the last of its range, takes its used height.
            let grown = content - waiting.plan.content;
            let own = waiting.boxes.1.checked_sub(1).ok_or(Error::Invalid)?;
            let g = self.boxes.get_mut(own).ok_or(Error::Invalid)?;
            if grown != 0.0 {
                g.content.height = content;
                g.border.height += grown;
                if !coordinate(g.border.y + g.border.height) {
                    return Err(Error::Limit("MAX_COORDINATE"));
                }
            }
            let border = g.border;
            if let Some(rect) = waiting.bounds {
                // An ancestor can also have moved the box while it waited.
                self.bounds(Rect {
                    y: rect.y + (border.y - waiting.top),
                    ..rect
                })?;
            }
            self.bounds(border)?;
        }
        let frame = self.frames.get_mut(at).ok_or(Error::Invalid)?;
        frame.waiting = 0;
        Ok(())
    }
    /// One past the last box of `id`'s subtree: boxes are made in tree
    /// order, a box's subtree after it.
    fn subtree_end(&mut self, id: BoxId) -> Result<usize, Error> {
        let mut up = Some(id);
        while let Some(at) = up {
            self.counters.step(1)?;
            let b = self.styled.box_node(at).ok_or(Error::Invalid)?;
            if let Some(next) = b.next_sibling {
                return Ok(next.0);
            }
            up = b.parent;
        }
        Ok(self.styled.boxes().len())
    }
    /// A re-lay dropped the boxes from `boxes` on: what waited of them
    /// waits no more.
    pub(super) fn drop_waiting(&mut self, boxes: usize) {
        let mut index = 0;
        while let Some(waiting) = self.waiting_absolutes.get(index).copied() {
            if waiting.boxes.0 < boxes {
                index += 1;
                continue;
            }
            take(&mut self.waiting_absolutes, index);
            if let Some(frame) = waiting
                .plan
                .frame
                .and_then(|f| self.frames.get_mut(f as usize))
            {
                frame.waiting = frame.waiting.saturating_sub(1);
            }
        }
    }
}

/// Drops `list[index]`, the last moved into its place.
fn take(list: &mut BudgetVec<Waiting>, index: usize) {
    let last = list.len().saturating_sub(1);
    if index < list.len() {
        list.swap(index, last);
        list.pop();
    }
}
