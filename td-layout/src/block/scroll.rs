//! Positive scroll ranges in a whole layout (DESIGN.md §5).
use super::{BoxGeometry, Layout, Rect};
use crate::inline::Counters;
use crate::{keyword, Error, StyledDocument, TableRole};
use core::sync::atomic::AtomicBool;
use td_alloc::{Budget, BudgetVec};
use td_css::selectors::PseudoElement;
use td_css::{ComputedStyle, Property};
use td_html::document::NodeId;

/// A box that can scroll or explicitly requests a scroll bar.
/// Distances and its padding box are in page CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollRange {
    /// Index in `Layout::boxes`.
    pub geometry: u32,
    pub port: Rect,
    /// Furthest offset. None means no bar, Some(0) a bar without travel.
    pub x: Option<f64>,
    pub y: Option<f64>,
}

/// Per-axis translation limits in the box's normal flow coordinates.
/// Resolve percentages against the scrollport once, before scrolling.
#[derive(Clone, Copy)]
pub struct Sticky {
    horizontal: Axis,
    vertical: Axis,
}

#[derive(Clone, Copy)]
struct Axis {
    start: f64,
    end: f64,
    min: f64,
    max: f64,
}

impl Axis {
    fn shift(self, scroll: f64, inherited: f64) -> f64 {
        // If both insets leave too little room the start edge wins.
        let wanted = (self.end + scroll).min(0.0).max(self.start + scroll);
        // Rounding an ancestor to pixels can take it just past the
        // limit. Never move a child merely to undo that rounding.
        wanted
            .max((self.min - inherited).min(0.0))
            .min((self.max - inherited).max(0.0))
    }
}

impl Sticky {
    /// Supply the containing block's content box and the nearest
    /// port's padding box. Pass extra travel separately so percentage
    /// margins still resolve against the original content width.
    pub fn new(
        style: &ComputedStyle,
        g: &BoxGeometry,
        bounds: Rect,
        port: Rect,
        travel: (f64, f64),
    ) -> Self {
        let axis = |before,
                    after,
                    (lo, length): (f64, f64),
                    (at, size): (f64, f64),
                    (first, last): (f64, f64),
                    (p, room): (f64, f64)| {
            let start =
                super::length(style, before, Some(room)).map_or(f64::NEG_INFINITY, |v| p + v - at);
            let end = super::length(style, after, Some(room))
                .map_or(f64::INFINITY, |v| p + room - v - size - at);
            Axis {
                start,
                end,
                min: (lo + first - at).min(0.0),
                max: (lo + length - last - at - size).max(0.0),
            }
        };
        let b = g.border;
        // The used end margin may include all spare row width.
        // Only the declared margins constrain sticky movement.
        let internal = matches!(
            TableRole::of(keyword(style, Property::Display)),
            Some(TableRole::Cell | TableRole::Row | TableRole::RowGroup)
        );
        let margin = |p| {
            if internal {
                0.
            } else {
                super::length(style, p, Some(bounds.width)).unwrap_or(0.0)
            }
        };
        Self {
            horizontal: axis(
                Property::Left,
                Property::Right,
                (bounds.x, bounds.width + travel.0),
                (b.x, b.width),
                (margin(Property::MarginLeft), margin(Property::MarginRight)),
                (port.x, port.width),
            ),
            vertical: axis(
                Property::Top,
                Property::Bottom,
                (bounds.y, bounds.height + travel.1),
                (b.y, b.height),
                (margin(Property::MarginTop), margin(Property::MarginBottom)),
                (port.y, port.height),
            ),
        }
    }

    /// Extra displacement in CSS pixels. Sticky parts of one table
    /// share a limit, including the movement inherited from each other.
    pub fn shift(&self, scroll: (f64, f64), inherited: (f64, f64)) -> (f64, f64) {
        (
            self.horizontal.shift(scroll.0, inherited.0),
            self.vertical.shift(scroll.1, inherited.1),
        )
    }

    pub fn vertical_limits(&self) -> (f64, f64) {
        (self.vertical.min, self.vertical.max)
    }
}

impl BoxGeometry {
    /// Whether this box establishes an inner scrollport, even if
    /// there is no positive range or overflow is hidden.
    pub fn establishes_scrollport(
        &self,
        styled: &StyledDocument<'_>,
        style: &ComputedStyle,
    ) -> bool {
        axes(self, style, self.viewport_overflow(styled))
            .into_iter()
            .any(|axis| matches!(axis, "auto" | "scroll" | "hidden"))
    }

    fn viewport_overflow(&self, styled: &StyledDocument<'_>) -> bool {
        let root = styled.first_box().and_then(|id| styled.box_node(id));
        let Some(root) = root.filter(|_| self.pseudo.is_none()) else {
            return false;
        };
        if root.node == self.node {
            return true;
        }
        let Some(node) = styled.document().node(self.node) else {
            return false;
        };
        node.parent() == Some(root.node)
            && node.element().is_some_and(|e| e.name == "body")
            && styled.style(root.style).is_some_and(|s| {
                keyword(s, Property::OverflowX) == "visible"
                    && keyword(s, Property::OverflowY) == "visible"
            })
    }
}

impl Layout {
    /// Scroll ranges in geometry order for a non-windowed layout.
    /// Supply the same two lookups
    /// used to clip when painting: an element or pseudo-element's
    /// geometry, and the geometry clipping each box's outside.
    pub fn scroll_ranges(
        &self,
        styled: &StyledDocument<'_>,
        mut geometry: impl FnMut(NodeId, Option<PseudoElement>) -> Option<u32>,
        mut clip_parent: impl FnMut(u32) -> Option<u32>,
        memory: &Budget,
        cancel: Option<&AtomicBool>,
    ) -> Result<BudgetVec<ScrollRange>, Error> {
        if self.windowed {
            return Err(Error::Invalid);
        }
        let mut counters = Counters::new(styled, cancel);
        counters.step(0)?;
        let mut ranges = BudgetVec::new(memory)?;
        let viewport = |g: &BoxGeometry| g.viewport_overflow(styled);
        let mut needed = false;
        for g in &self.boxes {
            counters.step(1)?;
            let style = styled.style(g.style).ok_or(Error::Invalid)?;
            if axes(g, style, viewport(g))
                .into_iter()
                .any(|axis| matches!(axis, "auto" | "scroll"))
            {
                needed = true;
                break;
            }
        }
        if !needed {
            return Ok(ranges);
        }
        // Start with each block's own lines and list markers. Positive
        // offsets can only reveal content past the right or bottom.
        let mut ends = BudgetVec::filled(memory, self.boxes.len(), End::EMPTY)?;
        for line in &self.lines {
            counters.step(1)?;
            let block = line
                .block()
                .and_then(|id| styled.box_node(id))
                .ok_or(Error::Invalid)?;
            let Some(at) = geometry(block.node, block.pseudo) else {
                continue;
            };
            let end = ends.get_mut(at as usize).ok_or(Error::Invalid)?;
            end.bottom = end.bottom.max(line.y + line.height);
            for b in line.inlines() {
                counters.step(1)?;
                end.include(
                    b.border.x + b.border.width,
                    line.y + b.border.y + b.border.height,
                );
            }
            for f in line.fragments.iter() {
                counters.step(1)?;
                end.right = end.right.max(f.x + f.width);
            }
            for r in line.replaced.iter() {
                counters.step(1)?;
                end.include(r.x + r.width, r.y + r.height);
            }
        }
        // A child's border and its outside list marker reach the same
        // parent. For an absolute child the padding edge is already its
        // containing edge. Leave visible overflow unchanged.
        let pass = |ends: &mut [End], at: u32, parent: u32, mut right: f64, mut bottom: f64| {
            if parent <= at {
                return Err(Error::Invalid);
            }
            let child = self.boxes.get(at as usize).ok_or(Error::Invalid)?;
            let style = styled.style(child.style).ok_or(Error::Invalid)?;
            if keyword(style, Property::Position) == "absolute" {
                let p = self.boxes.get(parent as usize).ok_or(Error::Invalid)?;
                let s = styled.style(p.style).ok_or(Error::Invalid)?;
                let [x, y] = axes(p, s, viewport(p));
                if matches!(x, "auto" | "scroll") {
                    right -= p.padding.right;
                }
                if matches!(y, "auto" | "scroll") {
                    bottom -= p.padding.bottom;
                }
            }
            ends.get_mut(parent as usize)
                .ok_or(Error::Invalid)?
                .include(right, bottom);
            Ok(())
        };
        for marker in &self.markers {
            counters.step(1)?;
            let Some(at) = geometry(marker.item, None) else {
                continue;
            };
            let right = marker.x + marker.width;
            let bottom = marker.y + marker.height;
            if marker.inside {
                ends.get_mut(at as usize)
                    .ok_or(Error::Invalid)?
                    .include(right, bottom);
            } else if let Some(parent) = clip_parent(at) {
                pass(&mut ends, at, parent, right, bottom)?;
            }
        }

        // Postorder: all of a box's descendants have contributed by
        // the time it passes its own visible extent to its clip parent.
        for (index, g) in self.boxes.iter().enumerate() {
            counters.step(1)?;
            let at = u32::try_from(index).map_err(|_| Error::Invalid)?;
            let style = styled.style(g.style).ok_or(Error::Invalid)?;
            let [horizontal, vertical] = axes(g, style, viewport(g));
            let end = *ends.get(index).ok_or(Error::Invalid)?;
            let border = g.border;
            // Leave the trailing padding visible at maximum scroll.
            let x = travel(horizontal, end.right - (g.content.x + g.content.width));
            let y = travel(vertical, end.bottom - (g.content.y + g.content.height));
            if x.is_some() || y.is_some() {
                let w = g.border_widths;
                ranges.try_push(ScrollRange {
                    geometry: at,
                    port: Rect {
                        x: border.x + w.left,
                        y: border.y + w.top,
                        width: (border.width - w.horizontal()).max(0.0),
                        height: (border.height - w.vertical()).max(0.0),
                    },
                    x,
                    y,
                })?;
            }
            if let Some(parent) = clip_parent(at) {
                let mut right = border.x + border.width;
                let mut bottom = border.y + border.height;
                if horizontal == "visible" {
                    right = right.max(end.right);
                }
                if vertical == "visible" {
                    bottom = bottom.max(end.bottom);
                }
                pass(&mut ends, at, parent, right, bottom)?;
            }
        }
        Ok(ranges)
    }
}

fn axes<'a>(g: &BoxGeometry, style: &'a ComputedStyle, viewport: bool) -> [&'a str; 2] {
    if g.replaced
        || viewport
        || matches!(
            TableRole::of(keyword(style, Property::Display)),
            Some(
                TableRole::Table
                    | TableRole::Column
                    | TableRole::ColumnGroup
                    | TableRole::Row
                    | TableRole::RowGroup
            )
        )
    {
        return ["visible"; 2];
    }
    [
        keyword(style, Property::OverflowX),
        keyword(style, Property::OverflowY),
    ]
}

fn travel(overflow: &str, distance: f64) -> Option<f64> {
    // Recombining fractional margins and widths can miss a flush
    // edge by an ulp. Resolve travel in layout's 1/64 px unit.
    let distance = td_math::f64::round(distance.max(0.0) * 64.0) / 64.0;
    match overflow {
        "scroll" => Some(distance),
        "auto" if distance > 0.0 => Some(distance),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct End {
    right: f64,
    bottom: f64,
}

impl End {
    const EMPTY: Self = Self {
        right: f64::NEG_INFINITY,
        bottom: f64::NEG_INFINITY,
    };

    fn include(&mut self, right: f64, bottom: f64) {
        self.right = self.right.max(right);
        self.bottom = self.bottom.max(bottom);
    }
}
