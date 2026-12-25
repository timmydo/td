//! Antialiased coverage: each pixel's alpha is the exact area the edges
//! enclose inside it, accumulated per row from signed edge contributions,
//! curves flattened to within a thirty-second of a pixel. Two front ends
//! share the accumulator: a glyph's quadratic outline (`sfnt::Outline`)
//! into a `Mask`, in one band of its whole grid, and a path of lines,
//! quadratics and cubics under an affine map, filled by a rule into a
//! device region as spans in bands of `BAND_ROWS` rows
//! (`Rasterizer::fill`).
//!
//! A glyph's fill is nonzero: a pixel inside any winding is covered whole,
//! whatever the count. An edge pixel shared by two overlapping contours
//! sums their areas and so reads darker than their union, as FreeType's
//! smooth rasterizer does; like it, an outline the font flags as
//! overlapping is covered on a grid four times finer each way, where that
//! sum resolves. No hinting, no gamma: alpha is linear area. Nothing here
//! reads the environment, a clock, a descriptor or the filesystem.

use crate::sfnt::{Error, Outline, Point};
use td_std::vec::Vec;

/// A mask's width and height; past it the outline is refused.
pub const MAX_MASK_AXIS: usize = 512;
/// A flagged outline's final mask axes at most, for the finer grid: its
/// accumulator is then at most 514 by 512.
pub const MAX_OVERSAMPLED_AXIS: usize = 128;
const OVERSAMPLE: usize = 4;
/// Line segments one quadratic curve is flattened into, at most: enough
/// for the thirty-second bound on any curve whose points fit a mask (the
/// largest second difference inside 512 pixels square is 1449 pixels).
const MAX_CURVE_SEGMENTS: usize = 128;
/// What a glyph's point, and each row and column an edge of it crosses,
/// cost in `Work`, where a cell of its grid is one: a unit is then about a
/// nanosecond.
const GLYPH_UNIT_WORK: u64 = 8;
/// Rows accumulated at once: the scratch is this many rows of the
/// region's width (and two spare columns), whatever its height.
pub const BAND_ROWS: usize = 16;
/// A fill region's width and height at most: a picture's longest axis,
/// `picture::MAX_PICTURE_AXIS`, which a test holds it to. It is stated
/// here because td-compositor and td-recipe-eval mount this file without
/// `picture`.
pub const MAX_BAND_WIDTH: usize = 8192;
/// A fill's or a stroke's default work: 2²⁸, sixteen times the cells of a
/// 4096-pixel square region. A unit takes 1 to 5 ns, so an op spending it
/// all takes at most about 1.4 s (td-coverage/DESIGN.md, §2). The
/// costliest of the corpus's 2630 fills spent 11.7 million at 4096 pixels
/// and 46.5 million at 8192; of its 481 strokes, 37 and 148 million.
pub const DEFAULT_FILL_WORK: u64 = 1 << 28;
/// Edges one fill keeps at most: with its two band indices each is 32
/// bytes, so 32 MiB. Past it the fill is refused. A rasterizer's caller
/// may set a lower bound (`Rasterizer::with_edge_limit`).
pub const MAX_FILL_EDGES: usize = 1 << 20;
/// Edges a rasterizer keeps room for between fills (512 KiB); a fill that
/// needed more lets its room go when it ends.
pub(crate) const RETAINED_EDGES: usize = 1 << 14;
/// How far from the region's origin a mapped point may lie, on either
/// axis: 2^100, about 1.3e30. Past it, or not finite, the fill is
/// refused. Clipping multiplies two coordinate differences, so within it
/// every product stays below 2^202, far inside f64's range, where points
/// past about 1e154 would overflow it. td-svg's points, at most 5e8 under
/// transforms whose entries are at most 1e9, map within about 1e18. The
/// bound keeps the clip finite, not exact: far past 1e15 pixels a point's
/// place is lost to f64's precision.
pub const MAX_POINT: f64 = (1u128 << 100) as f64;
/// Halvings of one cubic at most before it is flattened as it is.
pub(crate) const MAX_SPLITS: u32 = 40;
/// The finest a stroke's cells may be: so many to a pixel each way.
pub(crate) const MAX_FINE: usize = 2;

/// The cells a cover resolves its lines on.
#[derive(Clone, Copy)]
pub(crate) enum Cells {
    /// A pixel each, folded by the rule: a fill's.
    Whole(Rule),
    /// `MAX_FINE` a pixel each way (the map already so scaled), each
    /// folded nonzero and a pixel their mean: a stroke's.
    Fine,
}
/// Lines one cubic piece is flattened into, at most: past what any piece
/// within four region diagonals needs, so it binds only at `MAX_SPLITS`.
const MAX_PIECE_SEGMENTS: usize = 4096;

/// One glyph's coverage: `width * height` alpha bytes, row-major, top row
/// first, placed `left` pixels right of the pen and with its top row
/// `top` pixels above the baseline.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Mask {
    pub width: usize,
    pub height: usize,
    pub left: i32,
    pub top: i32,
    pub alpha: Vec<u8>,
}

impl Mask {
    /// Empty, keeping the allocation.
    pub fn clear(&mut self) {
        (self.width, self.height, self.left, self.top) = (0, 0, 0, 0);
        self.alpha.clear();
    }

    /// The alpha at a column and row, zero outside the mask.
    pub fn get(&self, x: usize, y: usize) -> u8 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        y.checked_mul(self.width)
            .and_then(|row| row.checked_add(x))
            .and_then(|at| self.alpha.get(at))
            .copied()
            .unwrap_or(0)
    }
}

/// One step of a path, in its own units; a subpath starts at a `Move`
/// and is closed for filling whether or not it ends in `Close`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Segment {
    Move((f32, f32)),
    Line((f32, f32)),
    /// A control point, then the end.
    Quad((f32, f32), (f32, f32)),
    /// Two control points, then the end.
    Cubic((f32, f32), (f32, f32), (f32, f32)),
    Close,
}

/// The map from a path's units to device pixels: `(x, y)` goes to
/// `(a x + c y + e, b x + d y + f)`, SVG's matrix order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Affine {
    pub const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn apply(&self, (x, y): (f32, f32)) -> (f64, f64) {
        self.apply_f64((f64::from(x), f64::from(y)))
    }

    fn apply_f64(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }
}

/// Device pixels from `left` and `top` up to, not including, `right` and
/// `bottom`: the only cells a fill reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Region {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// A rectangle in device pixels, its edges anywhere within a pixel, that
/// a fill or stroke is clipped to exactly (`Rasterizer::fill_within`):
/// its lines are cut to it as they are to the region, so a cell's
/// coverage is the shape's area within it, the rectangle's own edges
/// included.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipRect {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

/// Which cells a path's winding covers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rule {
    NonZero,
    EvenOdd,
}

/// What a fill may spend: a unit per segment, per cubic piece, per line
/// it is flattened into, per row and column each line crosses and two
/// more, and per cell each reported row writes and one more. Spent, the
/// fill is refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Work {
    left: u64,
}

/// A glyph refused for the work it takes.
pub const OVERWORK: Error = Error::Limit("coverage work");

impl Work {
    pub const fn new(units: u64) -> Self {
        Self { left: units }
    }

    /// The units not yet spent.
    pub fn left(&self) -> u64 {
        self.left
    }

    fn charge(&mut self, units: u64) -> Result<(), FillError> {
        self.left = self.left.checked_sub(units).ok_or(FillError::Work)?;
        Ok(())
    }

    /// Takes `units` for a glyph. Fewer left, it is spent whole, so no
    /// glyph after the refused one is started.
    pub fn take(&mut self, units: u64) -> Result<(), Error> {
        match self.left.checked_sub(units) {
            Some(left) => {
                self.left = left;
                Ok(())
            }
            None => {
                self.left = 0;
                Err(OVERWORK)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FillError {
    /// The fill's `Work` was spent: its picture is refused whole.
    Work,
    /// The fill made more than `MAX_FILL_EDGES` edges: its picture is
    /// refused whole.
    Edges,
    /// A region axis past `MAX_BAND_WIDTH`, or a map or a point it maps
    /// that is not finite.
    Size,
    /// Scratch the allocator refused.
    Alloc,
}

impl core::fmt::Display for FillError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Work => "fill work spent",
            Self::Edges => "fill edges past their bound",
            Self::Size => "fill region or map out of range",
            Self::Alloc => "fill scratch refused",
        })
    }
}

impl core::error::Error for FillError {}

impl From<crate::allocation::Error> for FillError {
    fn from(_: crate::allocation::Error) -> Self {
        Self::Alloc
    }
}

/// Where a fill's coverage goes, row by row from the top, each row's
/// reports left to right and never overlapping. Cells not reported are
/// uncovered.
pub trait Spans {
    /// One coverage byte for each cell along row `y` from column `x`.
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]);
    /// `len` cells along row `y` from column `x`, all covered `alpha`.
    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8);
}

/// One edge in grid units, top to bottom, its winding in `direction`.
#[derive(Clone, Copy, Debug)]
struct Edge {
    direction: f32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    slope: f32,
}

impl Edge {
    /// None for a horizontal edge, which adds nothing.
    fn new(from: (f32, f32), to: (f32, f32)) -> Option<Self> {
        if from.1 == to.1 {
            return None;
        }
        let (direction, (x0, y0), (x1, y1)) = if from.1 < to.1 {
            (1.0, from, to)
        } else {
            (-1.0, to, from)
        };
        Some(Self {
            direction,
            x0,
            y0,
            x1,
            y1,
            slope: (x1 - x0) / (y1 - y0),
        })
    }

    fn first_row(&self) -> usize {
        self.y0 as usize
    }

    fn end_row(&self, rows: usize) -> usize {
        (crate::math::ceil32(self.y1) as usize).min(rows)
    }
}

/// The accumulator: one band of rows, each `stride` cells, and per row
/// the first and last cell written.
#[derive(Clone, Debug, Default)]
struct Grid {
    cells: Vec<f32>,
    touched: Vec<(usize, usize)>,
    stride: usize,
    rows: usize,
    right: f32,
    /// Cells may hold an unfinished cover's sums.
    dirty: bool,
}

const UNTOUCHED: (usize, usize) = (usize::MAX, 0);

impl Grid {
    /// Ready for `rows` rows of `columns` cells in bands of `band_rows`,
    /// every cell zero. A finished cover leaves every cell it wrote zero,
    /// so only an unfinished one's are cleared again, whatever the stride.
    fn begin(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        columns: usize,
        rows: usize,
        band_rows: usize,
    ) -> Result<(), crate::allocation::Error> {
        // Two spare columns: an edge's remainder lands right of the last
        // cell and is never read, so rows need no carry between them.
        let stride = columns + 2;
        let band = stride * band_rows;
        if self.dirty {
            self.cells.fill(0.0);
            self.touched.fill(UNTOUCHED);
        }
        if self.cells.len() < band {
            crate::allocation::resize_in(admission, &mut self.cells, band, 0.0)?;
        }
        if self.touched.len() < BAND_ROWS {
            crate::allocation::resize_in(admission, &mut self.touched, BAND_ROWS, UNTOUCHED)?;
        }
        self.stride = stride;
        self.rows = rows;
        self.right = columns as f32;
        self.dirty = true;
        Ok(())
    }

    /// Adds `edge`'s signed area to its rows from `top` up to `end`, the
    /// band whose first row is `top`: the cells it passes through get the
    /// part of their area left of it, and the cell after it the
    /// remainder, so a row's running sum is the coverage. Each row's x is
    /// computed from the endpoint as the row above computed it, so an
    /// edge is added alike whichever band it starts in. With `TRACK` each
    /// row's first and last cell written are kept, for a fill's spans; a
    /// glyph reads every cell and skips that.
    fn accumulate<const TRACK: bool>(&mut self, edge: &Edge, top: usize, end: usize) {
        let Edge {
            direction,
            x0,
            y0,
            x1,
            y1,
            slope,
        } = *edge;
        let right = self.right;
        // From the endpoint, not stepped, and held inside the grid: a
        // drift below zero would floor to the previous cell.
        let along = |bottom: f32| {
            if bottom >= y1 {
                x1
            } else {
                (x0 + slope * (bottom - y0)).clamp(0.0, right)
            }
        };
        let first_row = edge.first_row();
        let start = first_row.max(top);
        let last = edge.end_row(self.rows).min(end);
        let mut x = if start == first_row {
            x0
        } else {
            along((start as f32).min(y1))
        };
        for row in start..last {
            let band_row = row - top;
            let base = band_row * self.stride;
            let bottom = ((row + 1) as f32).min(y1);
            let dy = bottom - (row as f32).max(y0);
            let next = along(bottom);
            let d = dy * direction;
            let (low, high) = if x < next { (x, next) } else { (next, x) };
            let low_floor = crate::math::floor32(low);
            let first = low_floor as usize;
            let high_ceil = crate::math::ceil32(high);
            let end = high_ceil as usize;
            let reach = if end <= first + 1 {
                // Within one cell: split by the edge's mean position.
                let inside = 0.5 * (x + next) - low_floor;
                self.add(base + first, d - d * inside);
                self.add(base + first + 1, d * inside);
                first + 1
            } else {
                let step = (high - low).recip();
                let low_fraction = low - low_floor;
                let head = 0.5 * step * (1.0 - low_fraction) * (1.0 - low_fraction);
                let high_fraction = high - high_ceil + 1.0;
                let tail = 0.5 * step * high_fraction * high_fraction;
                self.add(base + first, d * head);
                if end == first + 2 {
                    self.add(base + first + 1, d * (1.0 - head - tail));
                } else {
                    let second = step * (1.5 - low_fraction);
                    self.add(base + first + 1, d * (second - head));
                    for column in first + 2..end - 1 {
                        self.add(base + column, d * step);
                    }
                    let before_tail = second + (end - first - 3) as f32 * step;
                    self.add(base + end - 1, d * (1.0 - before_tail - tail));
                }
                self.add(base + end, d * tail);
                end
            };
            if TRACK {
                if let Some(touched) = self.touched.get_mut(band_row) {
                    *touched = (touched.0.min(first), touched.1.max(reach));
                }
            }
            x = next;
        }
    }

    fn add(&mut self, at: usize, value: f32) {
        if let Some(cell) = self.cells.get_mut(at) {
            *cell += value;
        }
    }
}

/// The band sweep's scratch: edges bucketed by the band they start in,
/// and the edges that reach the band being run.
#[derive(Clone, Debug, Default)]
struct Bands {
    starts: Vec<usize>,
    /// Edge indices, each below `MAX_FILL_EDGES`.
    order: Vec<u32>,
    active: Vec<u32>,
}

/// The scratch every cover reuses, kept between glyphs and fills so a
/// steady state allocates nothing.
#[derive(Clone, Debug)]
pub struct Rasterizer {
    grid: Grid,
    edges: Vec<Edge>,
    bands: Bands,
    columns: Vec<f32>,
    row: Vec<u8>,
    /// A stroke's square dots held for a direction, lent to each stroke.
    pub(crate) dots: Vec<(f64, f64)>,
    /// Each row's rise right of a clip, moved onto its side and kept
    /// here rather than as edges.
    side: Vec<f32>,
    /// Edges a fill or stroke keeps at most: `MAX_FILL_EDGES` unless set
    /// lower.
    edge_limit: usize,
}

impl Default for Rasterizer {
    fn default() -> Self {
        Self {
            grid: Grid::default(),
            edges: Vec::new(),
            bands: Bands::default(),
            columns: Vec::new(),
            row: Vec::new(),
            dots: Vec::new(),
            side: Vec::new(),
            edge_limit: MAX_FILL_EDGES,
        }
    }
}

impl Rasterizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// One whose fills and strokes keep at most `edges` edges (and a
    /// stroke a quarter as many dots held for a direction), refused
    /// `FillError::Edges` past them: at most `MAX_FILL_EDGES`.
    pub fn with_edge_limit(self, edges: usize) -> Self {
        Self {
            edge_limit: edges.min(MAX_FILL_EDGES),
            ..self
        }
    }

    pub fn edge_limit(&self) -> usize {
        self.edge_limit
    }

    /// The most bytes of scratch fills and strokes over regions at most
    /// `width` cells wide hold under this edge limit. Each part is held at
    /// the room its growth reaches: edges and held dots, pushed one by
    /// one, at their bounds' next powers of two; the two band indices,
    /// reserved exactly, at the limit each; a fill's band of `BAND_ROWS`
    /// rows of the width and two spare cells (a stroke's fine rows of
    /// twice it are 16 cells fewer); the rows touched; the row and a
    /// stroke's column sums; the bands' starts over the tallest region, a
    /// stroke's fine bands; and a rise beside each of its fine rows. One
    /// part grows at a time, and while
    /// it moves it holds its old room too: the most of those, a doubled
    /// part's half or an exactly reserved part's room but one element, is
    /// counted once more. A glyph's grid is not counted.
    pub fn scratch_bound(&self, width: usize) -> usize {
        use core::mem::size_of;
        let width = width.min(MAX_BAND_WIDTH);
        let limit = self.edge_limit;
        let edges = limit.max(4).next_power_of_two();
        let dots = (limit / 4).max(4).next_power_of_two();
        let cells = BAND_ROWS * (width + 2);
        let starts = (MAX_BAND_WIDTH * MAX_FINE).div_ceil(BAND_ROWS / MAX_FINE) + 1;
        let held: &[usize] = &[
            edges * size_of::<Edge>(),
            2 * limit * size_of::<u32>(),
            dots * size_of::<(f64, f64)>(),
            cells * size_of::<f32>(),
            BAND_ROWS * size_of::<(usize, usize)>(),
            width * size_of::<f32>(),
            width,
            starts * size_of::<usize>(),
            MAX_BAND_WIDTH * MAX_FINE * size_of::<f32>(),
        ];
        let moving: &[usize] = &[
            edges / 2 * size_of::<Edge>(),
            limit.saturating_sub(1) * size_of::<u32>(),
            dots / 2 * size_of::<(f64, f64)>(),
            (cells - 1) * size_of::<f32>(),
            width.saturating_sub(1) * size_of::<f32>(),
            (starts - 1) * size_of::<usize>(),
            (MAX_BAND_WIDTH * MAX_FINE - 1) * size_of::<f32>(),
        ];
        held.iter().sum::<usize>() + moving.iter().copied().max().unwrap_or(0)
    }

    /// The accumulator's cells now held: the largest of a fill's
    /// `BAND_ROWS` rows of its region's width, whatever its height, and a
    /// glyph's whole grid, at most 514 by 512.
    pub fn band_cells(&self) -> usize {
        self.grid.cells.len()
    }

    /// The bytes of scratch held between covers: the accumulator and,
    /// after a fill, room for at most `RETAINED_EDGES` edges.
    pub fn held_bytes(&self) -> usize {
        use core::mem::size_of;
        let Bands {
            starts,
            order,
            active,
        } = &self.bands;
        self.grid.cells.capacity() * size_of::<f32>()
            + self.grid.touched.capacity() * size_of::<(usize, usize)>()
            + self.edges.capacity() * size_of::<Edge>()
            + starts.capacity() * size_of::<usize>()
            + (order.capacity() + active.capacity()) * size_of::<u32>()
            + self.columns.capacity() * size_of::<f32>()
            + self.row.capacity()
            + self.dots.capacity() * size_of::<(f64, f64)>()
            + self.side.capacity() * size_of::<f32>()
    }

    /// Covers `outline` at `scale` pixels per font unit into `mask`,
    /// replacing what it held. An empty or zero-area outline is an empty
    /// mask; a scale that is not positive and finite is refused, and so is
    /// a mask past `MAX_MASK_AXIS` or scratch the allocator refuses,
    /// before `mask` is touched.
    pub fn rasterize(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        outline: &Outline,
        scale: f32,
        mask: &mut Mask,
    ) -> Result<(), Error> {
        self.rasterize_within(admission, outline, scale, &mut Work::new(u64::MAX), mask)
    }

    /// `rasterize`, charged to `work` in units of about a nanosecond: 8 a
    /// point, 8 for each row and column an edge crosses and two more, and
    /// one a cell of the grid. Past it the glyph is refused and `work` is
    /// spent, for the glyphs after it too.
    pub fn rasterize_within(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        outline: &Outline,
        scale: f32,
        work: &mut Work,
        mask: &mut Mask,
    ) -> Result<(), Error> {
        if !(scale.is_finite() && scale > 0.0) {
            return Err(Error::Malformed("coverage scale"));
        }
        work.take(GLYPH_UNIT_WORK * outline.points().len() as u64)?;
        let mut bounds: Option<(f32, f32, f32, f32)> = None;
        for point in outline.points() {
            let (x, y) = (point.x * scale, point.y * scale);
            if !(x.is_finite() && y.is_finite()) {
                return Err(Error::Limit("coverage"));
            }
            bounds = Some(match bounds {
                None => (x, y, x, y),
                Some((left, bottom, right, top)) => {
                    (left.min(x), bottom.min(y), right.max(x), top.max(y))
                }
            });
        }
        let Some((left, bottom, right, top)) = bounds else {
            mask.clear();
            return Ok(());
        };
        let (floor, ceil) = (crate::math::floor32, crate::math::ceil32);
        let (left, bottom, right, top) = (floor(left), floor(bottom), ceil(right), ceil(top));
        let axis = MAX_MASK_AXIS as f32;
        if right - left > axis || top - bottom > axis || left.abs() > 1e6 || top.abs() > 1e6 {
            return Err(Error::Limit("coverage"));
        }
        // Bounded above, so these conversions are exact.
        let width = (right - left) as usize;
        let height = (top - bottom) as usize;
        if width == 0 || height == 0 {
            mask.clear();
            return Ok(());
        }
        let factor =
            if outline.overlap() && width <= MAX_OVERSAMPLED_AXIS && height <= MAX_OVERSAMPLED_AXIS
            {
                OVERSAMPLE
            } else {
                1
            };
        let (columns, rows) = (width * factor, height * factor);
        work.take((columns * rows) as u64)?;
        let refused = |_| Error::Limit("coverage");
        let short = (width * height).saturating_sub(mask.alpha.len());
        crate::allocation::reserve_vec(admission, &mut mask.alpha, short).map_err(refused)?;
        self.columns.clear();
        crate::allocation::resize_in(admission, &mut self.columns, width, 0.0).map_err(refused)?;
        // One band of the whole grid, at most 514 by 512: banding a glyph
        // gives the same bytes but costs a fifth more at text sizes.
        self.grid
            .begin(admission, columns, rows, rows)
            .map_err(refused)?;
        let (w, h, f) = (columns as f32, rows as f32, factor as f32);
        let place = |point: &Point| {
            (
                ((point.x * scale - left) * f).clamp(0.0, w),
                ((top - point.y * scale) * f).clamp(0.0, h),
            )
        };
        for contour in outline.contours() {
            self.contour(contour, &place, work)?;
        }
        mask.clear();
        crate::allocation::resize_in(admission, &mut mask.alpha, width * height, 0)
            .map_err(refused)?;
        mask.width = width;
        mask.height = height;
        mask.left = left as i32;
        mask.top = top as i32;
        // Each grid cell's winding clamps before a mask pixel averages
        // its factor-by-factor block.
        let block = (factor * factor) as f32;
        let (alpha, totals) = (&mut mask.alpha[..], &mut self.columns[..]);
        let grid = &mut self.grid;
        let stride = grid.stride;
        for (index, row) in grid.cells.chunks(stride).take(rows).enumerate() {
            let mut sum = 0.0f32;
            for (column, &delta) in row.iter().take(columns).enumerate() {
                sum += delta;
                if let Some(total) = totals.get_mut(column / factor) {
                    *total += sum.abs().min(1.0);
                }
            }
            if (index + 1) % factor == 0 {
                let at = index / factor * width;
                let out = alpha.get_mut(at..at + width).unwrap_or_default();
                for (pixel, total) in out.iter_mut().zip(totals.iter_mut()) {
                    *pixel = (*total / block * 255.0 + 0.5) as u8;
                    *total = 0.0;
                }
            }
        }
        // Left zero, so the next cover needs no clearing at any width.
        if let Some(used) = grid.cells.get_mut(..stride * rows) {
            used.fill(0.0);
        }
        grid.dirty = false;
        Ok(())
    }

    /// Fills `path` mapped by `map` into `region` by `rule`, reporting
    /// each covered row of the region to `out`. Lines are clipped to the
    /// region in f64 before they are accumulated in f32, so coordinates
    /// far past it (to 10⁹ and beyond) cost no accuracy; a cubic wholly
    /// left of the region is its chord, one otherwise missing it adds
    /// nothing, and one far larger than it is halved until its pieces are
    /// near its size or miss it.
    /// A region of no area is nothing to fill. On `Err` part of the fill
    /// may have been reported, and the picture is refused whole. Room for
    /// more than `RETAINED_EDGES` edges is let go when the fill ends.
    #[allow(clippy::too_many_arguments)]
    pub fn fill(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        path: impl IntoIterator<Item = Segment>,
        map: &Affine,
        rule: Rule,
        region: Region,
        work: &mut Work,
        out: &mut impl Spans,
    ) -> Result<(), FillError> {
        self.fill_within(admission, path, map, rule, region, None, work, out)
    }

    /// `fill`, and with `clip` only within it, exactly: lines are cut
    /// at its top and bottom, and parts left or right of it moved onto
    /// its side, where they wind as they did, so past it the winding is
    /// whole. A clip not finite refuses the fill, `FillError::Size`; one
    /// of no area within the region fills nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_within(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        path: impl IntoIterator<Item = Segment>,
        map: &Affine,
        rule: Rule,
        region: Region,
        clip: Option<ClipRect>,
        work: &mut Work,
        out: &mut impl Spans,
    ) -> Result<(), FillError> {
        self.cover(
            admission,
            map,
            Cells::Whole(rule),
            region,
            clip,
            work,
            out,
            |flat| {
                let mut start = flat.place(map, (0.0, 0.0));
                let mut pen = start;
                for segment in path {
                    flat.work.charge(1)?;
                    match segment {
                        Segment::Move(to) => {
                            flat.line(pen, start)?;
                            start = flat.place(map, to);
                            pen = start;
                        }
                        Segment::Line(to) => {
                            let to = flat.place(map, to);
                            flat.line(pen, to)?;
                            pen = to;
                        }
                        Segment::Quad(control, to) => {
                            let (control, to) = (flat.place(map, control), flat.place(map, to));
                            // Raised to the cubic it is exactly.
                            let lift = |end: (f64, f64)| {
                                (
                                    end.0 + 2.0 / 3.0 * (control.0 - end.0),
                                    end.1 + 2.0 / 3.0 * (control.1 - end.1),
                                )
                            };
                            flat.cubic([pen, lift(pen), lift(to), to], 0)?;
                            pen = to;
                        }
                        Segment::Cubic(first, second, to) => {
                            let (first, second) = (flat.place(map, first), flat.place(map, second));
                            let to = flat.place(map, to);
                            flat.cubic([pen, first, second, to], 0)?;
                            pen = to;
                        }
                        Segment::Close => {
                            flat.line(pen, start)?;
                            pen = start;
                        }
                    }
                }
                flat.line(pen, start)
            },
        )
    }

    /// The accumulator over the lines `draw` makes in `region` under
    /// `map`, resolved on `cells` into `out`: `fill`'s and `stroke`'s one
    /// course. Room for more than `RETAINED_EDGES` edges is let go when
    /// it ends, on `Ok` or `Err`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cover(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        map: &Affine,
        cells: Cells,
        region: Region,
        clip: Option<ClipRect>,
        work: &mut Work,
        out: &mut impl Spans,
        draw: impl FnOnce(&mut Flattener<'_>) -> Result<(), FillError>,
    ) -> Result<(), FillError> {
        let covered = self.cover_region(admission, map, cells, region, clip, work, out, draw);
        let Bands { order, active, .. } = &mut self.bands;
        if self.edges.capacity() > RETAINED_EDGES {
            core::mem::take(&mut self.edges);
        }
        for indices in [order, active] {
            if indices.capacity() > RETAINED_EDGES {
                core::mem::take(indices);
            }
        }
        covered
    }

    #[allow(clippy::too_many_arguments)]
    fn cover_region(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        map: &Affine,
        cells: Cells,
        region: Region,
        clip: Option<ClipRect>,
        work: &mut Work,
        out: &mut impl Spans,
        draw: impl FnOnce(&mut Flattener<'_>) -> Result<(), FillError>,
    ) -> Result<(), FillError> {
        let width = i64::from(region.right) - i64::from(region.left);
        let height = i64::from(region.bottom) - i64::from(region.top);
        if width <= 0 || height <= 0 {
            return Ok(());
        }
        let axis = MAX_BAND_WIDTH as i64;
        let finite = [map.a, map.b, map.c, map.d, map.e, map.f]
            .iter()
            .all(|value| value.is_finite());
        if width > axis || height > axis || !finite {
            return Err(FillError::Size);
        }
        // Bounded above, so these conversions are exact.
        let (columns, rows) = (width as usize, height as usize);
        self.row.clear();
        crate::allocation::resize_in(admission, &mut self.row, columns, 0)?;
        // Lines are made before the rows they reach are known.
        self.edges.clear();
        let rule = match cells {
            Cells::Whole(rule) => rule,
            Cells::Fine => return self.cover_fine(admission, region, clip, work, out, draw),
        };
        let origin = (f64::from(region.left), f64::from(region.top));
        let size = (columns as f64, rows as f64);
        let Some((bounds, project)) = within(clip, 1.0, origin, size)? else {
            return Ok(());
        };
        if project {
            self.side.clear();
            crate::allocation::resize_in(admission, &mut self.side, rows, 0.0)?;
        }
        self.grid
            .begin(admission, columns, rows, rows.min(BAND_ROWS))?;
        let mut flat = Flattener {
            admission,
            edges: &mut self.edges,
            limit: self.edge_limit,
            work,
            origin,
            size,
            diagonal: crate::math::hypot(columns as f64, rows as f64),
            bounds,
            project,
            side: &mut self.side,
        };
        draw(&mut flat)?;
        let (left, top) = (region.left, region.top);
        let row_out = &mut self.row;
        let side = &mut self.side;
        let cut = Cut::new(bounds, project, columns);
        let resolve = |grid: &mut Grid, band_top: usize, end: usize| {
            let stride = grid.stride;
            for band_row in 0..end - band_top {
                let Some(touched) = grid.touched.get_mut(band_row) else {
                    break;
                };
                let (low, high) = core::mem::replace(touched, UNTOUCHED);
                // A rise beside a row untouched is left: the side is
                // cleared before each cover.
                if low > high {
                    continue;
                }
                let row = band_top + band_row;
                let beside = cut.beside(side, row);
                let base = band_row * stride;
                work.charge((high - low + 2) as u64)?;
                let cells = grid
                    .cells
                    .get_mut(base + low..(base + high + 1).min(base + stride))
                    .unwrap_or_default();
                if low <= cut.last {
                    let share = cut.row(row);
                    let seen = high.min(cut.last) + 1 - low;
                    let mut sum = 0.0f32;
                    let cells_out = cells.iter().zip(row_out.iter_mut()).take(seen);
                    if share >= 1.0 {
                        for (cell, alpha) in cells_out {
                            sum += *cell;
                            *alpha = fold(rule, sum);
                        }
                    } else {
                        for (cell, alpha) in cells_out {
                            sum += *cell;
                            *alpha = fold_within(rule, sum, share);
                        }
                    }
                    // A cut column is only ever the first cell written,
                    // the clip's left, or the last, its right side.
                    let end = low + seen.max(1) - 1;
                    let at_left = low == cut.first;
                    if at_left {
                        if let (Some(cell), Some(alpha)) = (cells.first(), row_out.first_mut()) {
                            *alpha = cut.fold(rule, *cell, beside, share, low);
                        }
                    }
                    let at_side = cut.side.is_some_and(|(column, _)| column == end);
                    if at_side && !(at_left && end == low) {
                        if let Some(alpha) = row_out.get_mut(end - low) {
                            *alpha = cut.fold(rule, sum, beside, share, end);
                        }
                    }
                    // Within the region, so these fit its i32 edges.
                    let y = top + row as i32;
                    let x = left + low as i32;
                    // Past the last cell written the sum holds, to the
                    // clip's side, whose cell is cut.
                    let after = low + seen;
                    if after > cut.last {
                        out.span(y, x, row_out.get(..seen).unwrap_or_default());
                    } else {
                        let to = match cut.side {
                            Some((column, _)) if column >= after => column,
                            _ => cut.last + 1,
                        };
                        let rest = fold_within(rule, sum, share);
                        let edge = (to <= cut.last).then(|| cut.fold(rule, sum, beside, share, to));
                        if edge.is_some() && to - after <= SHORT_RUN {
                            // One report, not a span, a run and a cell.
                            let run = row_out.get_mut(seen..seen + (to - after));
                            run.unwrap_or_default().fill(rest);
                            if let (Some(alpha), Some(edge)) = (row_out.get_mut(to - low), edge) {
                                *alpha = edge;
                            }
                            out.span(y, x, row_out.get(..=to - low).unwrap_or_default());
                        } else {
                            out.span(y, x, row_out.get(..seen).unwrap_or_default());
                            if to > after && rest > 0 {
                                out.solid(y, left + after as i32, (to - after) as u32, rest);
                            }
                            if let Some(edge) = edge.filter(|&edge| edge > 0) {
                                out.span(y, left + to as i32, &[edge]);
                            }
                        }
                    }
                }
                cells.fill(0.0);
            }
            Ok::<(), FillError>(())
        };
        sweep(
            admission,
            &mut self.grid,
            &self.edges,
            &mut self.bands,
            BAND_ROWS,
            resolve,
        )
    }

    /// `cover_region` on `Cells::Fine`: a band is `BAND_ROWS / MAX_FINE`
    /// fine rows, 4 pixel rows of `MAX_FINE` each, of fine cells twice the
    /// region's width, so the accumulator holds no more cells than a
    /// fill's 16 rows. Each fine cell's running sum is folded nonzero on
    /// its own, and a pixel is the mean of its fine cells.
    fn cover_fine(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        region: Region,
        clip: Option<ClipRect>,
        work: &mut Work,
        out: &mut impl Spans,
        draw: impl FnOnce(&mut Flattener<'_>) -> Result<(), FillError>,
    ) -> Result<(), FillError> {
        let fine = MAX_FINE;
        let (columns, rows) = (self.row.len(), {
            let height = i64::from(region.bottom) - i64::from(region.top);
            height.max(0) as usize
        });
        let (wide, tall) = (columns * fine, rows * fine);
        let band_rows = BAND_ROWS / fine;
        self.columns.clear();
        crate::allocation::resize_in(admission, &mut self.columns, columns, 0.0)?;
        let scale = fine as f64;
        let origin = (
            f64::from(region.left) * scale,
            f64::from(region.top) * scale,
        );
        let size = (wide as f64, tall as f64);
        let Some((bounds, project)) = within(clip, scale, origin, size)? else {
            return Ok(());
        };
        if project {
            self.side.clear();
            crate::allocation::resize_in(admission, &mut self.side, tall, 0.0)?;
        }
        self.grid
            .begin(admission, wide, tall, tall.min(band_rows))?;
        let mut flat = Flattener {
            admission,
            edges: &mut self.edges,
            limit: self.edge_limit,
            work,
            origin,
            size,
            diagonal: crate::math::hypot(wide as f64, tall as f64),
            bounds,
            project,
            side: &mut self.side,
        };
        draw(&mut flat)?;
        let (left, top) = (region.left, region.top);
        let (row_out, sums) = (&mut self.row, &mut self.columns);
        let share = 1.0 / (fine * fine) as f32;
        // A clip holding the region cuts nothing: covered as with none.
        if bounds != (0.0, 0.0, size.0, size.1) {
            let cut = Cut::new(bounds, project, wide);
            let side_column = cut.side.map_or(usize::MAX, |(column, _)| column);
            let side = &mut self.side;
            let resolve = |grid: &mut Grid, band_top: usize, end: usize| {
                let stride = grid.stride;
                for pixel_top in (0..end - band_top).step_by(fine) {
                    // Each fine row's cells written, rise beside, share
                    // within the clip and sum past its cells.
                    let mut lines = [(UNTOUCHED, 0.0f32, 0.0f32, 0.0f32); MAX_FINE];
                    let (mut first, mut last) = (usize::MAX, 0usize);
                    for (band_row, line) in (pixel_top..end - band_top).zip(&mut lines) {
                        let Some(touched) = grid.touched.get_mut(band_row) else {
                            break;
                        };
                        let range = core::mem::replace(touched, UNTOUCHED);
                        let row = band_top + band_row;
                        *line = (range, cut.beside(side, row), cut.row(row), 0.0);
                        let (low, high) = range;
                        if low > high {
                            continue;
                        }
                        work.charge((high - low + 2) as u64)?;
                        if low <= cut.last {
                            first = first.min(low / fine);
                            last = last.max(high.min(cut.last) / fine);
                        }
                    }
                    if first <= last {
                        // A clipped pixel row also folds its cut cells
                        // and the run past them, whatever its width.
                        work.charge((last - first + 2 + CUT_ROW_WORK) as u64)?;
                        for (band_row, line) in (pixel_top..).zip(&mut lines) {
                            let ((low, high), beside, rows, rest) = line;
                            if low > high {
                                continue;
                            }
                            let base = band_row * stride;
                            let mut sum = 0.0f32;
                            for column in first * fine..(last + 1) * fine {
                                sum += grid.cells.get(base + column).copied().unwrap_or(0.0);
                                let covered = if column == cut.first
                                    || column == side_column
                                    || column > cut.last
                                {
                                    cut.fine(sum, *beside, *rows, column)
                                } else {
                                    fold_fine_within(sum, *rows)
                                };
                                if let Some(total) = sums.get_mut(column / fine) {
                                    *total += covered;
                                }
                            }
                            *rest = sum;
                        }
                        for (total, alpha) in sums
                            .get_mut(first..=last)
                            .unwrap_or_default()
                            .iter_mut()
                            .zip(row_out.iter_mut())
                        {
                            *alpha = to_byte(*total * share);
                            *total = 0.0;
                        }
                        // Within the region, so these fit its i32 edges.
                        let y = top + ((band_top + pixel_top) / fine) as i32;
                        let seen = last - first + 1;
                        // Past them each fine row's sum holds: whole
                        // pixels are a run, and those the clip's side
                        // cuts are summed cell by cell.
                        let whole = match cut.side {
                            Some((column, _)) => column / fine,
                            None => (cut.last + 1) / fine,
                        };
                        let after = last + 1;
                        let beyond: f32 = lines
                            .iter()
                            .filter(|line| line.0 .0 <= line.0 .1)
                            .map(|&(_, _, rows, rest)| fold_fine_within(rest, rows) * fine as f32)
                            .sum();
                        let solid = to_byte(beyond * share);
                        let edge = |pixel: usize| {
                            let mut total = 0.0f32;
                            for &((low, high), beside, rows, rest) in &lines {
                                if low > high {
                                    continue;
                                }
                                for column in pixel * fine..(pixel + 1) * fine {
                                    total += cut.fine(rest, beside, rows, column);
                                }
                            }
                            to_byte(total * share)
                        };
                        let (cut_from, cut_to) = (after.max(whole), cut.last / fine + 1);
                        if cut.side.is_some() && whole.saturating_sub(after) <= SHORT_RUN {
                            // One report, not a span, a run and a pixel.
                            let run = row_out.get_mut(seen..seen + whole.saturating_sub(after));
                            run.unwrap_or_default().fill(solid);
                            for pixel in cut_from..cut_to {
                                if let Some(alpha) = row_out.get_mut(pixel - first) {
                                    *alpha = edge(pixel);
                                }
                            }
                            let reported = cut_to.max(after) - first;
                            out.span(
                                y,
                                left + first as i32,
                                row_out.get(..reported).unwrap_or_default(),
                            );
                        } else {
                            out.span(
                                y,
                                left + first as i32,
                                row_out.get(..seen).unwrap_or_default(),
                            );
                            if after < whole && solid > 0 {
                                out.solid(y, left + after as i32, (whole - after) as u32, solid);
                            }
                            for pixel in cut_from..cut_to {
                                let edge = [edge(pixel)];
                                if edge[0] > 0 {
                                    out.span(y, left + pixel as i32, &edge);
                                }
                            }
                        }
                    }
                    for (band_row, &((low, high), ..)) in (pixel_top..).zip(&lines) {
                        if low <= high {
                            let base = band_row * stride;
                            grid.cells
                                .get_mut(base + low..(base + high + 1).min(base + stride))
                                .unwrap_or_default()
                                .fill(0.0);
                        }
                    }
                }
                Ok::<(), FillError>(())
            };
            return sweep(
                admission,
                &mut self.grid,
                &self.edges,
                &mut self.bands,
                band_rows,
                resolve,
            );
        }
        let resolve = |grid: &mut Grid, band_top: usize, end: usize| {
            let stride = grid.stride;
            // A band's pixel rows, each of `fine` fine rows from its first.
            for pixel_top in (0..end - band_top).step_by(fine) {
                // Each fine row's folded coverage past its last cell
                // written, from the fine column after it.
                let mut rests = [(0usize, 0.0f32); MAX_FINE];
                let (mut first, mut last) = (usize::MAX, 0usize);
                for (band_row, rest) in (pixel_top..end - band_top).zip(&mut rests) {
                    let Some(touched) = grid.touched.get_mut(band_row) else {
                        break;
                    };
                    let (low, high) = core::mem::replace(touched, UNTOUCHED);
                    if low > high {
                        continue;
                    }
                    let base = band_row * stride;
                    work.charge((high - low + 2) as u64)?;
                    if low < wide {
                        // Whole pixels: the fine cells before `low` and
                        // past `high` in them are zero.
                        let (from, to) = (low / fine, ((high + 1).min(wide) - 1) / fine);
                        let cells = grid
                            .cells
                            .get(base + from * fine..base + (to + 1) * fine)
                            .unwrap_or_default();
                        let totals = sums.get_mut(from..=to).unwrap_or_default();
                        let sum = fold_fine(cells, totals, |s| s.abs().min(1.0));
                        *rest = ((to + 1) * fine, sum.abs().min(1.0));
                        first = first.min(from);
                        last = last.max(to);
                    }
                    grid.cells
                        .get_mut(base + low..(base + high + 1).min(base + stride))
                        .unwrap_or_default()
                        .fill(0.0);
                }
                if first > last {
                    continue;
                }
                // Within the reported pixels, each fine row's rest fills
                // its fine cells past its last; past them it is constant.
                let mut beyond = 0.0f32;
                for &(from, rest) in &rests {
                    if rest == 0.0 {
                        continue;
                    }
                    beyond += rest * fine as f32;
                    let mut column = from;
                    while column < (last + 1) * fine {
                        let pixel = column / fine;
                        let next = ((pixel + 1) * fine).min((last + 1) * fine);
                        if let Some(total) = sums.get_mut(pixel) {
                            *total += rest * (next - column) as f32;
                        }
                        column = next;
                    }
                }
                work.charge((last - first + 2) as u64)?;
                let pixels = sums.get_mut(first..=last).unwrap_or_default();
                for (total, alpha) in pixels.iter_mut().zip(row_out.iter_mut()) {
                    *alpha = to_byte(*total * share);
                    *total = 0.0;
                }
                // Within the region, so these fit its i32 edges.
                let y = top + ((band_top + pixel_top) / fine) as i32;
                let seen = last - first + 1;
                out.span(
                    y,
                    left + first as i32,
                    row_out.get(..seen).unwrap_or_default(),
                );
                let solid = to_byte(beyond * share);
                if last + 1 < columns && solid > 0 {
                    out.solid(
                        y,
                        left + (last + 1) as i32,
                        (columns - last - 1) as u32,
                        solid,
                    );
                }
            }
            Ok::<(), FillError>(())
        };
        sweep(
            admission,
            &mut self.grid,
            &self.edges,
            &mut self.bands,
            band_rows,
            resolve,
        )
    }

    /// A glyph's edge in grid units, added as it is made to the one band
    /// that holds every row.
    fn edge(&mut self, from: (f32, f32), to: (f32, f32), work: &mut Work) -> Result<(), Error> {
        let (rows, columns) = ((to.1 - from.1).abs(), (to.0 - from.0).abs());
        work.take(GLYPH_UNIT_WORK * (rows as u64 + columns as u64 + 2))?;
        if let Some(edge) = Edge::new(from, to) {
            self.grid.accumulate::<false>(&edge, 0, self.grid.rows);
        }
        Ok(())
    }

    /// TrueType's quadratic contour: consecutive off-curve points imply
    /// the on-curve midpoint between them, and the last point joins the
    /// first.
    fn contour(
        &mut self,
        contour: &[Point],
        place: &impl Fn(&Point) -> (f32, f32),
        work: &mut Work,
    ) -> Result<(), Error> {
        let (Some((first, tail)), Some((last, head))) =
            (contour.split_first(), contour.split_last())
        else {
            return Ok(());
        };
        let (start, rest) = if first.on {
            (place(first), tail)
        } else if last.on {
            (place(last), head)
        } else {
            (midpoint(place(last), place(first)), contour)
        };
        let mut pen = start;
        let mut control: Option<(f32, f32)> = None;
        for point in rest {
            let here = place(point);
            if point.on {
                match control.take() {
                    Some(control) => self.curve(pen, control, here, work)?,
                    None => self.edge(pen, here, work)?,
                }
                pen = here;
            } else {
                if let Some(control) = control {
                    let middle = midpoint(control, here);
                    self.curve(pen, control, middle, work)?;
                    pen = middle;
                }
                control = Some(here);
            }
        }
        match control {
            Some(control) => self.curve(pen, control, start, work),
            None => self.edge(pen, start, work),
        }
    }

    /// Flattened so the chords stray at most a thirty-second of a pixel: a
    /// quadratic's chords after `n` equal steps stray `|p0 - 2c + p1| / 4n²`.
    fn curve(
        &mut self,
        from: (f32, f32),
        control: (f32, f32),
        to: (f32, f32),
        work: &mut Work,
    ) -> Result<(), Error> {
        let dx = from.0 - 2.0 * control.0 + to.0;
        let dy = from.1 - 2.0 * control.1 + to.1;
        let difference = crate::math::sqrt32(dx * dx + dy * dy);
        let steps = (crate::math::ceil32(crate::math::sqrt32(8.0 * difference)) as usize)
            .clamp(1, MAX_CURVE_SEGMENTS);
        let mut pen = from;
        for step in 1..=steps {
            let t = step as f32 / steps as f32;
            let u = 1.0 - t;
            let next = if step == steps {
                to
            } else {
                (
                    u * u * from.0 + 2.0 * u * t * control.0 + t * t * to.0,
                    u * u * from.1 + 2.0 * u * t * control.1 + t * t * to.1,
                )
            };
            self.edge(pen, next, work)?;
            pen = next;
        }
        Ok(())
    }
}

/// Runs a fill's bands from the top: the edges that reach each, those
/// carried from the band above and those starting in it, are added to it
/// and `resolve` reports it and leaves it zero.
fn sweep(
    admission: &dyn crate::allocation::Reservations,
    grid: &mut Grid,
    edges: &[Edge],
    bands: &mut Bands,
    band_rows: usize,
    mut resolve: impl FnMut(&mut Grid, usize, usize) -> Result<(), FillError>,
) -> Result<(), FillError> {
    let rows = grid.rows;
    let band_rows = band_rows.max(1);
    let count = rows.div_ceil(band_rows);
    let Bands {
        starts,
        order,
        active,
    } = bands;
    starts.clear();
    crate::allocation::resize_in(admission, starts, count + 1, 0)?;
    let live = |edge: &Edge| edge.first_row() < edge.end_row(rows);
    for edge in edges.iter().filter(|edge| live(edge)) {
        if let Some(start) = starts.get_mut(edge.first_row() / band_rows + 1) {
            *start += 1;
        }
    }
    let mut total = 0;
    for start in starts.iter_mut() {
        total += *start;
        *start = total;
    }
    order.clear();
    crate::allocation::resize_in(admission, order, total, 0)?;
    for (index, edge) in edges.iter().enumerate().filter(|(_, edge)| live(edge)) {
        if let Some(start) = starts.get_mut(edge.first_row() / band_rows) {
            if let Some(slot) = order.get_mut(*start) {
                // Below `MAX_FILL_EDGES`, so it fits.
                *slot = index as u32;
            }
            *start += 1;
        }
    }
    // Each band's bucket now ends where the next one's began. The bands
    // hold at most every live edge, room reserved for them exactly.
    active.clear();
    crate::allocation::reserve_vec_exact(admission, active, total)?;
    let mut begun = 0;
    for band in 0..count {
        let top = band * band_rows;
        let end = (top + band_rows).min(rows);
        let ended = starts.get(band).copied().unwrap_or(begun);
        let fresh = order.get(begun..ended).unwrap_or_default();
        begun = ended;
        active.retain(|&index| {
            edges
                .get(index as usize)
                .is_some_and(|edge| edge.end_row(rows) > top)
        });
        crate::allocation::extend_from_slice_in(admission, active, fresh)?;
        for edge in active.iter().filter_map(|&index| edges.get(index as usize)) {
            grid.accumulate::<true>(edge, top, end);
        }
        resolve(grid, top, end)?;
    }
    grid.dirty = false;
    Ok(())
}

/// A path's lines and cubics into clipped edges, in device pixels less
/// the region's origin.
pub(crate) struct Flattener<'a> {
    pub(crate) admission: &'a dyn crate::allocation::Reservations,
    edges: &'a mut Vec<Edge>,
    /// Edges kept at most, at most `MAX_FILL_EDGES`.
    limit: usize,
    work: &'a mut Work,
    origin: (f64, f64),
    size: (f64, f64),
    diagonal: f64,
    /// Where lines are kept, from (left, top) to (right, bottom): the
    /// region's cells or a clip within them, in the same units.
    bounds: (f64, f64, f64, f64),
    /// Whether parts right of `bounds` are moved onto its right side, as
    /// a clip's are, rather than dropped, as the region's may be: their
    /// rise is kept beside each row, here.
    project: bool,
    side: &'a mut Vec<f32>,
}

/// `clip` scaled by `scale` and less `origin`, within a region of `size`
/// (the whole region with none), and whether its right side is inside
/// the region; none if it holds no area there.
#[allow(clippy::type_complexity)]
fn within(
    clip: Option<ClipRect>,
    scale: f64,
    origin: (f64, f64),
    (width, height): (f64, f64),
) -> Result<Option<((f64, f64, f64, f64), bool)>, FillError> {
    let Some(clip) = clip else {
        return Ok(Some(((0.0, 0.0, width, height), false)));
    };
    let sides = [clip.left, clip.top, clip.right, clip.bottom];
    if !sides.iter().all(|side| side.is_finite()) {
        return Err(FillError::Size);
    }
    let left = (clip.left * scale - origin.0).max(0.0);
    let top = (clip.top * scale - origin.1).max(0.0);
    let right = (clip.right * scale - origin.0).min(width);
    let bottom = (clip.bottom * scale - origin.1).min(height);
    if !(left < right && top < bottom) {
        return Ok(None);
    }
    Ok(Some(((left, top, right, bottom), right < width)))
}

impl Flattener<'_> {
    /// The rasterizer's edge limit.
    pub(crate) fn edge_limit(&self) -> usize {
        self.limit
    }

    /// `point` mapped, less the region's origin. Every placed point
    /// reaches `line` or `cubic`, which refuse one past `MAX_POINT`.
    fn place(&self, map: &Affine, point: (f32, f32)) -> (f64, f64) {
        let (x, y) = map.apply(point);
        (x - self.origin.0, y - self.origin.1)
    }

    /// `place` for a point already in f64.
    pub(crate) fn place_f64(&self, map: &Affine, point: (f64, f64)) -> (f64, f64) {
        let (x, y) = map.apply_f64(point);
        (x - self.origin.0, y - self.origin.1)
    }

    /// The region's width and height, and its diagonal.
    pub(crate) fn size(&self) -> ((f64, f64), f64) {
        (self.size, self.diagonal)
    }

    pub(crate) fn charge(&mut self, units: u64) -> Result<(), FillError> {
        self.work.charge(units)
    }

    /// Clips a line to the region, or to a clip within it: parts above
    /// or below it wind none of its cells and are dropped, and parts left
    /// of it are moved onto its left edge, where they still wind the
    /// cells right of them. Parts right of the region are dropped, and
    /// right of a clip moved onto its right edge, where their winding
    /// undoes the rest's, so past it a row winds nothing. A row's winding
    /// past its last edge is then constant, and reported as a solid run.
    pub(crate) fn line(&mut self, a: (f64, f64), b: (f64, f64)) -> Result<(), FillError> {
        let (left, top, right, bottom) = self.bounds;
        // Before a horizontal line is passed over, so one along a row is
        // refused too.
        if !(held(a) && held(b)) {
            return Err(FillError::Size);
        }
        if a.1 == b.1 || (a.1 <= top && b.1 <= top) || (a.1 >= bottom && b.1 >= bottom) {
            return Ok(());
        }
        let at_y = |y: f64| (a.0 + (b.0 - a.0) * (y - a.1) / (b.1 - a.1), y);
        let cut = |point: (f64, f64)| {
            if point.1 < top {
                at_y(top)
            } else if point.1 > bottom {
                at_y(bottom)
            } else {
                point
            }
        };
        let (a, b) = (cut(a), cut(b));
        // Where the line crosses each vertical edge, in order along it.
        let mut stops = [(0.0f64, a), (1.0, b), (1.0, b), (1.0, b)];
        let mut count = 1;
        for edge in [left, right] {
            let t = (edge - a.0) / (b.0 - a.0);
            if t > 0.0 && t < 1.0 {
                if let Some(stop) = stops.get_mut(count) {
                    *stop = (t, (edge, a.1 + (b.1 - a.1) * t));
                }
                count += 1;
            }
        }
        if let Some(last) = stops.get_mut(count) {
            *last = (1.0, b);
        }
        let used = stops.get_mut(..=count).unwrap_or_default();
        used.sort_unstable_by(|p, q| p.0.total_cmp(&q.0));
        let hold = |(x, y): (f64, f64)| (x.clamp(left, right) as f32, y.clamp(top, bottom) as f32);
        for pair in used.windows(2) {
            if let [(_, from), (_, to)] = pair {
                let right_of = from.0 >= right && to.0 >= right;
                if right_of && !self.project {
                    continue;
                }
                let (from, to) = (hold(*from), hold(*to));
                let crossed = (to.1 - from.1).abs() + (to.0 - from.0).abs();
                self.work.charge(crossed as u64 + 2)?;
                if right_of {
                    self.beside(from.1, to.1);
                    continue;
                }
                if let Some(edge) = Edge::new(from, to) {
                    if self.edges.len() >= self.limit {
                        return Err(FillError::Edges);
                    }
                    crate::allocation::push_in(self.admission, self.edges, edge)?;
                }
            }
        }
        Ok(())
    }

    /// A rise from `from` to `to` on a clip's right side, added to the
    /// rows it crosses, each by its part: a line there winds the side's
    /// cell by the share of it left of the side and every cell after it
    /// wholly, so a row's rise beside it is all the side needs.
    fn beside(&mut self, from: f32, to: f32) {
        let (sign, low, high) = if from < to {
            (1.0, from, to)
        } else {
            (-1.0, to, from)
        };
        for row in low as usize..crate::math::ceil32(high) as usize {
            let part = high.min((row + 1) as f32) - low.max(row as f32);
            if let Some(rise) = self.side.get_mut(row) {
                *rise += sign * part;
            }
        }
    }

    /// A cubic whose control points miss the region's rows, or lie wholly
    /// right of it, adds nothing to it, and one wholly left of it adds
    /// what its chord does: the two close a loop outside the region,
    /// which winds none of it. So does one wholly right of a clip.
    /// One much larger than the region is halved first, so each piece
    /// flattened is within four diagonals of it and its lines are few.
    fn cubic(&mut self, points: [(f64, f64); 4], splits: u32) -> Result<(), FillError> {
        self.work.charge(1)?;
        if !points.iter().all(|&point| held(point)) {
            return Err(FillError::Size);
        }
        let [p0, p1, p2, p3] = points;
        let xs = [p0.0, p1.0, p2.0, p3.0];
        let ys = [p0.1, p1.1, p2.1, p3.1];
        let low = |values: [f64; 4]| values.iter().copied().fold(f64::INFINITY, f64::min);
        let high = |values: [f64; 4]| values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let (left, right, top, bottom) = (low(xs), high(xs), low(ys), high(ys));
        let (x0, y0, x1, y1) = self.bounds;
        if bottom <= y0 || top >= y1 || (left >= x1 && !self.project) {
            return Ok(());
        }
        if right <= x0 || left >= x1 {
            return self.line(p0, p3);
        }
        if (right - left).max(bottom - top) > 4.0 * self.diagonal && splits < MAX_SPLITS {
            // Within `MAX_POINT` the sum could not overflow either; halved
            // first or after, a midpoint is the same value.
            let mid = |p: (f64, f64), q: (f64, f64)| (0.5 * p.0 + 0.5 * q.0, 0.5 * p.1 + 0.5 * q.1);
            let (a, b, c) = (mid(p0, p1), mid(p1, p2), mid(p2, p3));
            let (d, e) = (mid(a, b), mid(b, c));
            let f = mid(d, e);
            self.cubic([p0, a, d, f], splits + 1)?;
            return self.cubic([f, e, c, p3], splits + 1);
        }
        let steps = cubic_steps(points);
        let mut pen = p0;
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            let u = 1.0 - t;
            let next = if step == steps {
                p3
            } else {
                let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                (
                    a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
                    a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
                )
            };
            self.work.charge(1)?;
            self.line(pen, next)?;
            pen = next;
        }
        Ok(())
    }
}

/// Wang's bound: a cubic's chords after n equal steps stray at most 3/4
/// of its larger second difference over n², a thirty-second of a pixel
/// at n = √(24 m), here of device points.
pub(crate) fn cubic_steps([p0, p1, p2, p3]: [(f64, f64); 4]) -> usize {
    let second = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        crate::math::hypot(p.0 - 2.0 * q.0 + r.0, p.1 - 2.0 * q.1 + r.1)
    };
    let most = second(p0, p1, p2).max(second(p1, p2, p3));
    (crate::math::ceil(crate::math::sqrt(24.0 * most)) as usize).clamp(1, MAX_PIECE_SEGMENTS)
}

/// Whether a placed point is within `MAX_POINT` on both axes; NaN is not.
fn held((x, y): (f64, f64)) -> bool {
    x.abs() <= MAX_POINT && y.abs() <= MAX_POINT
}

/// Each pixel's `fine` cells' coverage, by `fold` of their running sum,
/// added to its total; the sum after them.
fn fold_fine(cells: &[f32], totals: &mut [f32], fold: impl Fn(f32) -> f32) -> f32 {
    let mut sum = 0.0f32;
    let (pixels, _) = cells.as_chunks::<MAX_FINE>();
    // Past an edge's cells the sum holds: its coverage is kept.
    let mut held = fold(sum);
    for (pixel, total) in pixels.iter().zip(totals) {
        if pixel.iter().all(|&cell| cell == 0.0) {
            *total += held * MAX_FINE as f32;
            continue;
        }
        let mut covered = 0.0f32;
        for cell in pixel {
            sum += *cell;
            covered += fold(sum);
        }
        *total += covered;
        held = fold(sum);
    }
    sum
}

/// Where a clip cuts a cover's cells, in the cover's units: its sides,
/// the last column it reaches, and, where parts right of it are moved
/// onto its right side, the column that side crosses and its share left
/// of it. A cut cell's sum is folded as its mean over the part inside
/// and scaled back, so a winding of 2 or more there is not taken as its
/// area.
#[derive(Clone, Copy)]
struct Cut {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    first: usize,
    last: usize,
    side: Option<(usize, f32)>,
}

/// A run past a row's last cell written at most this long is reported
/// in its span with the clip's side cell after it: one report, where a
/// narrow clip's rows would be three.
const SHORT_RUN: usize = 8;

/// Work a stroke's clipped pixel row costs past its cells: narrow ones
/// are mostly the cut cells' folds.
const CUT_ROW_WORK: usize = 8;

/// A cut cell's share inside below which it is taken as none: under a
/// quarter of a level, and the mean past it is not divided out.
const LEAST_SHARE: f32 = 1.0 / 1024.0;

impl Cut {
    fn new(
        (left, top, right, bottom): (f64, f64, f64, f64),
        project: bool,
        columns: usize,
    ) -> Self {
        let reach = (crate::math::ceil(right) as usize).clamp(1, columns.max(1));
        let fraction = right - crate::math::floor(right);
        Self {
            left: left as f32,
            top: top as f32,
            right: right as f32,
            bottom: bottom as f32,
            first: left as usize,
            last: if project {
                reach - 1
            } else {
                columns.max(1) - 1
            },
            side: (project && fraction > 0.0).then_some((right as usize, fraction as f32)),
        }
    }

    /// Row `row`'s share within the clip.
    fn row(&self, row: usize) -> f32 {
        let at = row as f32;
        ((at + 1.0).min(self.bottom) - at.max(self.top)).clamp(0.0, 1.0)
    }

    /// Column `column`'s share within the clip, its cut ones alone.
    fn column(&self, column: usize) -> f32 {
        if column != self.first && self.side.is_none_or(|(side, _)| side != column) {
            return 1.0;
        }
        let at = column as f32;
        ((at + 1.0).min(self.right) - at.max(self.left)).clamp(0.0, 1.0)
    }

    /// Row `row`'s rise beside the side, taken: none without one.
    fn beside(&self, side: &mut [f32], row: usize) -> f32 {
        match self.side {
            Some(_) => side.get_mut(row).map_or(0.0, core::mem::take),
            None => 0.0,
        }
    }

    /// The sum at `column`, the rise beside added in the side's cell.
    fn sum(&self, sum: f32, beside: f32, column: usize) -> f32 {
        match self.side {
            Some((side, fraction)) if side == column => sum + beside * (1.0 - fraction),
            _ => sum,
        }
    }

    /// A cell's byte by `rule` from its sum, of a row whose share within
    /// the clip is `share`.
    fn fold(&self, rule: Rule, sum: f32, beside: f32, share: f32, column: usize) -> u8 {
        let share = share * self.column(column);
        fold_within(rule, self.sum(sum, beside, column), share)
    }

    /// A fine cell's coverage, folded nonzero, of a fine row whose share
    /// within the clip is `share`; none past the clip.
    fn fine(&self, sum: f32, beside: f32, share: f32, column: usize) -> f32 {
        if column > self.last {
            return 0.0;
        }
        fold_fine_within(self.sum(sum, beside, column), share * self.column(column))
    }
}

/// `fold` of a cell whose share within a clip is `share`: its mean over
/// that part, folded, times it.
fn fold_within(rule: Rule, sum: f32, share: f32) -> u8 {
    if share >= 1.0 {
        return fold(rule, sum);
    }
    if share < LEAST_SHARE {
        return 0;
    }
    (coverage(rule, sum / share) * share * 255.0 + 0.5) as u8
}

/// A fine cell's coverage, nonzero, at `share` within a clip as
/// `fold_within` takes it.
fn fold_fine_within(sum: f32, share: f32) -> f32 {
    if share >= 1.0 {
        return sum.abs().min(1.0);
    }
    if share < LEAST_SHARE {
        return 0.0;
    }
    (sum / share).abs().min(1.0) * share
}

/// Coverage 0 to 1 as a byte, rounded.
fn to_byte(coverage: f32) -> u8 {
    crate::math::round32(coverage.clamp(0.0, 1.0) * 255.0) as u8
}

/// A cell's coverage from its winding sum, as a byte.
fn fold(rule: Rule, sum: f32) -> u8 {
    (coverage(rule, sum) * 255.0 + 0.5) as u8
}

/// A cell's coverage, 0 to 1, from its winding sum.
fn coverage(rule: Rule, sum: f32) -> f32 {
    match rule {
        Rule::NonZero => sum.abs().min(1.0),
        Rule::EvenOdd => {
            let wound = sum.abs() % 2.0;
            if wound > 1.0 {
                2.0 - wound
            } else {
                wound
            }
        }
    }
}

fn midpoint(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    (0.5 * (a.0 + b.0), 0.5 * (a.1 + b.1))
}
