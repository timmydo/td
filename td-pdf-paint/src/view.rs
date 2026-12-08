//! The window's view of a document (DESIGN.md, "The view"): its pages
//! stacked top to bottom with a gap between, centred across, at a zoom in
//! the surface's pixels per point; the viewport's place over them; and the
//! tiles of the pages it shows, in the order they are wanted.

use td_alloc::{Budget, BudgetError, BudgetVec};

use crate::MAX_SCALE;

/// A tile's side in pixels; a page's last column and row are narrower.
pub const TILE: usize = 512;
/// Pixels between pages and around them, at the surface's scale one.
pub const GAP: f64 = 12.0;
/// The least zoom, in pixels per point at the surface's scale one.
pub const MIN_ZOOM: f64 = 0.1;
/// How far one step of zoom multiplies or divides it.
pub const ZOOM_STEP: f64 = 1.25;
/// A page's side at most, in points: far past any page drawn (ISO
/// 32000-2 bounds a side at 14 400 units, at a `/UserUnit` of its own), so
/// a document's length in pixels, at `MAX_PAGES` pages and `MAX_SCALE`,
/// stays far within what an `i64` and an `f64` hold exactly.
pub const MAX_SIDE: f64 = 1e7;

/// One tile of one page at one zoom.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Key {
    pub page: usize,
    /// The zoom's bits: tiles of another zoom are other tiles.
    pub zoom: u64,
    pub column: u32,
    pub row: u32,
}

/// Where a tile lies: its part of the page's pixels (`left`, `top`,
/// `width`, `height`, as `crate::Tile`) and its top left in the viewport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Placed {
    pub key: Key,
    pub tile: crate::Tile,
    pub x: i64,
    pub y: i64,
}

/// The pages' sizes in points as they are shown (`crate::extent` at scale
/// one), and where each starts down the document, in points with no gaps.
pub struct Layout {
    sizes: BudgetVec<(f64, f64)>,
    tops: BudgetVec<f64>,
    widest: f64,
}

impl Layout {
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            sizes: BudgetVec::new(budget)?,
            tops: BudgetVec::new(budget)?,
            widest: 0.0,
        })
    }

    /// Adds the next page, `width` by `height` points; a size not finite
    /// and positive is held as a point square.
    pub fn add(&mut self, width: f64, height: f64) -> Result<(), BudgetError> {
        let side = |v: f64| {
            if v.is_finite() && v > 0.0 {
                v.min(MAX_SIDE)
            } else {
                1.0
            }
        };
        let (width, height) = (side(width), side(height));
        let top = self.bottom();
        self.sizes.try_push((width, height))?;
        if let Err(refused) = self.tops.try_push(top) {
            self.sizes.pop();
            return Err(refused);
        }
        self.widest = self.widest.max(width);
        Ok(())
    }

    pub fn pages(&self) -> usize {
        self.sizes.len()
    }

    pub fn size(&self, page: usize) -> Option<(f64, f64)> {
        self.sizes.get(page).copied()
    }

    /// The points down the document past the last page, gaps aside.
    fn bottom(&self) -> f64 {
        match (self.tops.last(), self.sizes.last()) {
            (Some(top), Some((_, height))) => top + height,
            _ => 0.0,
        }
    }
}

/// The viewport over the document: `zoom` pixels per point, its top left
/// `x` and `y` pixels into the document, `width` by `height` pixels, at
/// the surface's `scale`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub zoom: f64,
    pub x: f64,
    pub y: f64,
    pub width: usize,
    pub height: usize,
    pub scale: f64,
    /// Whether the zoom follows the viewport's width.
    pub fit: bool,
}

impl View {
    /// A viewport `width` by `height` at the top of the document, its
    /// zoom fitting the widest page across.
    pub fn new(layout: &Layout, width: usize, height: usize, scale: f64) -> Self {
        let mut view = Self {
            zoom: 1.0,
            x: 0.0,
            y: 0.0,
            width,
            height,
            scale: if scale.is_finite() && scale >= 1.0 {
                scale
            } else {
                1.0
            },
            fit: true,
        };
        view.fit_width(layout);
        view
    }

    fn gap(&self) -> f64 {
        GAP * self.scale
    }

    /// The zoom held within its bounds at this surface's scale.
    fn bound(&self, zoom: f64) -> f64 {
        let (least, most) = (MIN_ZOOM * self.scale, MAX_SCALE);
        if zoom.is_finite() {
            zoom.clamp(least.min(most), most)
        } else {
            least.min(most)
        }
    }

    /// The document's width and height in pixels at this zoom, never
    /// narrower than the viewport.
    pub fn extent(&self, layout: &Layout) -> (f64, f64) {
        let gap = self.gap();
        let pages = layout.pages() as f64;
        let width = (layout.widest * self.zoom + 2.0 * gap).max(self.width as f64);
        let height = layout.bottom() * self.zoom + (pages + 1.0) * gap;
        (width, height)
    }

    /// Page `page`'s top left in the document, and its size, in whole
    /// pixels at this zoom.
    pub fn page(&self, layout: &Layout, page: usize) -> Option<(f64, f64, usize, usize)> {
        let (w, h) = layout.size(page)?;
        let top = *layout.tops.get(page)?;
        let gap = self.gap();
        let (width, _) = self.extent(layout);
        let (pw, ph) = (
            td_math::f64::ceil(w * self.zoom),
            td_math::f64::ceil(h * self.zoom),
        );
        let x = td_math::f64::floor(((width - pw) / 2.0).max(gap));
        let y = td_math::f64::floor(gap + top * self.zoom + page as f64 * gap);
        Some((x, y, pw as usize, ph as usize))
    }

    /// Keeps the viewport within the document.
    pub fn clamp(&mut self, layout: &Layout) {
        let (width, height) = self.extent(layout);
        let most_x = (width - self.width as f64).max(0.0);
        let most_y = (height - self.height as f64).max(0.0);
        self.x = if self.x.is_finite() {
            self.x.clamp(0.0, most_x)
        } else {
            0.0
        };
        self.y = if self.y.is_finite() {
            self.y.clamp(0.0, most_y)
        } else {
            0.0
        };
    }

    pub fn scroll(&mut self, layout: &Layout, dx: f64, dy: f64) {
        self.x += dx;
        self.y += dy;
        self.clamp(layout);
    }

    /// The last page whose top is at or above `y` pixels down the
    /// document, or the first.
    fn page_at(&self, layout: &Layout, y: f64) -> usize {
        let (mut low, mut high) = (0, layout.pages());
        while low + 1 < high {
            let middle = low + (high - low) / 2;
            match self.page(layout, middle) {
                Some((_, top, _, _)) if top <= y => low = middle,
                _ => high = middle,
            }
        }
        low
    }

    /// Sets the zoom, keeping the document's point under the viewport's
    /// `(ax, ay)` over the same point of the same page.
    pub fn zoom_to(&mut self, layout: &Layout, zoom: f64, (ax, ay): (f64, f64)) {
        let zoom = self.bound(zoom);
        let (dx, dy) = (self.x + ax, self.y + ay);
        let page = self.page_at(layout, dy);
        let (across, down) = match self.page(layout, page) {
            Some((x, y, _, _)) => ((dx - x) / self.zoom, (dy - y) / self.zoom),
            None => (0.0, 0.0),
        };
        self.zoom = zoom;
        if let Some((x, y, _, _)) = self.page(layout, page) {
            self.x = x + across * zoom - ax;
            self.y = y + down * zoom - ay;
        }
        self.clamp(layout);
    }

    /// One step in or out, about the viewport's centre.
    pub fn step(&mut self, layout: &Layout, inward: bool) {
        let zoom = if inward {
            self.zoom * ZOOM_STEP
        } else {
            self.zoom / ZOOM_STEP
        };
        self.fit = false;
        let centre = (self.width as f64 / 2.0, self.height as f64 / 2.0);
        self.zoom_to(layout, zoom, centre);
    }

    /// The zoom that fits the widest page across the viewport.
    pub fn fit_width(&mut self, layout: &Layout) {
        self.fit = true;
        let room = self.width as f64 - 2.0 * self.gap();
        let zoom = room / layout.widest.max(1.0);
        // At the top of the document it stays at the top, its first gap
        // above the first page at any zoom.
        let top = self.y <= 0.0;
        self.zoom_to(layout, zoom, (0.0, 0.0));
        if top {
            self.y = 0.0;
        }
    }

    /// The viewport resized: the zoom refitted if it fits the width.
    pub fn fit_to(&mut self, layout: &Layout, width: usize, height: usize, scale: f64) {
        self.width = width;
        self.height = height;
        let old = self.scale;
        if scale.is_finite() && scale >= 1.0 && scale != old {
            // The zoom scaled with the surface, within its bounds at the
            // new scale, and the scroll by as much as the zoom moved.
            self.scale = scale;
            let zoom = self.bound(self.zoom * scale / old);
            let moved = zoom / self.zoom;
            self.zoom = zoom;
            self.x *= moved;
            self.y *= moved;
        }
        if self.fit {
            self.fit_width(layout);
        }
        self.clamp(layout);
    }

    /// The first page whose bottom is below the viewport's top, and the
    /// first past it whose top is at or below the viewport's bottom.
    fn shown(&self, layout: &Layout) -> (usize, usize) {
        let mut first = self.page_at(layout, self.y);
        if self
            .page(layout, first)
            .is_some_and(|(_, y, _, h)| y + h as f64 <= self.y)
        {
            first += 1;
        }
        let bottom = self.y + self.height as f64;
        let mut end = self.page_at(layout, bottom);
        if self
            .page(layout, end)
            .is_some_and(|(_, y, _, _)| y < bottom)
        {
            end += 1;
        }
        let pages = layout.pages();
        (first.min(pages), end.max(first).min(pages))
    }

    /// The page under the viewport's middle, or the nearest above it.
    pub fn current(&self, layout: &Layout) -> usize {
        self.page_at(layout, self.y + self.height as f64 / 2.0)
    }

    /// The page at the viewport's top: the one `go_to` moved to, or the
    /// last whose top is at or above the viewport's, past its gap.
    pub fn top(&self, layout: &Layout) -> usize {
        self.page_at(layout, self.y + self.gap())
    }

    /// Moves to the top of `page`.
    pub fn go_to(&mut self, layout: &Layout, page: usize) {
        if let Some((_, y, _, _)) = self.page(layout, page) {
            self.y = y - self.gap();
            self.clamp(layout);
        }
    }

    /// Each page shown, its top left in the viewport and its size.
    pub fn pages(&self, layout: &Layout, each: &mut dyn FnMut(usize, i64, i64, usize, usize)) {
        let (first, end) = self.shown(layout);
        for page in first..end {
            if let Some((x, y, w, h)) = self.page(layout, page) {
                each(
                    page,
                    td_math::f64::floor(x - self.x) as i64,
                    td_math::f64::floor(y - self.y) as i64,
                    w,
                    h,
                );
            }
        }
    }

    /// Each tile of each page shown that meets the viewport, top to
    /// bottom and left to right.
    pub fn tiles(&self, layout: &Layout, each: &mut dyn FnMut(Placed)) {
        let zoom = self.zoom.to_bits();
        let (vw, vh) = (self.width as i64, self.height as i64);
        let tile = TILE as i64;
        self.pages(layout, &mut |page, px, py, w, h| {
            let side = |v: usize| i64::try_from(v).unwrap_or(i64::MAX);
            let (w, h) = (side(w), side(h));
            // The page's pixels the viewport shows.
            let (left, right) = (px.saturating_neg().max(0), vw.saturating_sub(px).min(w));
            let (top, bottom) = (py.saturating_neg().max(0), vh.saturating_sub(py).min(h));
            if left >= right || top >= bottom {
                return;
            }
            for row in top / tile..=(bottom - 1) / tile {
                for column in left / tile..=(right - 1) / tile {
                    let (tl, tt) = (column * tile, row * tile);
                    let (Ok(c), Ok(r), Ok(l), Ok(t)) = (
                        u32::try_from(column),
                        u32::try_from(row),
                        i32::try_from(tl),
                        i32::try_from(tt),
                    ) else {
                        continue;
                    };
                    each(Placed {
                        key: Key {
                            page,
                            zoom,
                            column: c,
                            row: r,
                        },
                        tile: crate::Tile {
                            left: l,
                            top: t,
                            width: (w - tl).min(tile) as usize,
                            height: (h - tt).min(tile) as usize,
                        },
                        x: px.saturating_add(tl),
                        y: py.saturating_add(tt),
                    });
                }
            }
        });
    }
}
