//! Selection gestures over one laid page. The caller supplies the clock,
//! scrolls the viewport and acts on a click only after release.

use crate::page::Laid;
use crate::text::{self, Item, Move, Place};
use crate::view::{self, Pane, Selection, View};
use td_layout::inline::FontMetrics;

pub const NEAR: i64 = 4;
pub const DRAG_SCROLL_MS: u64 = 50;
pub const DRAG_SCROLL_LINES: i64 = 4;

type Point = (i64, i64);

struct Held<T> {
    from: Point,
    at: Point,
    anchor: Place,
    target: Option<T>,
    count: u8,
    selecting: bool,
    blocked: bool,
    whole: Option<Selection>,
    moved: bool,
}

struct Previous {
    released: u64,
    at: Point,
    count: u8,
}

pub struct Press {
    pub at: Point,
    pub extend: bool,
    pub now: u64,
}

pub enum Click<T> {
    Activate(T),
    Plain,
}

/// A pending click keeps the caller's target and modifiers from the press.
pub struct Pointer<T> {
    held: Option<Held<T>>,
    previous: Option<Previous>,
    scrolled: Option<u64>,
    multi_click_ms: u64,
}

fn near(a: Point, b: Point, scale: i64) -> bool {
    let threshold = NEAR.saturating_mul(scale.max(1)).unsigned_abs();
    a.0.abs_diff(b.0) <= threshold && a.1.abs_diff(b.1) <= threshold
}

impl<T> Pointer<T> {
    pub fn new(multi_click_ms: u64) -> Self {
        Self {
            held: None,
            previous: None,
            scrolled: None,
            multi_click_ms,
        }
    }

    pub fn cancel(&mut self) {
        *self = Self::new(self.multi_click_ms);
    }

    pub fn held(&self) -> bool {
        self.held.is_some()
    }

    pub fn press(
        &mut self,
        view: &mut View,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        press: Press,
        target: impl FnOnce(&View, Option<Item>) -> Option<T>,
    ) {
        let Press { at, extend, now } = press;
        let (x, y) = at;
        self.scrolled = None;
        let count = match self.previous.take() {
            Some(last)
                if !extend
                    && last.count < 3
                    && now.saturating_sub(last.released) <= self.multi_click_ms
                    && near(last.at, at, pane.scale) =>
            {
                last.count + 1
            }
            _ => 1,
        };
        let spot = view.spot(laid, measure, pane, x, y);
        let item = spot.and_then(|(_, item)| item);
        let target = if count == 1 && !extend {
            target(view, item)
        } else {
            None
        };
        let caret = spot
            .map(|(place, _)| place)
            .or_else(|| view.anchor(laid, pane).map(|a| a.place))
            .unwrap_or_default();
        let prior = view.selection.filter(|_| extend);
        let anchor = prior.map_or(caret, |s| s.anchor);
        let hit = item
            .and_then(|item| item.start.node)
            .or_else(|| view.node_at(laid, measure, pane, x, y));
        let blocked = prior.is_none() && hit.is_some_and(|n| !laid.styled().selectable(n));
        let whole = hit.and_then(|node| atomic(laid, Place::new(laid, node, 0)));
        let origin = if let Some(previous) = prior {
            atomic(laid, anchor).filter(|s| {
                (s.anchor < anchor && anchor < s.focus)
                    || previous
                        .range()
                        .is_some_and(|(a, b)| a < s.focus && b > s.anchor)
            })
        } else {
            whole.or_else(|| interior(laid, caret))
        };
        let selection = match count {
            _ if blocked => None,
            _ if extend => Some(extended(
                anchor,
                origin,
                caret,
                whole.or_else(|| interior(laid, caret)),
            )),
            _ if whole.is_some() && target.is_none() => whole,
            2 => item
                .and_then(|item| scalar_under(laid, measure, view, pane, at, item))
                .and_then(|place| text::word(laid, measure, place))
                .map(|(anchor, focus)| Selection { anchor, focus }),
            3 => spot
                .and_then(|(place, _)| text::paragraph_places(laid, place))
                .map(|(anchor, focus)| Selection { anchor, focus }),
            _ => None,
        };
        view.select(selection);
        self.held = Some(Held {
            from: at,
            at,
            anchor,
            target,
            count,
            selecting: extend,
            blocked,
            whole: origin,
            moved: false,
        });
    }

    /// Once a drag starts it stays a drag even back at its origin.
    pub fn motion(&mut self, at: Point, scale: i64) {
        if let Some(held) = self.held.as_mut() {
            held.at = at;
            held.moved |= at != held.from;
            held.selecting |= held.count == 1 && !near(held.from, at, scale);
        }
    }

    /// Recompute the moving end after motion or a scroll.
    pub fn reselect(
        &self,
        view: &mut View,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
    ) {
        let Some(held) = self.held.as_ref().filter(|held| held.selecting) else {
            return;
        };
        if held.blocked {
            return;
        }
        if let Some((focus, item)) = view.spot(laid, measure, pane, held.at.0, held.at.1) {
            let hit = item
                .and_then(|item| item.start.node)
                .or_else(|| view.node_at(laid, measure, pane, held.at.0, held.at.1));
            view.select(Some(extended(
                held.anchor,
                held.whole,
                focus,
                hit.and_then(|node| atomic(laid, Place::new(laid, node, 0)))
                    .or_else(|| interior(laid, focus)),
            )));
        }
    }

    pub fn release(&mut self, at: Point, now: u64) -> Option<Click<T>> {
        self.scrolled = None;
        let held = self.held.take()?;
        if held.selecting {
            return None;
        }
        if let Some(target) = held.target {
            return Some(Click::Activate(target));
        }
        self.previous = Some(Previous {
            released: now,
            at,
            count: held.count,
        });
        Some(Click::Plain)
    }

    pub fn drag_past(&self, pane: &Pane) -> Option<i64> {
        let held = self
            .held
            .as_ref()
            .filter(|h| h.selecting && h.moved && !h.blocked)?;
        let height = pane.line.max(1);
        if pane.height() < height {
            return None;
        }
        let top = pane.rect.y;
        let bottom = top.saturating_add(pane.height());
        let y = held.at.1;
        let lines = if y < top {
            -(top.saturating_sub(y) / height).saturating_add(1)
        } else if y >= bottom {
            (y.saturating_sub(bottom) / height).saturating_add(1)
        } else {
            return None;
        };
        Some(lines.clamp(-DRAG_SCROLL_LINES, DRAG_SCROLL_LINES))
    }

    pub fn scroll_due(&mut self, pane: &Pane, now: u64) -> Option<i64> {
        let Some(lines) = self.drag_past(pane) else {
            self.scrolled = None;
            return None;
        };
        if self
            .scrolled
            .is_some_and(|last| now.saturating_sub(last) < DRAG_SCROLL_MS)
        {
            return None;
        }
        self.scrolled = Some(now);
        Some(lines)
    }
}

fn extended(
    anchor: Place,
    origin: Option<Selection>,
    focus: Place,
    destination: Option<Selection>,
) -> Selection {
    let forwards = focus >= anchor;
    let anchor = origin.map_or(anchor, |s| if forwards { s.anchor } else { s.focus });
    let extent = origin
        .filter(|s| s.anchor <= focus && focus <= s.focus)
        .or(destination);
    let focus = extent.map_or(focus, |s| if forwards { s.focus } else { s.anchor });
    Selection { anchor, focus }
}

// A point in a margin can still clamp between two lines of a range.
fn interior(laid: &Laid, at: Place) -> Option<Selection> {
    atomic(laid, at).filter(|s| s.anchor < at && at < s.focus)
}

fn atomic(laid: &Laid, place: Place) -> Option<Selection> {
    let root = laid.styled().atomic_selection(place.node?)?;
    let start = Place::new(laid, root, 0);
    let end = Place::new(laid, laid.tree().last_within(root), usize::MAX);
    let first = text::outermost(laid, text::line_of(laid, start));
    let mut range: Option<Selection> = None;
    for line in laid.lines().get(first..)? {
        if text::bounds(laid, line).is_some_and(|(s, _)| s > end) {
            break;
        }
        for item in text::items(laid, line) {
            if item.start >= start && item.end <= end {
                let s = range.get_or_insert(Selection {
                    anchor: item.start,
                    focus: item.end,
                });
                s.anchor = s.anchor.min(item.start);
                s.focus = s.focus.max(item.end);
            }
        }
    }
    range
}

impl View {
    pub fn select(&mut self, selection: Option<Selection>) {
        if selection.is_some() {
            self.focus = None;
        }
        self.selection = selection;
    }

    pub fn select_all(&mut self, laid: &Laid) {
        let (anchor, focus) = text::page_bounds(laid);
        self.select(Some(Selection { anchor, focus }));
    }

    /// Return the moving end so the caller can reveal it in its viewport.
    pub fn extend_selection(
        &mut self,
        laid: &Laid,
        measure: &mut dyn FontMetrics,
        pane: &Pane,
        motion: Move,
    ) -> Option<Place> {
        if laid.lines().is_empty() {
            return None;
        }
        let selection = self.selection.unwrap_or_else(|| {
            let start = self
                .focus
                .and_then(|link| {
                    let &(node, line) = self.ring(laid).get(link)?;
                    view::first_place(laid, node, line as usize)
                })
                .or_else(|| self.anchor(laid, pane).map(|a| a.place))
                .unwrap_or_default();
            Selection {
                anchor: start,
                focus: start,
            }
        });
        let focus = text::moved(laid, measure, selection.focus, motion);
        let next = if focus == selection.focus {
            selection
        } else {
            let origin = interior(laid, selection.anchor);
            // A key can shrink the range. Snap along the step, even when
            // the moving end stays on the same side of the anchor.
            let forwards = focus > selection.focus;
            let focus =
                atomic(laid, focus).map_or(focus, |s| if forwards { s.focus } else { s.anchor });
            let anchor = origin.map_or(selection.anchor, |s| {
                if focus >= selection.anchor {
                    s.anchor
                } else {
                    s.focus
                }
            });
            Selection { anchor, focus }
        };
        self.select(Some(next));
        Some(next.focus)
    }
}

/// The word is the one under the pointer even on the far half of its last glyph.
fn scalar_under(
    laid: &Laid,
    measure: &mut dyn FontMetrics,
    view: &View,
    pane: &Pane,
    (x, y): Point,
    item: Item,
) -> Option<Place> {
    let text::Piece::Text(at) = item.piece else {
        return None;
    };
    let line = laid.lines().get(text::line_of(laid, item.start))?;
    let fragment = line.fragments.get(at)?;
    // A fixed box's line is met where it is drawn, unscrolled.
    let scroll = view.frame(pane).scroll();
    let (px, _) = text::line_point(laid, line, view.point(pane, x, y), scroll);
    let mut found = None;
    text::extents(laid, measure, line, fragment, |e| {
        if found.is_none() && e.x <= px && px < e.x + e.width {
            found = Some(e.start);
        }
    });
    found
}

/// The page keys that extend the selection.
pub fn motion(chord: &str) -> Option<Move> {
    Some(match chord {
        "S-Left" => Move::Left,
        "S-Right" => Move::Right,
        "C-S-Left" => Move::WordLeft,
        "C-S-Right" => Move::WordRight,
        "S-Up" => Move::Up,
        "S-Down" => Move::Down,
        _ => return None,
    })
}
