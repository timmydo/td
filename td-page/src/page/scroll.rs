//! A window's independent positions over a shared immutable layout.
use super::*;
use td_layout::block::ScrollRange;
use td_layout::viewport::Frame;

/// A saved offset for an element in this document. A NodeId includes
/// its generation, so a reused slot does not inherit the old position.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxPosition {
    pub node: NodeId,
    pub pseudo: Option<PseudoElement>,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy)]
struct Space {
    // Nearest scroll port, and clips inside it.
    port: u32,
    clip: Clip,
}

impl Space {
    const PAGE: Self = Self {
        port: NONE,
        clip: Clip::NONE,
    };
}

struct Port {
    range: ScrollRange,
    outer: Space,
    total: Projected,
    child: u32,
    next: u32,
    x: f64,
    y: f64,
}

pub(super) struct Scrolls {
    pub(super) extent: Rect,
    revision: u64,
    ports: BudgetVec<Port>,
    spaces: BudgetVec<Space>,
    thumbs: BudgetVec<u32>,
    thumb_spans: BudgetVec<Span>,
    thumb_bands: BudgetVec<Band>,
    pub(super) boxes: BudgetVec<Band>,
    pub(super) lines: BudgetVec<Band>,
    pub(super) layered: BudgetVec<Band>,
    pub(super) markers: BudgetVec<Band>,
}

#[derive(Clone, Copy)]
pub(super) struct Projected {
    x: f64,
    y: f64,
    pub(super) clip: Clip,
}

impl Projected {
    const PAGE: Self = Self {
        x: 0.0,
        y: 0.0,
        clip: Clip::NONE,
    };
}

fn edges(r: Rect) -> Clip {
    Clip {
        left: r.x as f32,
        top: r.y as f32,
        right: (r.x + r.width) as f32,
        bottom: (r.y + r.height) as f32,
    }
}

fn shifted(clip: Clip, x: f64, y: f64) -> Clip {
    Clip {
        left: clip.left + x as f32,
        right: clip.right + x as f32,
        top: clip.top + y as f32,
        bottom: clip.bottom + y as f32,
    }
}

#[cfg(test)]
thread_local! {
    static LOOKUPS: core::cell::Cell<usize> = const {core::cell::Cell::new(0)};
}

impl Scrolls {
    fn space(&self, at: u32) -> Space {
        self.spaces.get(at as usize).copied().unwrap_or(Space::PAGE)
    }

    pub(super) fn own(&self, at: u32) -> Option<usize> {
        let index = self.space(at).port as usize;
        self.ports
            .get(index)
            .filter(|p| p.range.geometry == at)
            .map(|_| index)
    }

    fn positioned_port(&self, port: u32) -> Option<&Port> {
        #[cfg(test)]
        LOOKUPS.set(LOOKUPS.get() + 1);
        self.ports.get(port as usize)
    }

    fn position(&self, space: Space) -> Projected {
        let mut current = self
            .positioned_port(space.port)
            .map_or(Projected::PAGE, |p| p.total);
        current.clip = current.clip.meet(space.clip);
        current
    }

    fn update(&mut self, index: usize) {
        let Some(port) = self.ports.get(index) else {
            return;
        };
        let outer = self.position(port.outer);
        if let Some(port) = self.ports.get_mut(index) {
            port.total = Projected {
                x: outer.x + port.x,
                y: outer.y + port.y,
                clip: shifted(outer.clip.meet(edges(port.range.port)), port.x, port.y),
            };
        }
    }

    // Change only this port and its descendants, parent before child.
    // An offset or clip lookup during paint is then constant work.
    fn update_subtree(&mut self, root: usize) {
        let mut index = root;
        loop {
            self.update(index);
            let Some(port) = self.ports.get(index) else {
                return;
            };
            if port.child != NONE {
                index = port.child as usize;
                continue;
            }
            loop {
                if index == root {
                    return;
                }
                let Some(port) = self.ports.get(index) else {
                    return;
                };
                if port.next != NONE {
                    index = port.next as usize;
                    break;
                }
                index = port.outer.port as usize;
            }
        }
    }

    pub(super) fn project(&self, at: u32) -> Projected {
        self.position(self.space(at))
    }

    pub(super) fn bytes(&self) -> usize {
        self.ports.capacity() * core::mem::size_of::<Port>()
            + self.spaces.capacity() * core::mem::size_of::<Space>()
            + self.thumbs.capacity() * core::mem::size_of::<u32>()
            + self.thumb_spans.capacity() * core::mem::size_of::<Span>()
            + (self.boxes.capacity()
                + self.thumb_bands.capacity()
                + self.lines.capacity()
                + self.layered.capacity()
                + self.markers.capacity())
                * core::mem::size_of::<Band>()
    }

    fn adjust(&mut self, at: u32, dx: f64, dy: f64, density: f64) -> bool {
        let Some(index) = self.own(at) else {
            return false;
        };
        if self.set(index, dx, dy, density, true) {
            self.update_subtree(index);
            true
        } else {
            false
        }
    }

    fn set(&mut self, index: usize, dx: f64, dy: f64, density: f64, relative: bool) -> bool {
        let Some(p) = self.ports.get_mut(index) else {
            return false;
        };
        let step = |was: f64, delta: f64, limit: Option<f64>| {
            if !delta.is_finite() {
                return was;
            }
            let max = math::ceil(limit.unwrap_or(0.0) * density);
            let next = if relative { was + delta } else { delta };
            math::round(next * density).clamp(0.0, max) / density
        };
        let before = (p.x, p.y);
        p.x = step(p.x, dx, p.range.x);
        p.y = step(p.y, dy, p.range.y);
        let changed = before != (p.x, p.y);
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
        changed
    }

    fn build(
        laid: &Laid,
        memory: &Budget,
        saved: &[BoxPosition],
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Self>, Error> {
        let ranges = laid.layout.scroll_ranges(
            laid.styled.styled(),
            |node, pseudo| laid.node_box(node, pseudo),
            |at| laid.clip_parent(at),
            memory,
            cancel,
        )?;
        if ranges.is_empty() {
            return Ok(None);
        }
        let mut ports = td_alloc::BudgetVec::with_capacity(memory, ranges.len())?;
        let mut spaces = BudgetVec::filled(memory, laid.layout.boxes.len(), Space::PAGE)?;
        for &range in ranges.iter() {
            let slot = spaces
                .get_mut(range.geometry as usize)
                .ok_or(Error::Invalid)?;
            slot.port = u32::try_from(ports.len()).map_err(|_| Error::Invalid)?;
            ports.try_push(Port {
                range,
                outer: Space::PAGE,
                total: Projected::PAGE,
                child: NONE,
                next: NONE,
                x: 0.0,
                y: 0.0,
            })?;
        }
        drop(ranges);
        // The reverse of layout's postorder reaches a port's parent first.
        for (index, g) in laid.layout.boxes.iter().enumerate().rev() {
            if index.is_multiple_of(4096) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                return Err(Error::Cancelled);
            }
            let at = u32::try_from(index).map_err(|_| Error::Invalid)?;
            let mut outer = laid
                .clip_parent(at)
                .and_then(|up| spaces.get(up as usize))
                .copied()
                .unwrap_or(Space::PAGE);
            let slot = spaces.get_mut(index).ok_or(Error::Invalid)?;
            if slot.port != NONE {
                if outer.port <= slot.port {
                    return Err(Error::Invalid);
                }
                let next = ports.get_mut(outer.port as usize).map_or(NONE, |parent| {
                    core::mem::replace(&mut parent.child, slot.port)
                });
                let port = ports.get_mut(slot.port as usize).ok_or(Error::Invalid)?;
                port.outer = outer;
                port.next = next;
            } else {
                if laid.styled.style(g.style).is_some_and(overflow_clips) {
                    let b = g.border;
                    let w = g.border_widths;
                    outer.clip = outer.clip.meet(Clip {
                        left: (b.x + w.left) as f32,
                        top: (b.y + w.top) as f32,
                        right: (b.x + b.width - w.right) as f32,
                        bottom: (b.y + b.height - w.bottom) as f32,
                    });
                }
                *slot = outer;
            }
        }
        let mut result = Self {
            extent: Rect::default(),
            revision: 0,
            thumbs: td_alloc::BudgetVec::with_capacity(memory, ports.len())?,
            thumb_spans: BudgetVec::new(memory)?,
            thumb_bands: BudgetVec::new(memory)?,
            ports,
            spaces,
            boxes: BudgetVec::new(memory)?,
            lines: BudgetVec::new(memory)?,
            layered: BudgetVec::new(memory)?,
            markers: BudgetVec::new(memory)?,
        };
        result.extent = result.page_extent(laid, cancel)?;
        result.index_all(laid, memory, cancel)?;
        for (i, pos) in saved.iter().enumerate() {
            if i.is_multiple_of(4096) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                return Err(Error::Cancelled);
            }
            if let Some(index) = laid
                .node_box(pos.node, pos.pseudo)
                .and_then(|at| result.own(at))
            {
                result.set(index, pos.x, pos.y, laid.want.density(), false);
            }
        }
        for index in (0..result.ports.len()).rev() {
            result.update(index);
        }
        Ok(Some(result))
    }
}

impl Laid {
    /// Opt into inner scrolling on a private view. Share the layout,
    /// paint order and fitted pictures. On refusal the caller can
    /// still show the original unclipped page.
    pub fn with_box_scrolling(
        &self,
        memory: &Budget,
        saved: &[BoxPosition],
        cancel: Option<&AtomicBool>,
    ) -> Result<Self, Error> {
        Ok(Self {
            styled: self.styled.try_clone()?,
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
            pictures: self.pictures.try_clone()?,
            scroll: Scrolls::build(self, memory, saved, cancel)?,
        })
    }

    /// Scroll by CSS px. True if either offset changed.
    pub fn scroll_box(&mut self, at: u32, dx: f64, dy: f64) -> bool {
        let density = self.want.density();
        self.scroll
            .as_mut()
            .is_some_and(|s| s.adjust(at, dx, dy, density))
    }

    /// Remember only moved boxes, independently of the layout's lifetime.
    pub fn box_positions(&self, memory: &Budget) -> Result<BudgetVec<BoxPosition>, BudgetError> {
        let mut saved = BudgetVec::new(memory)?;
        if let Some(scroll) = &self.scroll {
            for p in &scroll.ports {
                if p.x == 0.0 && p.y == 0.0 {
                    continue;
                }
                if let Some(g) = self.geometry(p.range.geometry) {
                    saved.try_push(BoxPosition {
                        node: g.node,
                        pseudo: g.pseudo,
                        x: p.x,
                        y: p.y,
                    })?;
                }
            }
        }
        Ok(saved)
    }

    pub(crate) fn horizontal_offset(&self, at: u32) -> f64 {
        self.scroll
            .as_ref()
            .and_then(|s| s.ports.get(s.own(at)?))
            .map_or(0.0, |p| p.x)
    }

    /// Offer a movement in CSS pixels to the nearest port under a
    /// focused node or pointer. At an edge, try each outer port.
    pub fn scroll_from(
        &mut self,
        focus: Option<NodeId>,
        pointer: Option<(f64, f64)>,
        scroll: (f64, f64),
        dx: f64,
        dy: f64,
    ) -> bool {
        let at = if let Some(node) = focus {
            core::iter::successors(Some(node), |&n| self.tree().document().node(n)?.parent())
                .find_map(|n| self.geometry_of(n))
        } else {
            pointer.and_then(|(x, y)| self.pointed_box(x, y, scroll, false))
        };
        let density = self.want.density();
        let (Some(s), Some(at)) = (self.scroll.as_mut(), at) else {
            return false;
        };
        let mut slot = s.space(at).port;
        while let Some(p) = s.ports.get(slot as usize) {
            let parent = p.outer.port;
            let port = p.range.geometry;
            if s.adjust(port, dx, dy, density) {
                return true;
            }
            slot = parent;
        }
        false
    }

    /// Bring a block's border into its parents' ports.
    pub fn reveal_element(&mut self, node: NodeId) {
        let Some(at) = self.geometry_of(node) else {
            return;
        };
        let Some(parent) = self.clip_parent(at) else {
            return;
        };
        if let Some(g) = self.geometry(at) {
            self.reveal_rect(parent, g.border, None);
        }
    }

    /// Within this view, each movement invalidates text continuations.
    pub fn scroll_revision(&self) -> u64 {
        self.scroll.as_ref().map_or(0, |s| s.revision)
    }

    pub fn box_scrolling(&self) -> bool {
        self.scroll.is_some()
    }
    pub(crate) fn motion(&self, at: Option<u32>) -> (f64, f64) {
        match (&self.scroll, at) {
            (Some(s), Some(at)) => {
                let p = s.project(at);
                (p.x, p.y)
            }
            _ => (0.0, 0.0),
        }
    }

    pub(crate) fn moved_frame(&self, at: Option<u32>, frame: &Frame) -> Frame {
        let (x, y) = self.motion(at);
        Frame {
            x: frame
                .x
                .saturating_sub(math::round(x * frame.density()) as i64),
            y: frame
                .y
                .saturating_sub(math::round(y * frame.density()) as i64),
            ..*frame
        }
    }
}

// The nearest common port of a chunk. Its contents can move
// independently inside the child ports, never beyond their edges.
#[derive(Clone, Copy)]
pub(super) struct Band {
    port: u32,
    top: f64,
    bottom: f64,
}

impl Band {
    fn ascend(&mut self, ports: &[Port]) -> Result<(), Error> {
        let p = ports.get(self.port as usize).ok_or(Error::Invalid)?;
        let rect = p.range.port;
        self.top = rect.y;
        self.bottom = rect.y + rect.height;
        self.port = p.outer.port;
        Ok(())
    }

    fn include(&mut self, mut next: Band, ports: &[Port]) -> Result<(), Error> {
        // Port indices follow postorder. The earlier index is never
        // an ancestor of the later one, and NONE is above them all.
        while self.port != next.port {
            if self.port < next.port {
                self.ascend(ports)?;
            } else {
                next.ascend(ports)?;
            }
        }
        self.top = self.top.min(next.top);
        self.bottom = self.bottom.max(next.bottom);
        Ok(())
    }
}

impl Scrolls {
    fn index(
        &self,
        memory: &Budget,
        spans: &[Span],
        count: usize,
        owner: impl Fn(usize) -> Option<u32>,
        cancel: Option<&AtomicBool>,
    ) -> Result<BudgetVec<Band>, Error> {
        let mut bands = td_alloc::BudgetVec::with_capacity(memory, spans.len())?;
        for (chunk, span) in spans.iter().enumerate() {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(Error::Cancelled);
            }
            let from = chunk * CHUNK;
            let band = |i| Band {
                port: owner(i).map_or(NONE, |at| self.space(at).port),
                top: span.top,
                bottom: span.bottom,
            };
            let mut bounds = band(from);
            for i in from + 1..(from + CHUNK).min(count) {
                bounds.include(band(i), &self.ports)?;
            }
            bands.try_push(bounds)?;
        }
        Ok(bands)
    }

    // Layout counts the uncut content so plain views can reach it.
    // For a scrolling view the page stops at each outer port. Its
    // descendants contribute only to that port's own range.
    fn page_extent(&self, laid: &Laid, cancel: Option<&AtomicBool>) -> Result<Rect, Error> {
        let mut area = Rect::default();
        let raw = laid.layout.overflow;
        if laid.layout.height > raw.y + raw.height {
            area.height = laid.layout.height;
        }
        let check = |i: usize| {
            if i.is_multiple_of(4096) && cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        };
        let moving = |owner: Option<u32>| owner.is_some_and(|at| self.space(at).port != NONE);
        let mut include = |x: f64, y: f64| {
            area.width = area.width.max(x);
            area.height = area.height.max(y);
        };
        for (i, &at) in laid.painted().iter().enumerate() {
            check(i)?;
            if !laid.pinned(at) && !moving(laid.clip_parent(at)) {
                if let Some(g) = laid.geometry(at) {
                    let b = g.border;
                    include(b.x + b.width, b.y + b.height);
                }
            }
        }
        for (i, line) in laid.lines().iter().enumerate() {
            check(i)?;
            let block = laid.line_geometry(line);
            if !moving(block) && !block.is_some_and(|at| laid.pinned(at)) {
                include(crate::text::horizontal(line).1, line.y + line.height);
                for image in line.replaced.iter() {
                    include(image.x + image.width, image.y + image.height);
                }
            }
        }
        for (i, m) in laid.layout.markers.iter().enumerate() {
            check(i)?;
            let at = laid.geometry_of(m.item);
            let owner = if m.inside {
                at
            } else {
                at.and_then(|g| laid.clip_parent(g))
            };
            if !moving(owner) && !at.is_some_and(|g| laid.pinned(g)) {
                include(m.x + m.width, m.y + m.height);
            }
        }
        Ok(area)
    }

    fn index_all(
        &mut self,
        laid: &Laid,
        memory: &Budget,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), Error> {
        let line = |i: usize| laid.lines().get(i).and_then(|l| laid.line_geometry(l));
        let marker = |i: usize| {
            let m = laid.layout.markers.get(i)?;
            let at = laid.geometry_of(m.item)?;
            if m.inside {
                Some(at)
            } else {
                laid.clip_parent(at)
            }
        };
        for p in &self.ports {
            self.thumbs.try_push(p.range.geometry)?;
        }
        self.thumbs
            .sort_unstable_by_key(|&at| (laid.inner_layer(at), at));
        self.thumb_spans = chunks(&self.thumbs, memory, |&at| {
            let b = laid.geometry(at)?.border;
            Some(Extent::over(b.y, b.y + b.height, b.y, b.y + b.height))
        })?;
        self.thumb_bands = self.index(
            memory,
            &self.thumb_spans,
            self.thumbs.len(),
            |i| laid.clip_parent(*self.thumbs.get(i)?),
            cancel,
        )?;
        self.boxes = self.index(
            memory,
            &laid.box_spans,
            laid.painted.len(),
            |i| laid.clip_parent(*laid.painted.get(i)?),
            cancel,
        )?;
        self.lines = self.index(memory, &laid.line_spans, laid.lines().len(), line, cancel)?;
        if let Some(s) = &laid.stacked {
            self.layered = self.index(
                memory,
                &s.line_spans,
                s.lines.len(),
                |i| line(*s.lines.get(i)? as usize),
                cancel,
            )?;
            self.markers = self.index(
                memory,
                &s.marker_spans,
                s.markers.len(),
                |i| marker(*s.markers.get(i)? as usize),
                cancel,
            )?;
        } else {
            self.markers = self.index(
                memory,
                &laid.marker_spans,
                laid.layout.markers.len(),
                marker,
                cancel,
            )?;
        }
        Ok(())
    }

    pub(super) fn span(&self, bands: &[Band], index: usize, mut span: Span) -> Span {
        let Some(&Band { port, top, bottom }) = bands.get(index) else {
            return span;
        };
        span.top = top;
        span.bottom = bottom;
        if port != NONE {
            let p = self.position(Space {
                port,
                clip: Clip::NONE,
            });
            span.top = top.max(f64::from(p.clip.top)) - p.y;
            span.bottom = bottom.min(f64::from(p.clip.bottom)) - p.y;
            if span.top >= span.bottom {
                return Span::EMPTY;
            }
        }
        span
    }
}

impl Laid {
    pub(crate) fn visible_line_span(&self, index: usize, span: Span) -> Span {
        self.scroll
            .as_ref()
            .map_or(span, |s| s.span(&s.lines, index, span))
    }

    /// Reveal a text place from its innermost port outwards. Page
    /// scrolling, if needed, follows this operation in the window.
    pub fn reveal_in_boxes(&mut self, measure: &mut dyn FontMetrics, place: crate::text::Place) {
        self.reveal_place(measure, place, None);
    }

    /// Align a fragment target at its scroll margin within each port.
    pub fn reveal_fragment(
        &mut self,
        measure: &mut dyn FontMetrics,
        place: crate::text::Place,
        margin: f64,
    ) {
        self.reveal_place(measure, place, Some(margin));
    }

    fn reveal_place(
        &mut self,
        measure: &mut dyn FontMetrics,
        place: crate::text::Place,
        margin: Option<f64>,
    ) {
        if self.scroll.is_none() {
            return;
        }
        let Some((i, x)) = crate::text::locate(self, measure, place) else {
            return;
        };
        let Some(line) = self.lines().get(i) else {
            return;
        };
        let Some(block) = self.line_geometry(line) else {
            return;
        };
        self.reveal_rect(
            block,
            Rect {
                x,
                y: line.y,
                width: 1.0 / self.want.density(),
                height: line.height,
            },
            margin,
        );
    }

    fn reveal_rect(&mut self, block: u32, rect: Rect, margin: Option<f64>) {
        let Rect {
            mut x,
            mut y,
            width,
            height,
        } = rect;
        let density = self.want.density();
        let Some(s) = self.scroll.as_mut() else {
            return;
        };
        let mut slot = s.space(block).port;
        let mut changed = None;
        while let Some(port) = s.ports.get(slot as usize) {
            let range = port.range;
            let r = range.port;
            let dx = reveal(x - port.x, width, r.x, r.width);
            let dy = match margin {
                Some(top) => y - port.y - r.y - top,
                None => reveal(y - port.y, height, r.y, r.height),
            };
            if s.set(slot as usize, dx, dy, density, true) {
                changed = Some(slot);
            }
            let Some(port) = s.ports.get(slot as usize) else {
                break;
            };
            x -= port.x;
            y -= port.y;
            slot = port.outer.port;
        }
        if let Some(root) = changed {
            s.update_subtree(root as usize);
        }
    }

    pub(crate) fn page_size(&self) -> (Rect, f64) {
        self.scroll
            .as_ref()
            .map_or((self.layout.overflow, self.layout.height), |s| {
                (s.extent, s.extent.height)
            })
    }

    pub fn inner_line(&self, line: &Line) -> bool {
        self.scroll.as_ref().is_some_and(|s| {
            self.line_geometry(line)
                .is_some_and(|at| s.space(at).port != NONE)
        })
    }

    pub fn line_y(&self, line: &Line) -> f64 {
        line.y - self.motion(self.line_geometry(line)).1
    }

    /// Shared by drawing and pointing. Each overlay thumb lies inside
    /// the padding edge, clipped by the same parents as the border.
    pub(crate) fn thumbs(&self, at: u32, frame: &Frame) -> [Option<td_draw::Rect>; 2] {
        let empty = [None; 2];
        let Some(s) = &self.scroll else { return empty };
        let Some(port) = s.own(at).and_then(|i| s.ports.get(i)) else {
            return empty;
        };
        if self.faded(at)
            || self
                .geometry(at)
                .is_none_or(|g| invisible(self.styled(), g.style))
        {
            return empty;
        }
        let frame = self.moved_frame(self.clip_parent(at), frame);
        let Some(clip) = frame.clip(self.outer_clip(at)) else {
            return empty;
        };
        let r = port.range.port;
        let Some(rect) = frame.rect(r.x, r.y, r.width, r.height) else {
            return empty;
        };
        let thickness = frame
            .stroke()
            .saturating_mul(4)
            .min(rect.width / 3)
            .min(rect.height / 3);
        let horizontal = port
            .range
            .x
            .map(|max| {
                let (offset, width) = thumb(rect.width, r.width, thickness, port.x, max);
                td_draw::Rect {
                    x: rect.x.saturating_add(i64::from(offset)),
                    y: rect.y.saturating_add(i64::from(rect.height - thickness)),
                    width,
                    height: thickness,
                }
            })
            .and_then(|r| r.intersection(clip));
        let vertical = port
            .range
            .y
            .map(|max| {
                let (offset, height) = thumb(rect.height, r.height, thickness, port.y, max);
                td_draw::Rect {
                    x: rect.x.saturating_add(i64::from(rect.width - thickness)),
                    y: rect.y.saturating_add(i64::from(offset)),
                    width: thickness,
                    height,
                }
            })
            .and_then(|r| r.intersection(clip));
        [horizontal, vertical]
    }

    // A stacking context paints its own background in an earlier
    // layer than its in-flow children. Thumbs lie over those children.
    pub(crate) fn layer_thumbs(&self, layer: usize) -> Option<Run<'_>> {
        let s = self.scroll.as_ref()?;
        let from = s.thumbs.partition_point(|&at| self.inner_layer(at) < layer);
        let to = s
            .thumbs
            .partition_point(|&at| self.inner_layer(at) <= layer);
        Some(Run {
            order: Some(&s.thumbs),
            spans: &s.thumb_spans,
            range: from..to,
            motion: Some((s, &s.thumb_bands)),
        })
    }

    pub(crate) fn thumb_at(&self, frame: &Frame, x: i64, y: i64) -> bool {
        let mut work = usize::MAX;
        self.thumb_over(frame, x, y, None, &mut work)
            .unwrap_or(true)
    }

    pub(crate) fn thumb_over(
        &self,
        frame: &Frame,
        x: i64,
        y: i64,
        mut cover: Option<usize>,
        work: &mut usize,
    ) -> Option<bool> {
        let Some(s) = self.scroll.as_ref() else {
            return Some(false);
        };
        let scroll = frame.scroll();
        let py = y.saturating_sub(frame.y) as f64 / frame.density();
        let px = x.saturating_sub(frame.x) as f64 / frame.density();
        for (chunk, &raw) in s.thumb_spans.iter().enumerate() {
            *work = work.checked_sub(1)?;
            let span = s.span(&s.thumb_bands, chunk, raw);
            // Paint rounds the port edges to the device pixel grid.
            let holds = |y: f64| span.meets(y, y + 1.0 / frame.density());
            if !holds(py) && !holds(py - scroll.1) {
                continue;
            }
            let start = chunk * CHUNK;
            let end = (start + CHUNK).min(s.thumbs.len());
            for &at in s.thumbs.get(start..end).unwrap_or(&[]) {
                *work = work.checked_sub(1)?;
                let f = if self.pinned(at) {
                    frame.pinned()
                } else {
                    *frame
                };
                if self
                    .thumbs(at, &f)
                    .into_iter()
                    .flatten()
                    .any(|r| r.contains(x, y))
                    && *cover.get_or_insert_with(|| self.layer_at(px, py, scroll))
                        <= self.inner_layer(at)
                {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
}

fn reveal(start: f64, size: f64, edge: f64, room: f64) -> f64 {
    if start < edge || size > room {
        start - edge
    } else {
        (start + size - edge - room).max(0.0)
    }
}

fn thumb(track: u32, view: f64, thickness: u32, position: f64, limit: f64) -> (u32, u32) {
    let len = (math::round(f64::from(track) * view / (view + limit)) as u32)
        .max(thickness.saturating_mul(2))
        .min(track);
    let offset = if limit > 0.0 {
        math::round(f64::from(track - len) * (position / limit).min(1.0)) as u32
    } else {
        0
    };
    (offset, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used)]
    fn nested_reveal_refreshes_each_moved_port_once() {
        let memory = Budget::new(4 << 20).unwrap();
        let html="<body style=margin:0><div style='height:30px;overflow:auto'><div style='height:50px'></div>\
            <div style='height:30px;overflow:auto'><div style='height:50px'></div>word</div></div>";
        let mut page = crate::page::tests::laid(html)
            .with_box_scrolling(&memory, &[], None)
            .unwrap();
        let hit = crate::search::find(&page, "word", &memory)
            .unwrap()
            .first()
            .unwrap()
            .start;
        let mut m = crate::pipeline::tests::measure(crate::page::tests::WANT);
        LOOKUPS.set(0);
        page.reveal_in_boxes(&mut m, hit);
        assert_eq!(page.box_positions(&memory).unwrap().len(), 2);
        assert_eq!(LOOKUPS.get(), 2);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn one_clip_lookup_is_independent_of_nesting_depth() {
        let memory = Budget::new(4 << 20).unwrap();
        let html = format!(
            "<body>{}<div id=inner>word</div>{}",
            "<div style='overflow:scroll'>".repeat(40),
            "</div>".repeat(40)
        );
        let page = crate::page::tests::laid(&html)
            .with_box_scrolling(&memory, &[], None)
            .unwrap();
        let inner = page
            .geometry_of(page.tree().target("inner").unwrap())
            .unwrap();
        LOOKUPS.set(0);
        assert_ne!(page.clip(inner), Clip::NONE);
        assert_eq!(LOOKUPS.get(), 1);
    }
}
