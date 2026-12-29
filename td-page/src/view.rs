//! What the window shows of a laid page (td-web/DESIGN.md §10, "Places, find,
//! selection and links" and "Scrolling"): where it is scrolled to in
//! device pixels, the focused link, find's matches and the selection,
//! and the top's place kept through a relayout.

use crate::page::{Laid, CHUNK};
use crate::search::Hit;
use crate::text::{self, Item, Piece, Place};
use td_alloc::BudgetVec;
use td_html::document::NodeId;
use td_layout::inline::FontMetrics;
use td_layout::viewport::Frame;
use td_math::f64 as math;

pub use td_layout::viewport::Pane;

/// Two places, the first where a selection began.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Selection {
    pub anchor: Place,
    pub focus: Place,
}

impl Selection {
    /// Its places in order; none when empty.
    pub fn range(self) -> Option<(Place, Place)> {
        let (start, end) = if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        };
        (start != end).then_some((start, end))
    }
}

/// A point on a form control (`View::control_at`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlPoint {
    pub node: NodeId,
    pub style: td_layout::StyleId,
    /// Its box's width, in CSS px.
    pub width: f64,
    /// The point's distance from its box's left edge, in CSS px.
    pub x: f64,
    /// Its box's height, in CSS px.
    pub height: f64,
    /// The point's distance from its box's top edge, in CSS px.
    pub y: f64,
}

struct Pointed {
    node: Option<NodeId>,
    action: Option<NodeId>,
    layer: usize,
}

/// What the reader sees, kept through a relayout: the place the first
/// line reaching below the pane's top begins, and the CSS px from that
/// line's top to the pane's.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Anchor {
    pub place: Place,
    pub dy: f64,
}

#[derive(Default)]
pub struct View {
    /// Scrolled down and across, in device pixels.
    pub y: i64,
    pub x: i64,
    /// The focused link: its index in the view's ring (`ring`).
    pub focus: Option<usize>,
    /// Form controls take focus as links do: the ring is the laid
    /// focusables, not the links alone (td-web's, not td-mail's).
    pub controls: bool,
    pub hits: Option<BudgetVec<Hit>>,
    /// The match last shown.
    pub at: usize,
    pub selection: Option<Selection>,
    /// Fixed boxes scroll with the page, painted and pointed at alike:
    /// td-mail's, whose parts are stacked in one pane, no part a viewport
    /// of its own (td-web/DESIGN.md §10, "Fixed boxes").
    pub fixed_scrolls: bool,
}

impl View {
    /// What focus steps over: the laid focusables, links and controls,
    /// when the view takes controls, else the laid links.
    pub fn ring<'a>(&self, laid: &'a Laid) -> &'a [(NodeId, u32)] {
        if self.controls {
            laid.focusables()
        } else {
            laid.links()
        }
    }

    pub fn hits(&self) -> &[Hit] {
        self.hits.as_ref().map_or(&[], |hits| hits.as_slice())
    }

    /// The frame painting from this view puts the page in: a fixed box
    /// where the page lies unscrolled, but where `fixed_scrolls`.
    pub fn frame(&self, pane: &Pane) -> Frame {
        let frame = pane.frame(self.x, self.y);
        if self.fixed_scrolls {
            Frame {
                fixed: (frame.x, frame.y),
                ..frame
            }
        } else {
            frame
        }
    }

    /// Scrolled into the page's extent.
    pub fn clamp(&mut self, laid: &Laid, pane: &Pane) {
        let (area, height) = laid.page_size();
        let (right, bottom) = pane.scroll_limits(area, height);
        self.x = self.x.clamp(0, right);
        self.y = self.y.clamp(0, bottom);
    }

    pub fn scroll(&mut self, laid: &Laid, pane: &Pane, dy: i64, dx: i64) {
        self.y = self.y.saturating_add(dy);
        self.x = self.x.saturating_add(dx);
        self.clamp(laid, pane);
    }

    pub fn home(&mut self) {
        self.y = 0;
        self.x = 0;
    }

    pub fn end(&mut self, laid: &Laid, pane: &Pane) {
        self.y = i64::MAX;
        self.clamp(laid, pane);
    }

    /// Scrolls so line `at`, and `x` CSS px along it, are in the pane; a
    /// fixed box's line is in it however the page is scrolled.
    pub fn show_line(&mut self, laid: &Laid, pane: &Pane, at: usize, x: Option<f64>) {
        let Some(line) = laid
            .lines()
            .get(at)
            .filter(|l| !stays(self.fixed_scrolls, laid, l))
        else {
            return;
        };
        let (dx, dy) = laid.motion(laid.line_geometry(line));
        self.scroll_to(pane, line.y - dy, line.height);
        if let Some(x) = x.map(|x| x - dx) {
            let s = pane.density();
            let x = math::round(x * s) as i64;
            let margin = pane.line;
            if x < self.x {
                self.x = (x - margin).max(0);
            } else if x > self.x + pane.width() {
                self.x = x - pane.width() + margin;
            }
        }
        self.clamp(laid, pane);
    }

    /// Scrolls a box of the layout into the pane, down and across, its
    /// top and its left first where it is taller or wider.
    pub fn show_box(&mut self, laid: &Laid, pane: &Pane, b: td_layout::block::Rect) {
        let s = pane.density();
        let top = math::floor(b.y * s) as i64;
        let bottom = math::ceil((b.y + b.height) * s) as i64;
        if bottom - top > pane.height() {
            self.y = top;
        } else {
            self.scroll_to(pane, b.y, b.height);
        }
        let left = math::floor(b.x * s) as i64;
        let right = math::ceil((b.x + b.width) * s) as i64;
        if left < self.x || right - left > pane.width() {
            self.x = left;
        } else if right > self.x + pane.width() {
            self.x = right - pane.width();
        }
        self.clamp(laid, pane);
    }

    fn scroll_to(&mut self, pane: &Pane, y: f64, height: f64) {
        let s = pane.density();
        let top = math::floor(y * s) as i64;
        let bottom = math::ceil((y + height) * s) as i64;
        if top < self.y {
            self.y = top;
        } else if bottom > self.y + pane.height() {
            self.y = bottom - pane.height();
        }
    }

    /// Scrolls `place` into the pane.
    pub fn reveal(
        &mut self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        place: Place,
    ) {
        if let Some((at, x)) = text::locate(laid, measure, place) {
            self.show_line(laid, pane, at, Some(x));
        }
    }

    /// The page's lines meeting the pane as it is scrolled, by index: not
    /// a fixed box's, which is shown wherever it is scrolled and scrolls
    /// nothing, so neither anchors the top nor starts a step from the
    /// screen.
    fn lines_shown<'a>(&self, laid: &'a Laid, pane: &Pane) -> impl Iterator<Item = usize> + 'a {
        let (top, bottom) = pane.visible_y(self.y);
        let count = laid.lines().len();
        let scrolls = self.fixed_scrolls;
        laid.line_spans()
            .iter()
            .enumerate()
            .filter_map(move |(i, &s)| laid.visible_line_span(i, s).meets(top, bottom).then_some(i))
            .flat_map(move |chunk| (chunk * CHUNK)..((chunk + 1) * CHUNK).min(count))
            .filter(move |&at| {
                laid.lines().get(at).is_some_and(|l| {
                    let clip = laid.line_clip(l);
                    let start = l.y.max(f64::from(clip.top));
                    let end = (l.y + l.height).min(f64::from(clip.bottom));
                    let dy = laid.motion(laid.line_geometry(l)).1;
                    clip.left < clip.right
                        && start < end
                        && start - dy < bottom
                        && end - dy > top
                        && !stays(scrolls, laid, l)
                })
            })
    }

    /// Prefer visible text in flow. A stuck line anchors only a pane
    /// with no other text, using its original position across rebuilds.
    pub fn anchor(&self, laid: &Laid, pane: &Pane) -> Option<Anchor> {
        let (top, _) = pane.visible_y(self.y);
        self.lines_shown(laid, pane)
            .filter_map(|at| {
                let line = laid.lines().get(at)?;
                let (place, _) = text::bounds(laid, line)?;
                let (y, flow) = laid.line_positions(line);
                Some((
                    y != flow,
                    y,
                    Anchor {
                        place,
                        dy: top - flow,
                    },
                ))
            })
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)))
            .map(|(_, _, anchor)| anchor)
    }

    /// Shows `anchor`'s line at its offset again.
    pub fn restore(&mut self, laid: &Laid, pane: &Pane, anchor: Anchor) {
        let at = text::line_of(laid, anchor.place);
        if let Some(line) = laid.lines().get(at) {
            self.y = math::round((laid.line_positions(line).1 + anchor.dy) * pane.density()) as i64;
        }
        self.clamp(laid, pane);
    }

    /// The status row's place: the last line shown whole, counted from
    /// one, of the layout's lines.
    pub fn bottom(&self, laid: &Laid, pane: &Pane) -> (usize, usize) {
        let (top, bottom) = pane.visible_y(self.y);
        let whole = self
            .lines_shown(laid, pane)
            .filter(|&at| {
                laid.lines().get(at).is_some_and(|l| {
                    let (y, flow) = laid.line_positions(l);
                    y == flow && y >= top - 0.5 && y + l.height <= bottom + 0.5
                })
            })
            .max();
        let shown = whole.map_or(0, |at| at + 1);
        (shown, laid.lines().len())
    }

    /// A point of the window as the page's CSS px.
    pub fn point(&self, pane: &Pane, x: i64, y: i64) -> (f64, f64) {
        let frame = self.frame(pane);
        let s = pane.density();
        ((x - frame.x) as f64 / s, (y - frame.y) as f64 / s)
    }

    /// The place nearest a point of the window, and the piece under it.
    pub fn spot(
        &self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        x: i64,
        y: i64,
    ) -> Option<(Place, Option<Item>)> {
        if laid.thumb_at(&self.frame(pane), x, y) {
            return None;
        }
        let (x, y) = self.point(pane, x, y);
        text::place_at_scrolled(laid, measure, x, y, self.frame(pane).scroll())
    }

    /// The snapshot node under a point. Unlike a link hit, this also
    /// identifies ordinary text and the empty area of a block.
    pub fn node_at(
        &self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        x: i64,
        y: i64,
    ) -> Option<NodeId> {
        if laid.thumb_at(&self.frame(pane), x, y) {
            return None;
        }
        if !pane.rect.contains(x, y) {
            return None;
        }
        let hit = self.pointed(laid, measure, pane, x, y);
        let (px, py) = self.point(pane, x, y);
        let top = laid.pointed_box(px, py, self.frame(pane).scroll(), false);
        if let Some(hit) = hit {
            if let Some(node) = hit.node {
                if top.is_none_or(|at| laid.layer(at) <= hit.layer) {
                    return Some(node);
                }
            }
        }
        Some(laid.geometry(top?)?.node)
    }

    /// The link under a point of the window: its index among the laid
    /// links.
    pub fn link_at(
        &self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        x: i64,
        y: i64,
    ) -> Option<usize> {
        if laid.thumb_at(&self.frame(pane), x, y) {
            return None;
        }
        let hit = self.pointed(laid, measure, pane, x, y);
        if let Some(action) = hit.as_ref().and_then(|hit| hit.action) {
            return self.index_of(laid, action);
        }
        if !self.controls || !laid.tree().disclosures() || !pane.rect.contains(x, y) {
            return None;
        }
        let (px, py) = self.point(pane, x, y);
        let node = laid.control_box_at(px, py, self.frame(pane).scroll())?;
        if !laid.tree().is_summary(node)
            || hit.is_some_and(|hit| {
                laid.geometry_of(node)
                    .is_some_and(|at| hit.layer > laid.inner_layer(at))
                    && hit.node.is_some()
                    && !core::iter::successors(hit.node, |&id| {
                        laid.tree().document().node(id)?.parent()
                    })
                    .any(|id| id == node)
            })
        {
            return None;
        }
        self.index_of(laid, node)
    }

    /// The piece or control and any default action in the view's ring.
    fn pointed(
        &self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        x: i64,
        y: i64,
    ) -> Option<Pointed> {
        if !pane.rect.contains(x, y) {
            return None;
        }
        let (px, py) = self.point(pane, x, y);
        let scroll = self.frame(pane).scroll();
        // A block-level control is on no line, and a `button` element
        // holds lines of its own: each pointed at by its box.
        if self.controls {
            if let Some(node) = laid
                .control_box_at(px, py, scroll)
                .filter(|&node| !laid.tree().is_summary(node))
            {
                let layer = laid.geometry_of(node).map_or(0, |at| laid.inner_layer(at));
                return Some(Pointed {
                    node: Some(node),
                    action: Some(node),
                    layer,
                });
            }
        }
        let Some(item) = text::item_at(laid, measure, px, py, scroll) else {
            // Generated text is no piece, but its link is pointed at
            // through it, as an icon a `::before` draws in a link.
            // Nor is a pseudo-element's box, but its link is pointed at
            // over it.
            let (node, layer) = match text::generated_hit(laid, px, py, scroll)
                .or_else(|| text::inline_hit(laid, px, py, scroll))
            {
                Some(hit) => hit,
                None => {
                    let at = laid.pseudo_at(px, py, scroll)?;
                    (laid.geometry(at)?.node, laid.layer(at))
                }
            };
            return Some(Pointed {
                node: Some(node),
                action: laid.tree().link(node),
                layer,
            });
        };
        let line = laid.lines().get(text::line_of(laid, item.start))?;
        // A pseudo-element's box painted over the line takes the point
        // from it, as a link stretched over its card from the card's
        // text: its link, or none.
        if let Some(at) = laid.pseudo_over(line, px, py, scroll) {
            return Some(Pointed {
                node: Some(laid.geometry(at)?.node),
                action: laid.link_of(at),
                layer: laid.layer(at),
            });
        }
        let layer = laid
            .line_geometry(line)
            .map_or(0, |at| laid.inner_layer(at));
        let (_, ly) = text::line_point(laid, line, (px, py), scroll);
        let (node, style, drawn, atomic) = match item.piece {
            Piece::Text(i) => line
                .fragments
                .get(i)
                .map(|f| (f.node, f.style, false, false)),
            Piece::Replaced(i) => line
                .replaced
                .get(i)
                .map(|r| (r.node, r.style, drawn_at(laid, r, ly), r.atomic)),
        }?;
        // A control drawn under the point is its own ring entry, before
        // any link it is in; one not (hidden, of `pointer-events: none`,
        // or the point beside its box in a taller line) is the link's, as
        // the rest of the line is, where the link takes the point.
        if self.controls && drawn && crate::controls::is_control(laid.tree().document(), node) {
            return Some(Pointed {
                node: Some(node),
                action: Some(node),
                layer,
            });
        }
        if !laid.takes_point(node, style) {
            return None;
        }
        let link = laid.tree().link(node);
        let node = if atomic || crate::page::invisible(laid.styled(), style) {
            None
        } else if laid.inert_style(style) {
            link
        } else if matches!(item.piece, Piece::Replaced(_)) && !drawn {
            None
        } else {
            Some(node)
        };
        Some(Pointed {
            node,
            action: link,
            layer,
        })
    }

    /// The form control drawn under a point of the window: its node, its
    /// style, its box's width and the point's distance from its box's
    /// left edge, in CSS px, a fixed box's met where it is drawn; what a
    /// click in a text field places its caret by.
    pub fn control_at(
        &self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        x: i64,
        y: i64,
    ) -> Option<ControlPoint> {
        if laid.thumb_at(&self.frame(pane), x, y) {
            return None;
        }
        if !self.controls || !pane.rect.contains(x, y) {
            return None;
        }
        let (px, py) = self.point(pane, x, y);
        let scroll = self.frame(pane).scroll();
        if let Some(node) = laid
            .control_box_at(px, py, scroll)
            .filter(|&node| !laid.tree().is_summary(node))
        {
            let at = laid.geometry_of(node)?;
            let g = laid.geometry(at)?;
            let (gx, gy) = laid.point_for(at, (px, py), scroll);
            return Some(ControlPoint {
                node,
                style: g.style,
                width: g.border.width,
                x: gx - g.border.x,
                height: g.border.height,
                y: gy - g.border.y,
            });
        }
        let item = text::item_at(laid, measure, px, py, scroll)?;
        let line = laid.lines().get(text::line_of(laid, item.start))?;
        let Piece::Replaced(i) = item.piece else {
            return None;
        };
        let r = line.replaced.get(i)?;
        let (lx, ly) = text::line_point(laid, line, (px, py), scroll);
        let drawn = drawn_at(laid, r, ly);
        (drawn && crate::controls::is_control(laid.tree().document(), r.node)).then_some(
            ControlPoint {
                node: r.node,
                style: r.style,
                width: r.width,
                x: lx - r.x,
                height: r.height,
                y: ly - r.y,
            },
        )
    }

    /// Steps the focused link forward or back in tree order, showing it;
    /// with none focused, from the screen: the first link on a line
    /// shown or after, or the last on a line shown or before, else round.
    /// A link's first line is not in tree order past a float's lines, so
    /// the links are scanned.
    pub fn step_link(
        &mut self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        forward: bool,
    ) {
        let links = self.ring(laid);
        let count = links.len();
        if count == 0 {
            return;
        }
        let next = match (self.focus, forward) {
            (None, true) => self
                .lines_shown(laid, pane)
                .min()
                .and_then(|top| links.iter().position(|&(_, line)| line as usize >= top))
                .unwrap_or(0),
            (None, false) => self
                .lines_shown(laid, pane)
                .max()
                .and_then(|bottom| links.iter().rposition(|&(_, line)| line as usize <= bottom))
                .unwrap_or(count - 1),
            (Some(at), true) => (at + 1) % count,
            (Some(at), false) => (at + count - 1) % count,
        };
        self.focus_entry(laid, measure, pane, next);
    }

    /// Focuses ring entry `at`, showing it: a block-level control or a
    /// `button` by its box, else its first place.
    pub fn focus_entry(
        &mut self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        at: usize,
    ) {
        self.focus = Some(at);
        if let Some(&(link, line)) = self.ring(laid).get(at) {
            if let Some(border) = laid.control_box(link) {
                // A fixed box's control is shown however it is scrolled.
                if !self.fixed_scrolls && laid.geometry_of(link).is_some_and(|g| laid.pinned(g)) {
                    return;
                }
                return self.show_box(laid, pane, border);
            }
            let place = first_place(laid, link, line as usize);
            match place {
                Some(place) => self.reveal(laid, measure, pane, place),
                None => self.show_line(laid, pane, line as usize, None),
            }
        }
    }

    /// Steps to the next or previous match, selecting it and showing it.
    pub fn step_hit(
        &mut self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        forward: bool,
    ) {
        let count = self.hits().len();
        if count == 0 {
            return;
        }
        self.at = if forward {
            (self.at + 1) % count
        } else {
            (self.at + count - 1) % count
        };
        self.show_hit(laid, measure, pane);
    }

    /// Selects match `at` and shows it.
    pub fn show_hit(&mut self, laid: &Laid, measure: &mut dyn FontMetrics, pane: &Pane) {
        if let Some(hit) = self.hits().get(self.at).copied() {
            self.selection = Some(Selection {
                anchor: hit.start,
                focus: hit.end,
            });
            self.reveal(laid, measure, pane, hit.end);
            self.reveal(laid, measure, pane, hit.start);
        }
    }

    /// The first match at or after the top's place.
    pub fn first_hit_shown(&self, laid: &Laid, pane: &Pane) -> usize {
        let top = self
            .anchor(laid, pane)
            .map_or(Place::default(), |a| a.place);
        let at = self.hits().partition_point(|hit| hit.start < top);
        if at >= self.hits().len() {
            0
        } else {
            at
        }
    }
}

/// A link's index among the laid links.
pub fn link_index(laid: &Laid, link: NodeId) -> Option<usize> {
    index_in(laid, laid.links(), link)
}

/// `node`'s index in `ring`, a list in tree order.
fn index_in(laid: &Laid, ring: &[(NodeId, u32)], node: NodeId) -> Option<usize> {
    let rank = laid.tree().rank(node);
    let at = ring.partition_point(|&(n, _)| laid.tree().rank(n) < rank);
    ring.get(at).filter(|(n, _)| *n == node).map(|_| at)
}

impl View {
    /// A link's or a control's index in the view's ring.
    pub fn index_of(&self, laid: &Laid, node: NodeId) -> Option<usize> {
        index_in(laid, self.ring(laid), node)
    }
}

/// Whether `line` stays put as the view scrolls: a fixed box's, where
/// fixed boxes do not scroll with the page (`View::fixed_scrolls`).
fn stays(fixed_scrolls: bool, laid: &Laid, line: &td_layout::inline::Line) -> bool {
    !fixed_scrolls && text::pinned(laid, line)
}

/// Whether replaced box `r` is drawn at layout row `py` for a pointer:
/// within its own box, not only its line's, shown, and not of
/// `pointer-events: none`.
fn drawn_at(laid: &Laid, r: &td_layout::inline::ReplacedFragment, py: f64) -> bool {
    !r.atomic
        && py >= r.y
        && py < r.y + r.height
        && !crate::page::invisible(laid.styled(), r.style)
        && !laid.inert_style(r.style)
}

/// A link's or a control's first place: its first piece on the line it
/// first lies on, a control's its own.
pub fn first_place(laid: &Laid, link: NodeId, line: usize) -> Option<Place> {
    let line = laid.lines().get(line)?;
    text::items(laid, line).find_map(|item| {
        let node = match item.piece {
            Piece::Text(i) => line.fragments.get(i).map(|f| f.node),
            Piece::Replaced(i) => line.replaced.get(i).map(|r| r.node),
        }?;
        (node == link || laid.tree().link(node) == Some(link)).then_some(item.start)
    })
}

/// The element a fragment names, laid: its first place, or the next
/// piece's after it in tree order.
pub fn target_place(laid: &Laid, target: NodeId) -> Option<Place> {
    let rank = laid.tree().rank(target);
    let at = text::line_of(
        laid,
        Place {
            rank,
            offset: 0,
            node: Some(target),
        },
    );
    // Lines are in the order of their starts, but a float's or an
    // inline-block's lie within the line it was met in, after it: the
    // least start at or after the target, among the lines from the
    // outermost one it lies in until one starts past the best.
    let at = text::outermost(laid, at);
    let mut best: Option<Place> = None;
    for line in laid.lines().get(at..)? {
        let start = text::bounds(laid, line).map(|(start, _)| start);
        if best.is_some_and(|best| start.is_some_and(|start| start > best)) {
            break;
        }
        let here = text::items(laid, line)
            .find(|item| item.start.rank >= rank)
            .map(|item| item.start);
        best = match (best, here) {
            (Some(best), Some(here)) => Some(best.min(here)),
            (best, here) => best.or(here),
        };
    }
    best
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::page::tests::{laid, WANT};
    use crate::pipeline::tests::measure;
    use td_pixels::Rect;

    fn pane() -> Pane {
        Pane {
            rect: Rect {
                x: 0,
                y: 20,
                width: 400,
                height: 100,
            },
            inset: 8,
            scale: 1,
            zoom: Default::default(),
            line: 22,
        }
    }

    fn many() -> Laid {
        let mut markup = String::from("<body style=margin:0>");
        for n in 0..40 {
            markup.push_str(&format!("<p style=margin:0>line {n} <a href=/{n}>link</a>"));
        }
        laid(&markup)
    }

    #[test]
    fn dragging_cancels_activation_and_tracks_scrolling_until_cancelled() {
        use crate::selection::{Pointer, Press, DRAG_SCROLL_LINES, DRAG_SCROLL_MS};
        let laid = many();
        let pane = pane();
        let mut measure = measure(WANT);
        let mut view = View::default();
        let mut pointer = Pointer::new(500);
        let at = (pane.inset, pane.rect.y + 5);
        let begin =
            |pointer: &mut Pointer<usize>, view: &mut View, measure: &mut dyn FontMetrics| {
                pointer.press(
                    view,
                    &laid,
                    measure,
                    &pane,
                    Press {
                        at,
                        extend: false,
                        now: 0,
                    },
                    |_, _| Some(7),
                );
            };
        begin(&mut pointer, &mut view, &mut measure);
        pointer.motion((at.0 + 30, at.1), pane.scale);
        pointer.motion(at, pane.scale);
        assert!(pointer.release(at, 10).is_none());
        begin(&mut pointer, &mut view, &mut measure);
        let below = (at.0, pane.rect.y + pane.height() + 10 * pane.line);
        pointer.motion(below, pane.scale);
        pointer.reselect(&mut view, &laid, &mut measure, &pane);
        let before = view.selection.unwrap();
        assert_eq!(pointer.scroll_due(&pane, 20), Some(DRAG_SCROLL_LINES));
        assert_eq!(pointer.scroll_due(&pane, 21), None);
        assert_eq!(
            pointer.scroll_due(&pane, 20 + DRAG_SCROLL_MS),
            Some(DRAG_SCROLL_LINES)
        );
        view.scroll(&laid, &pane, pane.line * DRAG_SCROLL_LINES, 0);
        pointer.reselect(&mut view, &laid, &mut measure, &pane);
        let after = view.selection.unwrap();
        assert_eq!(before.anchor, after.anchor);
        assert!(before.focus < after.focus);
        pointer.cancel();
        assert!(pointer.drag_past(&pane).is_none());
        assert!(pointer.release(at, 100).is_none());
    }

    #[test]
    fn repeated_clicks_select_a_word_then_its_paragraph() {
        use crate::selection::{Pointer, Press};
        let laid = laid("<body style='margin:0'>hello <b>world</b>");
        let pane = pane();
        let mut measure = measure(WANT);
        let mut view = View::default();
        let mut pointer = Pointer::<()>::new(500);
        let at = (pane.inset + 2, pane.rect.y + 6);
        for (now, expected) in [
            (0, None),
            (500, Some("hello")),
            (600, Some("hello world")),
            (650, None),
        ] {
            pointer.press(
                &mut view,
                &laid,
                &mut measure,
                &pane,
                Press {
                    at,
                    extend: false,
                    now,
                },
                |_, _| None,
            );
            let _ = pointer.release(at, now);
            let selected = view
                .selection
                .and_then(Selection::range)
                .map(|(start, end)| {
                    let mut selected = String::new();
                    let _ = text::copy(&laid, start, end, &mut |s| {
                        selected.push_str(s);
                        core::ops::ControlFlow::Continue(())
                    });
                    selected
                });
            assert_eq!(selected.as_deref(), expected);
        }
    }

    #[test]
    fn scrolling_stays_within_the_page_and_the_top_is_kept() {
        let laid = many();
        let pane = pane();
        let mut view = View::default();
        view.scroll(&laid, &pane, -50, 0);
        assert_eq!(view.y, 0);
        view.end(&laid, &pane);
        assert_eq!(view.y, 40 * 16 - 100);
        view.y = 37;
        view.clamp(&laid, &pane);
        let anchor = view.anchor(&laid, &pane).unwrap();
        assert_eq!(anchor.dy, 5.0);
        view.home();
        view.restore(&laid, &pane, anchor);
        assert_eq!(view.y, 37);
        assert_eq!(view.bottom(&laid, &pane), (8, 40));
    }

    #[test]
    fn inline_edges_hit_when_the_line_is_only_padding() {
        let page=laid("<body style='margin:0;line-height:0'><a href=/ok style='line-height:0;padding:10px 20px'>x</a>");
        let pane = pane();
        let mut m = measure(WANT);
        assert_eq!(page.lines()[0].height, 0.);
        assert_eq!(
            View::default().link_at(
                &page,
                &mut m,
                &pane,
                pane.rect.x + pane.inset + 4,
                pane.rect.y + 4
            ),
            Some(0)
        );
    }

    #[test]
    fn inline_edges_spaced_link_does_not_activate_in_the_margin() {
        let page = laid(
            "<body style=margin:0>a<a href=/ok style='margin:0 20px;border:2px solid'> x </a>b",
        );
        let pane = pane();
        let mut m = measure(WANT);
        let b = page.lines()[0].inlines()[0].border;
        for (offset, expected) in [(-18., None), (5., Some(0)), (b.width + 18., None)] {
            assert_eq!(
                View::default().link_at(
                    &page,
                    &mut m,
                    &pane,
                    pane.rect.x + pane.inset + (b.x + offset) as i64,
                    pane.rect.y + 7
                ),
                expected
            );
        }
    }

    #[test]
    fn inline_edges_inert_padding_targets_only_an_active_enclosing_link() {
        let pane = pane();
        let view = View::default();
        let mut m = measure(WANT);
        for (events, expected) in [("auto", Some(0)), ("none", None)] {
            let page = laid(&format!(
                "<body id=back style=margin:0><a id=link href=/ok style='pointer-events:{events}'>\
                 <span style='padding:0 20px;pointer-events:none'>x</span></a>"
            ));
            let x = pane.rect.x + pane.inset + 4;
            let y = pane.rect.y + 7;
            assert_eq!(view.link_at(&page, &mut m, &pane, x, y), expected);
            assert_eq!(
                view.node_at(&page, &mut m, &pane, x, y),
                page.tree()
                    .target(if expected.is_some() { "link" } else { "back" })
            );
        }
    }

    #[test]
    fn inline_edges_are_link_hits_and_select_only_the_text() {
        let laid = laid(
"<body style=margin:0><a href=/ok id=badge style='margin-left:5px;padding:4px 12px;border:2px solid'>hi</a> tail");
        let mut m = measure(WANT);
        let pane = pane();
        let view = View::default();
        let x = pane.rect.x + pane.inset;
        let y = pane.rect.y + 7;
        let id = laid.tree().target("badge").unwrap();
        let line = &laid.lines()[0];
        let f = &line.fragments[0];
        let right = x + (f.x + f.width) as i64 + 9;
        assert_eq!(view.link_at(&laid, &mut m, &pane, x + 3, y), None);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x + 7, y), Some(0));
        assert_eq!(view.link_at(&laid, &mut m, &pane, right, y), Some(0));
        assert_eq!(view.node_at(&laid, &mut m, &pane, right, y), Some(id));
        let bounds = laid
            .client_box(id, (0., 0.), || Ok::<_, ()>(()))
            .unwrap()
            .border;
        assert_eq!((bounds.x, bounds.width), (5., f.width + 28.));
        let a = view.spot(&laid, &mut m, &pane, x + 7, y).unwrap().0;
        let b = view.spot(&laid, &mut m, &pane, right, y).unwrap().0;
        let mut selected = String::new();
        let _ = text::copy(&laid, a, b, &mut |s| {
            selected.push_str(s);
            core::ops::ControlFlow::Continue(())
        });
        assert_eq!(selected, "hi");
    }

    #[test]
    fn node_hits_include_unlinked_text_and_boxes() {
        let laid =
            laid("<body style=margin:0><div id=d style='width:100px;height:50px'>hello</div>");
        let view = View::default();
        let mut m = measure(WANT);
        let pane = pane();
        let x = pane.rect.x + pane.inset;
        let y = pane.rect.y;
        let target = laid.tree().target("d").unwrap();
        let text = laid
            .tree()
            .document()
            .node(target)
            .unwrap()
            .first_child()
            .unwrap();
        assert_eq!(view.node_at(&laid, &mut m, &pane, x + 3, y + 6), Some(text));
        assert_eq!(
            view.node_at(&laid, &mut m, &pane, x + 90, y + 36),
            Some(target)
        );
        assert_eq!(view.link_at(&laid, &mut m, &pane, x + 90, y + 36), None);
        assert_eq!(view.node_at(&laid, &mut m, &pane, x, y - 1), None);
    }

    #[test]
    fn scripting_snapshots_hide_noscript_with_and_without_author_styles() {
        use crate::tree::{Source, Tree};
        use td_html::document::{parse_with_options, ParseOptions};
        let markup="<style>noscript{display:block!important}</style><body>before<noscript id=n>fallback</noscript>after";
        for scripting in [false, true] {
            for styles in [false, true] {
                let page = td_alloc::Budget::new(64 << 20).unwrap();
                let tree = if scripting {
                    let (doc, _) = parse_with_options(
                        markup,
                        Default::default(),
                        &page,
                        ParseOptions { scripting },
                    );
                    Tree::from_snapshot(doc.unwrap(), &page).unwrap()
                } else {
                    Tree::parse(markup, Source::Markup, &page).unwrap()
                };
                let node = tree.target("n").unwrap();
                let mut want = WANT;
                want.styles = styles;
                let laid = crate::page::tests::laid_tree(
                    (page, tree),
                    markup.len(),
                    want,
                    &mut measure(want),
                    |_, _| None,
                    None,
                    None,
                );
                assert_eq!(
                    laid.styled().box_of(node).is_none(),
                    scripting,
                    "styles = {styles}"
                );
            }
        }
    }

    #[test]
    fn a_reused_slot_is_laid_and_pointed_at_in_its_new_generation() {
        use crate::tree::{Sheet, Tree};
        use td_alloc::Budget;
        use td_html::document::{
            mutable::{Fuel, MutableDocument},
            parse_with_budget, Namespace,
        };
        use td_html::html5::ParseLimits;
        let page = Budget::new(128 << 20).unwrap();
        let limits = ParseLimits::default();
        let html = "<style>body{margin:</style><body>old";
        let doc = parse_with_budget(html, limits, &page).unwrap();
        let element = |name: &str| {
            doc.nodes()
                .find(|(_, n)| n.element().is_some_and(|e| e.name.as_str() == name))
                .unwrap()
                .0
        };
        let style = element("style");
        let body = element("body");
        let stale = doc.node(body).unwrap().first_child().unwrap();
        let mut live = MutableDocument::new(doc, limits).unwrap();
        let mut fuel = Fuel::new(1000000);
        live.replace_children(body, None, &mut fuel).unwrap();
        live.free(stale).unwrap();
        let button = live
            .create_element("button", Namespace::Html, &mut fuel)
            .unwrap();
        assert_eq!(button.index(), stale.index());
        assert_ne!(button, stale);
        live.append_child(body, button, &mut fuel).unwrap();
        let label = live.create_text("new", &mut fuel).unwrap();
        live.append_child(button, label, &mut fuel).unwrap();
        let part = live.create_text("0}", &mut fuel).unwrap();
        live.append_child(style, part, &mut fuel).unwrap();
        let tree = Tree::from_snapshot(live.snapshot(&page).unwrap(), &page).unwrap();
        assert!(matches!(
            tree.sheet(style),
            Some(Sheet::Inline {
                text: "body{margin:0}",
                ..
            })
        ));
        let mut m = measure(WANT);
        let laid = crate::page::tests::laid_tree(
            (page, tree),
            html.len(),
            WANT,
            &mut m,
            |_, _| None,
            None,
            None,
        );
        assert!(laid.control_box(stale).is_none());
        assert!(laid.styled().box_of(stale).is_none());
        let b = laid.control_box(button).unwrap();
        let pane = pane();
        let view = View {
            controls: true,
            ..View::default()
        };
        let at = view.node_at(
            &laid,
            &mut m,
            &pane,
            pane.rect.x + pane.inset + b.x as i64 + 2,
            pane.rect.y + b.y as i64 + 2,
        );
        assert_eq!(at, Some(button));
    }

    #[test]
    fn node_hits_follow_clipping_visibility_and_stacking() {
        let pane = pane();
        let mut m = measure(WANT);
        let view = View {
            controls: true,
            ..View::default()
        };
        let cases = [
            ("<div style='height:1px;overflow:hidden'>hello</div>", "outer"),
            ("<div style='visibility:hidden'>hello</div>", "outer"),
            ("<div style='pointer-events:none'>hello</div>", "outer"),
            ("hello<div id=top style='position:absolute;inset:0;z-index:1'></div>", "top"),
            ("<div style='display:inline-block'><div id=child style='width:50px;height:50px'></div></div>", "child"),
            ("<div style='height:1px;overflow:hidden'><div style='height:50px'></div></div>", "outer"),
            (
                "<a href='/x'>x<span style='display:inline-block;pointer-events:none'>\
                 <div id=child style='pointer-events:auto;width:50px;height:50px'></div></span></a>",
                "child",
            ),
        ];
        for (body, expected) in cases {
            let html = format!(
                "<body style='margin:0'><div id=outer style='position:relative;height:60px'>\
                 {body}</div>"
            );
            let page = laid(&html);
            let hit = view.node_at(
                &page,
                &mut m,
                &pane,
                pane.rect.x + pane.inset + 12,
                pane.rect.y + 6,
            );
            assert_eq!(hit, page.tree().target(expected), "{body}");
        }
    }

    #[test]
    fn clipped_line_does_not_hide_a_visible_link() {
        let page = laid(
            "<body style='margin:0'><div style='height:1px;overflow:hidden'>clipped</div>\
             <p style='margin:0'><a href='/x'>visible</a></p>",
        );
        let pane = pane();
        let mut m = measure(WANT);
        let view = View::default();
        let (x, y) = (pane.rect.x + pane.inset + 3, pane.rect.y + 6);
        assert_eq!(view.link_at(&page, &mut m, &pane, x, y), Some(0));
        let node = view.node_at(&page, &mut m, &pane, x, y).unwrap();
        assert!(page.tree().link(node).is_some());
    }

    #[test]
    fn tab_steps_through_links_and_shows_them() {
        let laid = many();
        let pane = pane();
        let memory = td_alloc::Budget::new(1 << 20).unwrap();
        let mut m =
            td_layout::fonts::Measure::from_data(None, Default::default(), WANT.body, &memory);
        let mut view = View {
            focus: Some(0),
            ..View::default()
        };
        view.step_link(&laid, &mut m, &pane, false);
        assert_eq!(view.focus, Some(39));
        assert!(view.y > 0);
        view.step_link(&laid, &mut m, &pane, true);
        assert_eq!(view.focus, Some(0));
        assert_eq!(view.y, 0);
        // The link under a point: line 0's link is at cells 7..11.
        let x = pane.rect.x + pane.inset + 8 * 8 + 2;
        let caret = |m: &mut dyn FontMetrics, x| {
            view.spot(&laid, m, &pane, x, pane.rect.y + 4)
                .unwrap()
                .0
                .offset
        };
        assert_eq!(caret(&mut m, x), 1);
        assert_eq!(caret(&mut m, x + 4), 2);
        assert_eq!(
            view.link_at(&laid, &mut m, &pane, x, pane.rect.y + 4),
            Some(0)
        );
        assert_eq!(
            view.link_at(
                &laid,
                &mut m,
                &pane,
                pane.rect.x + pane.inset + 2,
                pane.rect.y + 4
            ),
            None
        );
    }

    /// With no link focused, `Tab` starts at the first link on a line
    /// shown and `Shift+Tab` at the last, each going round the page.
    #[test]
    fn tab_starts_from_the_screen_and_goes_round() {
        let p = "<p style=margin:0>";
        let laid = laid(&format!(
            "<body style=margin:0>{p}<a href=/0>x</a>{p}a{p}a{p}<a href=/1>y</a>{p}<a href=/2>z</a>"
        ));
        let pane = Pane {
            rect: Rect {
                height: 32,
                ..pane().rect
            },
            ..pane()
        };
        let mut m = measure(WANT);
        let mut view = View {
            y: 32,
            ..View::default()
        };
        view.step_link(&laid, &mut m, &pane, true);
        assert_eq!(view.focus, Some(1), "the first link at or below the top");
        view.step_link(&laid, &mut m, &pane, true);
        view.step_link(&laid, &mut m, &pane, true);
        assert_eq!(view.focus, Some(0), "round");
        assert_eq!(view.y, 0, "revealed");
        let mut view = View::default();
        view.step_link(&laid, &mut m, &pane, false);
        assert_eq!(view.focus, Some(0), "the last link above the bottom");
        view.step_link(&laid, &mut m, &pane, false);
        assert_eq!(view.focus, Some(2), "round");
        assert_eq!(view.y, 5 * 16 - 32, "revealed at the bottom");
        // Below every link, Tab goes round to the first.
        let mut view = View {
            y: 48,
            ..View::default()
        };
        view.step_link(&laid, &mut m, &pane, true);
        assert_eq!(view.focus, Some(1));
        let laid = many();
        let mut view = View {
            y: 39 * 16,
            ..View::default()
        };
        view.step_link(&laid, &mut m, &pane, false);
        assert_eq!(view.focus, Some(39), "the last shown");
    }

    /// A link's `::before` text is no piece, but the link is under a
    /// point on it, and a link holding only generated text is still in
    /// the ring; text outside a link is not a link through it.
    #[test]
    fn a_link_is_pointed_at_through_its_generated_text() {
        let laid = laid(
            "<style>a::before{content:'>>> '}p::after{content:' end'}</style>\
             <body style=margin:0><p style=margin:0><a href=/x>link</a>\
             <p style=margin:0><a href=/y></a>",
        );
        let pane = pane();
        let mut m = measure(WANT);
        let view = View::default();
        let line = &laid.lines()[0];
        let at = |f: &td_layout::inline::TextFragment, line: &td_layout::inline::Line| {
            (
                pane.rect.x + pane.inset + (f.x + 2.0) as i64,
                pane.rect.y + (line.y + line.height / 2.0) as i64,
            )
        };
        let (x, y) = at(&line.fragments[0], line);
        assert!(line.fragments[0].generated);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(0));
        // A point on the link's own text is on no generated fragment.
        let own = &line.fragments[1];
        assert!(!own.generated);
        let middle = line.y + line.height / 2.0;
        assert_eq!(
            text::generated_at(&laid, own.x + 2.0, middle, (0.0, 0.0)),
            None
        );
        assert!(text::generated_at(&laid, line.fragments[0].x + 2.0, middle, (0.0, 0.0)).is_some());
        let end = line.fragments.last().unwrap();
        assert!(end.generated);
        let (x, y) = at(end, line);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), None);
        // The second link lays generated text alone, yet is in the ring.
        assert_eq!(laid.links().len(), 2);
        let second = &laid.lines()[1];
        let (x, y) = at(&second.fragments[0], second);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(1));
    }

    /// A fixed header's link is under the same point of the window
    /// however far the page is scrolled; an absolute one's scrolls away.
    #[test]
    fn a_fixed_headers_link_is_pointed_at_scrolled() {
        let pane = pane();
        let mut m = measure(WANT);
        let page = |position: &str| {
            laid(&format!(
                "<body style=margin:0><div style='position:{position};top:0;left:0;\
                 width:300px;background:#fff'><a href=/x>header</a></div>\
                 <p style='margin:0;height:3000px'>body</p>"
            ))
        };
        let view = View {
            y: 600,
            ..View::default()
        };
        let (x, y) = (pane.rect.x + pane.inset + 4, pane.rect.y + 4);
        assert_eq!(view.link_at(&page("fixed"), &mut m, &pane, x, y), Some(0));
        assert_eq!(view.link_at(&page("absolute"), &mut m, &pane, x, y), None);
        let top = View::default();
        assert_eq!(top.link_at(&page("absolute"), &mut m, &pane, x, y), Some(0));
        // It covers the link scrolled under it.
        let under = laid(
            "<body style=margin:0><div style='position:fixed;top:0;left:0;\
             width:300px;height:30px;background:#fff'><a href=/x>header</a></div>\
             <p style='margin:0;height:600px'>top</p>\
             <p style=margin:0><a href=/y>a long link under the header</a></p>\
             <p style='margin:0;height:3000px'>body</p>",
        );
        let (x, y) = (pane.rect.x + pane.inset + 150, pane.rect.y + 4);
        assert_eq!(view.link_at(&under, &mut m, &pane, x, y), None);
    }

    /// A fixed header's controls are pointed at where they are drawn,
    /// however far the page is scrolled; a positioned box in it pins no
    /// more of the page, whose link is pointed at scrolled; and focusing
    /// what the header holds scrolls nothing, as it is always shown.
    #[test]
    fn a_fixed_headers_controls_are_pointed_at_and_shown_scrolled() {
        let pane = pane();
        let mut m = measure(WANT);
        let laid = laid(
            "<body style=margin:0><div style='position:fixed;top:0;left:0;width:300px;\
             height:30px;background:#fff'><a href=/h>header</a> \
             <input value=q style=width:60px><div style=position:relative>menu</div>\
             <input style='display:block;width:90px;height:10px;margin:0 0 0 200px'>\
             </div><div style=height:600px></div><p style=margin:0><a href=/b>body</a>\
             </p><p style='margin:0;height:3000px'>rest</p>",
        );
        let mut view = View {
            y: 560,
            controls: true,
            ..View::default()
        };
        let window = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        let header = laid
            .lines()
            .iter()
            .position(|l| !l.replaced.is_empty())
            .unwrap();
        let r = &laid.lines()[header].replaced[0];
        let (x, y) = window(r.x + 5.0, r.y + 2.0);
        let hit = view.control_at(&laid, &mut m, &pane, x, y).unwrap();
        assert!(
            (hit.x - 5.0).abs() < 1.0 && (hit.y - 2.0).abs() < 1.0,
            "{hit:?}"
        );
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(1));
        let block = laid
            .layout
            .boxes
            .iter()
            .find(|g| g.replaced)
            .unwrap()
            .border;
        let (x, y) = window(block.x + 7.0, block.y + 2.0);
        let hit = view.control_at(&laid, &mut m, &pane, x, y).unwrap();
        assert!(
            (hit.x - 7.0).abs() < 1.0 && (hit.y - 2.0).abs() < 1.0,
            "{hit:?}"
        );
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(2));
        // The page's own link, 600 px down, is under the point 40 px into
        // the pane, scrolled.
        let (x, y) = window(4.0, 45.0);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(3));
        // Focusing the header's link, its field or its block control
        // scrolls nothing.
        for at in 0..3 {
            view.focus_entry(&laid, &mut m, &pane, at);
            assert_eq!(view.y, 560, "{at}");
        }
        view.show_line(&laid, &pane, header, Some(2.0));
        assert_eq!(view.y, 560);
        view.focus_entry(&laid, &mut m, &pane, 3);
        assert_eq!(view.y, 560, "the page's link, shown");
        // The top's place is the page's, not the header's over it.
        let top = crate::page::tests::laid(
            "<body style=margin:0><div style='position:fixed;top:0;left:0;\
             background:#fff'>header</div><p style=margin:0>first\
             <p style='margin:0;height:3000px'>rest",
        );
        let view = View {
            y: 4,
            ..View::default()
        };
        let anchor = view.anchor(&top, &pane).unwrap();
        let line = &top.lines()[text::line_of(&top, anchor.place)];
        let document = top.tree().document();
        let first = line
            .fragments
            .first()
            .map(|f| document.node(f.node).and_then(|n| n.text()));
        assert_eq!(first, Some(Some("first")));
    }

    /// A link stretched over its card by an empty positioned `::after`
    /// is under a point on its own text and anywhere on the card; a
    /// modal with a ground covers a link under it, a hidden one none.
    #[test]
    fn a_stretched_link_is_pointed_at_over_its_card_and_a_modal_covers() {
        let pane = pane();
        let mut m = measure(WANT);
        let view = View::default();
        let at = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        let card = laid(
            "<style>.s::after{content:'';position:absolute;inset:0;z-index:1}</style>\
             <body style=margin:0><div style='position:relative;height:100px'>\
             <a class=s href=/x>Go</a> card text</div>",
        );
        let (x, y) = at(2.0, 5.0);
        assert_eq!(view.link_at(&card, &mut m, &pane, x, y), Some(0));
        let (x, y) = at(150.0, 60.0);
        assert_eq!(view.link_at(&card, &mut m, &pane, x, y), Some(0));
        // Over the card's own text too, which its `::after` lies over.
        let titled = laid(
            "<style>.s::after{content:'';position:absolute;inset:0;z-index:1}</style>\
             <body style=margin:0><div style='position:relative;height:100px'>\
             <h5 style=margin:0>Card title</h5><p style=margin:0>Some text</p>\
             <a class=s href=/x>Go</a></div>",
        );
        for (x, y) in [at(2.0, 5.0), at(10.0, titled.lines()[1].y + 4.0)] {
            assert_eq!(view.link_at(&titled, &mut m, &pane, x, y), Some(0));
        }
        // Of `pointer-events: none`, it takes no point.
        let inert = laid(
            "<style>.s::after{content:'';position:absolute;inset:0;pointer-events:none}\
             </style><body style=margin:0><div style='position:relative;height:100px'>\
             <a class=s href=/x>Go</a> card text</div>",
        );
        assert_eq!(view.link_at(&inert, &mut m, &pane, x, y), None);
        let modal = |extra: &str| {
            laid(&format!(
                "<body style=margin:0><p style=margin:0><a href=/x>link text</a>\
                 <div style='position:absolute;top:0;left:0;width:300px;height:40px;\
                 background:#fff;{extra}'></div>"
            ))
        };
        let (x, y) = at(2.0, 5.0);
        assert_eq!(view.link_at(&modal(""), &mut m, &pane, x, y), None);
        assert_eq!(
            view.link_at(&modal("visibility:hidden"), &mut m, &pane, x, y),
            Some(0)
        );
        // A box drawing no ground covers nothing.
        assert_eq!(
            view.link_at(&modal("background:transparent"), &mut m, &pane, x, y),
            Some(0)
        );
        // A border alone covers its band, not the box it rings.
        let ring = modal("background:transparent;border:2px solid #000");
        assert_eq!(view.link_at(&ring, &mut m, &pane, x, y), Some(0));
        let (x, y) = at(1.0, 5.0);
        assert_eq!(view.link_at(&ring, &mut m, &pane, x, y), None);
    }

    /// A link in the root context's negative layer is pointed at over the
    /// body's background, which is the canvas's; under a body background
    /// of its own, the root's set apart, it is covered.
    #[test]
    fn a_negative_layer_over_the_canvas_is_pointed_at() {
        let pane = pane();
        let mut m = measure(WANT);
        let view = View::default();
        let page = |root: &str| {
            laid(&format!(
                "<html style='{root}'><body style='background:#fff;margin:0;height:100px'>\
                 <div style='position:absolute;z-index:-1;top:0;left:0'>\
                 <a href=/x>deco</a></div>"
            ))
        };
        let (x, y) = (pane.rect.x + pane.inset + 2, pane.rect.y + 5);
        assert_eq!(view.link_at(&page(""), &mut m, &pane, x, y), Some(0));
        let own = page("background:#000");
        assert_eq!(view.link_at(&own, &mut m, &pane, x, y), None);
    }

    /// The canvas's box's gradients are the canvas's, painted beneath the
    /// root context's negative layers: a link there is pointed at over a
    /// body whose gradient is the canvas's.
    #[test]
    fn a_negative_layer_over_a_canvas_gradient_is_pointed_at() {
        let pane = pane();
        let mut m = measure(WANT);
        let view = View::default();
        let laid = laid(
            "<body style='background:linear-gradient(#fff, #eee);margin:0;height:100px'>\
             <div style='position:absolute;z-index:-1;top:0;left:0'>\
             <a href=/x>deco</a></div>",
        );
        let (x, y) = (pane.rect.x + pane.inset + 2, pane.rect.y + 5);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(0));
    }

    /// A block-level control under a modal painting a ground takes no
    /// point: the modal's link and its ground do.
    #[test]
    fn a_modal_covers_a_block_level_control() {
        let laid = laid(
            "<body style=margin:0>\
             <input style='display:block;width:200px;height:30px;margin:0'>\
             <div style='position:absolute;top:0;left:0;width:300px;height:40px;\
             background:#fff'><a href=/m>modal</a></div>",
        );
        let pane = pane();
        let mut m = measure(WANT);
        let view = View {
            controls: true,
            ..View::default()
        };
        let at = |x: i64, y: i64| (pane.rect.x + pane.inset + x, pane.rect.y + y);
        assert_eq!(view.ring(&laid).len(), 2);
        let (x, y) = at(2, 5);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(1));
        let (x, y) = at(150, 10);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), None);
        assert_eq!(view.control_at(&laid, &mut m, &pane, x, y), None);
        // Uncovered, it is pointed at.
        let bare = crate::page::tests::laid(
            "<body style=margin:0>\
             <input style='display:block;width:200px;height:30px;margin:0'>",
        );
        assert_eq!(view.link_at(&bare, &mut m, &pane, x, y), Some(0));
    }

    /// What a `button` holds does not cover it: a badge positioned in it,
    /// or a grounded child of a button making a context, is the button's.
    #[test]
    fn a_buttons_own_badge_does_not_cover_it() {
        let pane = pane();
        let mut m = measure(WANT);
        let view = View {
            controls: true,
            ..View::default()
        };
        for markup in [
            "<body style=margin:0><button style='position:relative;margin:0;\
             padding:10px 40px 10px 10px'>Inbox<span style='position:absolute;top:0;\
             right:0;background:#f00'>99+</span></button>",
            "<body style=margin:0><button style='position:relative;z-index:1;margin:0;\
             padding:0'><div style='background:#eee;padding:10px 40px'>Inbox</div>\
             </button>",
        ] {
            let laid = laid(markup);
            let &(button, _) = laid.focusables().first().unwrap();
            let b = laid.control_box(button).unwrap();
            let (x, y) = (b.x + b.width - 3.0, b.y + 3.0);
            assert!(laid.layer_at(x, y, (0.0, 0.0)) > 0, "{markup}: covered");
            let (x, y) = (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
            assert_eq!(
                view.link_at(&laid, &mut m, &pane, x, y),
                Some(0),
                "{markup}"
            );
        }
    }

    /// `pointer-events: none` is read on each piece of a line and on each
    /// control: a disabled nav link takes no point, a link of `auto` in a
    /// block of `none` does, a `span` of `none` in a link is the link's,
    /// and a control of `none`, its own or its fieldset's, takes none.
    #[test]
    fn pointer_events_none_is_read_per_piece_and_per_control() {
        let laid = laid(
            "<body style=margin:0><p style=margin:0><a href=/a>one</a> \
             <a href=/b style=pointer-events:none>two</a> \
             <a href=/c><span style=pointer-events:none>three</span></a></p>\
             <div style=pointer-events:none>text <a href=/d style=pointer-events:auto>four</a>\
             </div><fieldset style=pointer-events:none;margin:0;padding:0;border:0>\
             <input style=display:block;width:100px;margin:0><input value=j></fieldset>\
             <p style=margin:0><input value=k style=pointer-events:none> after",
        );
        let pane = pane();
        let mut m = measure(WANT);
        let view = View {
            controls: true,
            ..View::default()
        };
        let document = laid.tree().document();
        let window = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        let on = |text: &str| {
            laid.lines()
                .iter()
                .find_map(|line| {
                    let f = line
                        .fragments
                        .iter()
                        .find(|f| document.node(f.node).and_then(|n| n.text()) == Some(text))?;
                    Some(window(f.x + 2.0, line.y + line.height / 2.0))
                })
                .unwrap()
        };
        let mut m2 = measure(WANT);
        let mut href = |(x, y): (i64, i64)| {
            let at = view.link_at(&laid, &mut m2, &pane, x, y)?;
            let (node, _) = view.ring(&laid)[at];
            document
                .node(node)
                .and_then(|n| n.element())
                .and_then(|e| e.attribute("href"))
                .map(str::to_string)
        };
        assert_eq!(href(on("one")).as_deref(), Some("/a"));
        assert_eq!(href(on("two")), None);
        assert_eq!(href(on("three")).as_deref(), Some("/c"));
        assert_eq!(href(on("text ")), None);
        assert_eq!(href(on("four")).as_deref(), Some("/d"));
        // The controls: in the ring, but under no point.
        assert_eq!(view.ring(&laid).len(), 7);
        let block = laid
            .layout
            .boxes
            .iter()
            .find(|g| g.replaced)
            .map(|g| g.border)
            .unwrap();
        let (x, y) = window(block.x + 5.0, block.y + 2.0);
        assert_eq!(view.control_at(&laid, &mut m, &pane, x, y), None);
        for line in laid.lines().iter().filter(|l| !l.replaced.is_empty()) {
            let r = &line.replaced[0];
            let (x, y) = window(r.x + 5.0, r.y + 2.0);
            assert_eq!(view.control_at(&laid, &mut m, &pane, x, y), None);
            assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), None);
        }
    }

    /// A page whose last line lays nothing, after a `br`: its last text
    /// line's link is under a point, its anchor kept and its target
    /// found.
    #[test]
    fn a_page_ending_in_a_line_with_nothing_on_it() {
        let laid = laid(
            "<body style=margin:0><p style=margin:0>a<p style=margin:0 id=t>\
             <a href=/x>link</a><br></p>",
        );
        assert!(text::items(&laid, laid.lines().last().unwrap())
            .next()
            .is_none());
        let pane = pane();
        let mut m = measure(WANT);
        let view = View::default();
        let x = pane.rect.x + pane.inset + 2;
        let y = pane.rect.y + 16 + 4;
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(0));
        let t = laid.tree().target("t").unwrap();
        let place = target_place(&laid, t).unwrap();
        assert_eq!(text::line_of(&laid, place), 1);
        assert_eq!(first_place(&laid, laid.links()[0].0, 1), Some(place));
        let anchor = Anchor { place, dy: 3.0 };
        let mut view = View::default();
        let tall = Pane {
            rect: Rect {
                height: 10,
                ..pane.rect
            },
            ..pane
        };
        view.restore(&laid, &tall, anchor);
        assert_eq!(view.y, 19);
    }

    /// A float met within a line: its lines follow that line, every
    /// place laid is found on the line that lays it, past the float's
    /// lines too, and the float is a fragment's target.
    #[test]
    fn places_in_and_around_a_float_met_within_a_line() {
        let laid = laid(
            "<body style=margin:0><p style=margin:0>one two \
             <span id=f style=float:right;width:60px>in the float</span> three four\
             <p style=margin:0>next",
        );
        let lines = laid.lines();
        let float = lines
            .iter()
            .position(|line| line.block() != lines[0].block())
            .unwrap();
        assert!(float > 0, "the float's lines follow the line it was met in");
        assert!(laid.outer(float).is_some());
        for (at, line) in lines.iter().enumerate() {
            for item in text::items(&laid, line) {
                assert_eq!(text::line_of(&laid, item.start), at, "{item:?}");
                assert_eq!(text::line_of(&laid, item.end), at, "{item:?}");
            }
        }
        let f = laid.tree().target("f").unwrap();
        let place = target_place(&laid, f).unwrap();
        assert_eq!(text::line_of(&laid, place), float);
        // Past the last piece of the line the float was met in: that line.
        let (_, end) = text::bounds(&laid, &lines[0]).unwrap();
        let past = Place {
            offset: end.offset + 1,
            ..end
        };
        assert_eq!(text::line_of(&laid, past), 0);
        // In white space a wrap dropped between two of a float's lines:
        // the first of them.
        let laid = crate::page::tests::laid(
            "<body style=margin:0><p style=margin:0>one two \
             <span style=float:right;width:40px>in    the float</span> three",
        );
        let lines = laid.lines();
        let float = lines
            .iter()
            .position(|line| line.block() != lines[0].block())
            .unwrap();
        let node = lines[float].fragments.first().unwrap().node;
        assert_eq!(text::line_of(&laid, Place::new(&laid, node, 4)), float);
        // A copy from inside the float to the end holds the tail of the
        // line it was met in; the whole page's end is that tail's.
        let copied = |from: Place, to: Place| {
            let mut out = String::new();
            let _ = text::copy(&laid, from, to, &mut |t| {
                out.push_str(t);
                std::ops::ControlFlow::Continue(())
            });
            out
        };
        let (first, last) = text::page_bounds(&laid);
        let (in_float, _) = text::bounds(&laid, &lines[float]).unwrap();
        let (_, float_end) = text::bounds(&laid, &lines[float + 2]).unwrap();
        // A selection ending in the float copies the float's text up to
        // its end.
        let to_float = copied(first, float_end);
        assert!(
            to_float.contains("in") && to_float.contains("float"),
            "{to_float}"
        );
        assert!(
            copied(in_float, last).contains("three"),
            "{}",
            copied(in_float, last)
        );
        let all = copied(first, last);
        assert!(
            ["one two", "in", "the", "float", "three"]
                .iter()
                .all(|w| all.contains(w)),
            "{all}"
        );
    }

    /// A view taking controls steps through its links and its controls in
    /// tree order, a block-level one among them and a disabled one not,
    /// and a point on a control is it; one that does not steps through the links alone, as
    /// td-mail's does.
    #[test]
    fn a_view_taking_controls_rings_them_with_the_links() {
        // A page with no control keeps its links alone as its ring.
        let plain = laid("<a href=/a>a</a> <a href=/b>b</a>");
        assert!(
            core::ptr::eq(plain.focusables(), plain.links()),
            "no copy made"
        );
        let laid = laid(
            "<body style=margin:0><p style=margin:0><a href=/a>first</a> \
             <input id=f value=x> <input id=off disabled> <input id=v style=visibility:hidden> <select><option>o</select> <a href=/b>last</a>\
             <input id=g style=display:block value=y><p>below",
        );
        let named = |node: NodeId| {
            let document = laid.tree().document();
            let element = document.node(node).and_then(|n| n.element()).unwrap();
            element
                .attribute("id")
                .or(element.attribute("href"))
                .unwrap_or(&element.name)
        };
        let ring: Vec<&str> = laid.focusables().iter().map(|&(n, _)| named(n)).collect();
        assert_eq!(ring, ["/a", "f", "select", "/b", "g"]);
        assert_eq!(laid.links().len(), 2);
        let pane = pane();
        let mut m = measure(WANT);
        let mut view = View {
            controls: true,
            ..View::default()
        };
        let mut seen = Vec::new();
        for _ in 0..6 {
            view.step_link(&laid, &mut m, &pane, true);
            seen.push(named(view.ring(&laid)[view.focus.unwrap()].0));
        }
        assert_eq!(seen, ["/a", "f", "select", "/b", "g", "/a"]);
        // A point on the field is the field.
        let r = &laid.lines()[0].replaced[0];
        let window = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        let (x, y) = window(r.x + 2.0, r.y + 2.0);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(1));
        // Without controls, the links alone.
        let mut links = View::default();
        let mut seen = Vec::new();
        for _ in 0..3 {
            links.step_link(&laid, &mut m, &pane, true);
            seen.push(named(links.ring(&laid)[links.focus.unwrap()].0));
        }
        assert_eq!(seen, ["/a", "/b", "/a"]);
        assert_eq!(links.link_at(&laid, &mut m, &pane, x, y), None);
    }

    /// `control_at` finds the control drawn under a point and the point's
    /// place along its box: an inline one within its own box, not its
    /// tall line's above it; not a hidden one; a block-level one by its
    /// border box.
    #[test]
    fn control_at_finds_the_control_drawn_under_a_point() {
        let laid = laid(
            "<body style=margin:0><p style=margin:0;line-height:80px>\
             <span style=font-size:64px>Big</span><input id=q> \
             <a href=/l><input id=h style=visibility:hidden></a></p>\
             <input id=b style=display:block;margin-left:10px>",
        );
        let pane = pane();
        let mut m = measure(WANT);
        let view = View {
            controls: true,
            ..View::default()
        };
        let window = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        let id = |node: NodeId| {
            let document = laid.tree().document();
            document
                .node(node)
                .and_then(|n| n.element())
                .and_then(|e| e.attribute("id"))
                .unwrap()
                .to_string()
        };
        let line = &laid.lines()[0];
        let q = &line.replaced[0];
        let (x, y) = window(q.x + 5.0, q.y + 2.0);
        let hit = view.control_at(&laid, &mut m, &pane, x, y).unwrap();
        assert_eq!(id(hit.node), "q");
        assert!(
            (hit.x - 5.0).abs() < 1.0 && (hit.width - q.width).abs() < 0.01,
            "{hit:?}"
        );
        assert!(
            q.y > line.y + 10.0,
            "the line is taller than the field: {} {} {} {}",
            q.y,
            q.height,
            line.y,
            line.height
        );
        let (x, y) = window(q.x + 5.0, line.y + 2.0);
        assert_eq!(
            view.control_at(&laid, &mut m, &pane, x, y),
            None,
            "above its box"
        );
        assert_eq!(
            view.link_at(&laid, &mut m, &pane, x, y),
            None,
            "nor a click there"
        );
        let h = &line.replaced[1];
        let (x, y) = window(h.x + 2.0, h.y + 2.0);
        assert_eq!(view.control_at(&laid, &mut m, &pane, x, y), None, "hidden");
        // A hidden control in a link: the link takes the point.
        let at = view.link_at(&laid, &mut m, &pane, x, y).unwrap();
        assert!(
            laid.tree().href(view.ring(&laid)[at].0).is_some(),
            "the link"
        );
        let b = laid
            .control_box(
                laid.tree()
                    .document()
                    .nodes()
                    .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some("b"))
                    .map(|(id, _)| id)
                    .unwrap(),
            )
            .unwrap();
        let (x, y) = window(b.x + 7.0, b.y + 2.0);
        let hit = view.control_at(&laid, &mut m, &pane, x, y).unwrap();
        assert_eq!(id(hit.node), "b");
        assert!((hit.x - 7.0).abs() < 1.0, "{hit:?}");
    }

    /// A block-level control is pointed at where it is drawn: not where
    /// its parent's `overflow: hidden` clips it away, so the link drawn
    /// there takes the point; and `Tab` scrolls it into the pane down and
    /// across.
    #[test]
    fn a_block_level_control_is_pointed_at_where_drawn_and_shown_across() {
        let laid = laid(
            "<body style=margin:0><div style=overflow:hidden;height:20px>\
             <div style=height:20px>h</div>\
             <input id=hid style=display:block;height:40px;width:200px></div>\
             <div style=margin:0><a href=/real>Click here</a></div>\
             <div style=height:2000px></div>\
             <input id=far style=display:block;margin-left:3000px;width:100px>",
        );
        let pane = pane();
        let mut m = measure(WANT);
        let mut view = View {
            controls: true,
            ..View::default()
        };
        let named = |at: usize| {
            let document = laid.tree().document();
            let (node, _) = view_ring(&laid)[at];
            let element = document.node(node).and_then(|n| n.element()).unwrap();
            element
                .attribute("id")
                .or(element.attribute("href"))
                .unwrap()
                .to_string()
        };
        let window = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        // Under the clip: the hidden part's point is the link's.
        let text = laid.lines().iter().find(|line| line.y >= 20.0).unwrap();
        let (x, y) = window(text.fragments[0].x + 2.0, text.y + text.height / 2.0);
        let at = view.link_at(&laid, &mut m, &pane, x, y).unwrap();
        assert_eq!(named(at), "/real");
        // On from the link: the control far down and across, shown.
        view.focus = Some(at);
        view.step_link(&laid, &mut m, &pane, true);
        assert_eq!(view.focus.map(named).as_deref(), Some("far"));
        let b = laid
            .control_box(view_ring(&laid)[view.focus.unwrap()].0)
            .unwrap();
        assert!(view.x > 0 && view.y > 0, "({}, {})", view.x, view.y);
        assert!(b.x as i64 >= view.x && (b.x + b.width) as i64 <= view.x + pane.width());
        assert!(b.y as i64 >= view.y && (b.y + b.height) as i64 <= view.y + pane.height());
    }

    fn view_ring(laid: &Laid) -> &[(NodeId, u32)] {
        laid.focusables()
    }

    /// A `button` element is in the ring in tree order, a disabled or
    /// hidden one not, a page with buttons alone among its links ringing
    /// them; a point on its label or its padding is it, before a link it
    /// is in.
    #[test]
    fn a_button_element_is_ringed_and_pointed_at_by_its_box() {
        let laid = laid(
            "<body style=margin:0><p style=margin:0><a href=/a>first</a> \
             <button id=b style=padding:6px>push me</button> \
             <button id=off disabled>x</button> <button id=v style=visibility:hidden>y</button> \
             <a href=/l><button id=in>in</button></a> <a href=/b>last</a>",
        );
        let document = laid.tree().document();
        let named = |node: NodeId| {
            let element = document.node(node).and_then(|n| n.element()).unwrap();
            element
                .attribute("id")
                .or(element.attribute("href"))
                .unwrap_or(&element.name)
        };
        let ring: Vec<&str> = laid.focusables().iter().map(|&(n, _)| named(n)).collect();
        assert_eq!(ring, ["/a", "b", "/l", "in", "/b"]);
        let pane = pane();
        let mut m = measure(WANT);
        let view = View {
            controls: true,
            ..View::default()
        };
        let window = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        let by = |id: &str| {
            document
                .nodes()
                .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
                .map(|(id, _)| id)
                .unwrap()
        };
        let b = laid.control_box(by("b")).unwrap();
        for (dx, dy) in [(2.0, 2.0), (b.width / 2.0, b.height / 2.0)] {
            let (x, y) = window(b.x + dx, b.y + dy);
            assert_eq!(view.node_at(&laid, &mut m, &pane, x, y), Some(by("b")));
            assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(1), "{dx}");
        }
        let inner = laid.control_box(by("in")).unwrap();
        let (x, y) = window(inner.x + inner.width / 2.0, inner.y + inner.height / 2.0);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(3));
        let plain = crate::page::tests::laid("<p><button>alone</button>");
        assert_eq!(plain.focusables().len(), 1);
        // The boxes a button's pseudo-elements lay name it but are not
        // it: it is ringed once and shown by its own box, which a point
        // on theirs is in; a hidden button is not ringed by a shown one.
        let sheet = "<style>button::before{content:'';display:block;height:9px} \
                     button::after{content:'z';display:inline-block;padding:4px}</style>";
        let generated =
            crate::page::tests::laid(&format!("{sheet}<p><button style=padding:3px>own</button>"));
        let ring = generated.focusables();
        assert_eq!(ring.len(), 1, "{ring:?}");
        let (button, _) = ring[0];
        let own = generated.control_box(button).unwrap();
        let mut pseudo = 0;
        for g in generated.layout.boxes.iter().filter(|g| g.pseudo.is_some()) {
            pseudo += 1;
            assert_ne!(g.border, own);
            let (x, y) = (g.border.x + 1.0, g.border.y + 1.0);
            assert_eq!(generated.control_box_at(x, y, (0.0, 0.0)), Some(button));
        }
        assert_eq!(pseudo, 2);
        let hidden = crate::page::tests::laid(&format!(
            "{sheet}<style>button::before{{visibility:visible}}</style>\
             <p><a href=/a>a</a> <button style=visibility:hidden>own</button>"
        ));
        assert_eq!(hidden.focusables().len(), 1);
        // A page's CSS making a button inline lays it an inline-block,
        // as browsers do: boxed, ringed, pointed at.
        for css in ["all:unset", "display:inline"] {
            let html = format!("<p>a <button style={css}>unset</button> b");
            let unset = crate::page::tests::laid(&html);
            let &(button, _) = unset.focusables().first().unwrap();
            let b = unset.control_box(button).unwrap();
            assert!(b.width > 0.0, "{css}");
            assert_eq!(
                unset.control_box_at(b.x + 1.0, b.y + b.height / 2.0, (0.0, 0.0)),
                Some(button),
                "{css}"
            );
            // In its line, between its neighbours: an inline-block, not
            // a block.
            let document = unset.tree().document();
            let text_of = |node: NodeId| document.node(node).and_then(|n| n.text());
            let (line, after) = unset
                .lines()
                .iter()
                .find_map(|line| {
                    let f = line
                        .fragments
                        .iter()
                        .find(|f| text_of(f.node) == Some(" b"))?;
                    Some((line, f.x))
                })
                .unwrap();
            assert!(after >= b.x + b.width, "{css}: {after} {b:?}");
            assert!(
                line.y < b.y + b.height && b.y < line.y + line.height,
                "{css}"
            );
            assert!(line
                .fragments
                .iter()
                .any(|f| text_of(f.node) == Some("a ") && f.x < b.x));
        }
    }

    /// A point on the top edge of a chunk of boxes' span is in it: the
    /// control laid first in the chunk is pointed at there.
    #[test]
    fn a_point_on_a_chunks_top_edge_meets_its_boxes() {
        let mut markup = String::from("<body style=margin:0>");
        for _ in 0..2 * CHUNK {
            markup.push_str("<input style=display:block;height:10px;margin:0;width:50px>");
        }
        let laid = laid(&markup);
        let top = laid.box_spans()[1].top;
        assert!(top > 0.0);
        let hit = laid.control_box_at(5.0, top, (0.0, 0.0)).unwrap();
        let b = laid.control_box(hit).unwrap();
        assert_eq!(b.y, top);
    }

    /// Where two block-level controls overlap, the one painted last takes
    /// the point; one laid but not shown over both takes none.
    #[test]
    fn overlapping_block_level_controls_give_the_point_to_the_last_painted() {
        let laid = laid(
            "<body style=margin:0>\
             <input id=under style=display:block;width:200px;height:30px;margin:0>\
             <input id=over style=display:block;width:100px;height:30px;margin-top:-30px>\
             <input id=ghost style=display:block;width:200px;height:30px;margin-top:-30px;visibility:hidden>",
        );
        let document = laid.tree().document();
        let id = |node: NodeId| {
            document
                .node(node)
                .and_then(|n| n.element())
                .and_then(|e| e.attribute("id"))
        };
        assert_eq!(
            laid.control_box_at(10.0, 10.0, (0.0, 0.0)).and_then(id),
            Some("over")
        );
        assert_eq!(
            laid.control_box_at(150.0, 10.0, (0.0, 0.0)).and_then(id),
            Some("under")
        );
    }

    /// A link laid as an inline-block: a point on its text or its padding
    /// is on it, `Tab` reaches it in tree order, from the line holding it,
    /// and shows its place there.
    #[test]
    fn a_link_laid_as_an_inline_block() {
        let laid = laid(
            "<body style=margin:0><p style=margin:0>see <a href=/x \
             style=display:inline-block;padding:4px>the link</a> then <a href=/y>other</a>",
        );
        let lines = laid.lines();
        assert_eq!(laid.links().len(), 2);
        assert_eq!(laid.links()[0].1, 0);
        let pane = pane();
        let mut m = measure(WANT);
        let view = View::default();
        let window = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        let text = &lines[1];
        let (x, y) = window(text.fragments[0].x + 2.0, text.y + text.height / 2.0);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(0));
        let r = &lines[0].replaced[0];
        let (x, y) = window(r.x + 1.0, r.y + 1.0);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(0));
        let other = lines[0].fragments.last().unwrap();
        let (x, y) = window(other.x + other.width - 2.0, lines[0].y + 2.0);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(1));
        let mut view = View::default();
        view.step_link(&laid, &mut m, &pane, true);
        assert_eq!(view.focus, Some(0));
        let (link, line) = laid.links()[0];
        let place = first_place(&laid, link, line as usize).unwrap();
        assert_eq!(place.node, Some(link));
        assert_eq!(text::line_of(&laid, place), 0);
        view.step_link(&laid, &mut m, &pane, true);
        assert_eq!(view.focus, Some(1));
    }

    /// An inline-block link after one whose last node is an inline-block:
    /// its padding is on it and its first place on the line holding it.
    #[test]
    fn a_link_after_a_nested_last_inline_block() {
        let laid = laid(
            "<body style=margin:0><div><a href=/a style=display:inline-block;padding:6px>\
             <span style=display:inline-block>icon</span></a><a href=/b \
             style=display:inline-block;padding:6px>Next</a></div>",
        );
        let lines = laid.lines();
        assert_eq!(laid.links().len(), 2);
        let pane = pane();
        let mut m = measure(WANT);
        let view = View::default();
        let window = |x: f64, y: f64| (pane.rect.x + pane.inset + x as i64, pane.rect.y + y as i64);
        let r = &lines[0].replaced[1];
        let (x, y) = window(r.x + 1.0, r.y + 1.0);
        assert_eq!(view.link_at(&laid, &mut m, &pane, x, y), Some(1));
        let (link, line) = laid.links()[1];
        let place = first_place(&laid, link, line as usize).unwrap();
        assert_eq!(text::line_of(&laid, place), 0);
    }

    /// An empty target between two floats' or inline-blocks' places in
    /// one line is the line's next piece after it, not a later box's.
    #[test]
    fn a_target_between_two_nested_boxes_of_a_line() {
        for markup in [
            "<p>foo<span style=display:inline-block>ab<br></span><a id=t></a>bar\
             <span style=float:left>F</span>baz",
            "<p>foo<span style=float:left>A</span><a id=t></a>bar<span style=float:left>B</span>baz",
        ] {
            let laid = laid(markup);
            let t = laid.tree().target("t").unwrap();
            let at = target_place(&laid, t).unwrap();
            let line = &laid.lines()[text::line_of(&laid, at)];
            let piece = text::items(&laid, line).find(|item| item.start == at).unwrap();
            let text = match piece.piece {
                Piece::Text(i) => text::fragment_text(&laid, &line.fragments[i]),
                Piece::Replaced(_) => "",
            };
            assert!(text.starts_with("bar"), "{markup}: {text:?}");
        }
    }

    #[test]
    fn a_fragment_target_is_its_first_place_or_the_next() {
        let laid = laid("<p>a<p id=t>b<p id=e><p>c");
        let t = laid.tree().target("t").unwrap();
        let at = target_place(&laid, t).unwrap();
        assert_eq!(text::line_of(&laid, at), 1);
        let empty = laid.tree().target("e").unwrap();
        let next = target_place(&laid, empty).unwrap();
        assert_eq!(text::line_of(&laid, next), 2);
    }

    /// Flex items' lines are in tree order, as table cells' are, an
    /// anonymous item's naming its container: every place is on the line
    /// laying it, items moved down included, and a copy parts the items'
    /// text as paragraphs.
    #[test]
    fn places_and_copies_across_flex_items() {
        let laid = laid(
            "<body style=margin:0><nav style=display:flex;align-items:center;column-gap:8px>\
             one <a href=/a>two<br>lines</a> three <b style=margin:auto>four</b>\
             <span style=display:flex;align-items:end><i>five</i><i>six<br>more</i></span> seven\
             </nav><p style=margin:0>after",
        );
        let lines = laid.lines();
        let shown = |line: &td_layout::inline::Line| {
            line.fragments
                .iter()
                .map(|f| text::fragment_text(&laid, f))
                .collect::<String>()
        };
        let texts: Vec<String> = lines.iter().map(shown).collect();
        assert_eq!(
            texts,
            ["one", "two", "lines", "three", "four", "five", "six", "more", "seven", "after"]
        );
        // Moved down: "one" centred beside the two-line link, "five" at
        // its container's end.
        assert!(lines[0].y > lines[1].y);
        assert!(lines[5].y > lines[6].y);
        for (at, line) in lines.iter().enumerate() {
            for item in text::items(&laid, line) {
                assert_eq!(text::line_of(&laid, item.start), at, "{item:?}");
                assert_eq!(text::line_of(&laid, item.end), at, "{item:?}");
            }
            assert_eq!(laid.outer(at), None);
        }
        // Two anonymous items name the container, and are two paragraphs.
        assert_eq!(lines[0].block(), lines[3].block());
        assert_eq!(text::paragraph(&laid, 0), (0, 0));
        assert_eq!(text::paragraph(&laid, 3), (3, 3));
        let mut out = String::new();
        let (first, last) = text::page_bounds(&laid);
        let _ = text::copy(&laid, first, last, &mut |t| {
            out.push_str(t);
            std::ops::ControlFlow::Continue(())
        });
        assert_eq!(
            out,
            "one\ntwo\nlines\nthree\nfour\nfive\nsix\nmore\nseven\nafter"
        );
    }

    /// Grid items placed out of source order keep their lines in tree
    /// order: a place maps back to its line, a point finds the item drawn
    /// there, the visually upper one above, and a copy reads them in tree
    /// order, each item a paragraph.
    #[test]
    fn places_and_copies_across_grid_items() {
        let laid = laid(
            "<body style=margin:0><div style='display:grid;grid-template-columns:60px 60px;\
             align-items:center'>\
             <div style=grid-row:2>low<br>down</div><div style='grid-row:1;grid-column:2'>right</div>\
             <div style=grid-row:1>top<br>two<br>three</div> text</div><p style=margin:0>after",
        );
        let lines = laid.lines();
        let shown = |line: &td_layout::inline::Line| {
            line.fragments
                .iter()
                .map(|f| text::fragment_text(&laid, f))
                .collect::<String>()
        };
        let texts: Vec<String> = lines.iter().map(shown).collect();
        assert_eq!(
            texts,
            ["low", "down", "right", "top", "two", "three", "text", "after"]
        );
        // The second row's lines lie below the first's, though laid first;
        // "right" is centred beside the three-line item.
        assert!(lines[0].y > lines[5].y);
        assert!(lines[2].y > lines[3].y && lines[2].y < lines[5].y);
        for (at, line) in lines.iter().enumerate() {
            for item in text::items(&laid, line) {
                assert_eq!(text::line_of(&laid, item.start), at, "{item:?}");
                assert_eq!(text::line_of(&laid, item.end), at, "{item:?}");
            }
            assert_eq!(laid.outer(at), None);
            // A point on a line finds it.
            let (left, right) = text::horizontal(line);
            let middle = line.y + line.height / 2.0;
            assert_eq!(text::line_at(&laid, (left + right) / 2.0, middle), Some(at));
        }
        // Above everything, the visually upper item's first line.
        assert_eq!(text::line_at(&laid, 10.0, -5.0), Some(3));
        let mut out = String::new();
        let (first, last) = text::page_bounds(&laid);
        let _ = text::copy(&laid, first, last, &mut |t| {
            out.push_str(t);
            std::ops::ControlFlow::Continue(())
        });
        assert_eq!(out, "low\ndown\nright\ntop\ntwo\nthree\ntext\nafter");
    }

    /// A picture item is blockified, so it lays no fragment and has no
    /// place: its alt text is not copied, as a block picture's is not.
    #[test]
    fn a_picture_item_is_not_copied() {
        for (div, img) in [("display:flex", ""), ("", "display:block")] {
            let picture = laid(&format!(
                "<body style=margin:0><div style='{div}'>ab <img style='{img}' alt=IMG> cd</div>"
            ));
            let mut out = String::new();
            let (first, last) = text::page_bounds(&picture);
            let _ = text::copy(&picture, first, last, &mut |t| {
                out.push_str(t);
                std::ops::ControlFlow::Continue(())
            });
            assert_eq!(out, "ab\ncd", "{div} {img}");
        }
    }
}
