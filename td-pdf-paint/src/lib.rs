//! td's PDF painter (DESIGN.md): a page of a td-pdf `Document` painted
//! into a tile of pixels through td-coverage's rasterizer, every byte
//! it holds charged to the caller's budget and every cell to its work.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod glyph;
mod list;
mod paint;
mod shade;
pub mod view;

use core::sync::atomic::AtomicBool;

use td_alloc::Budget;
use td_pdf::{Document, Effort, Matrix, Missing, Page};

pub use glyph::Faces;
pub use list::{draw_list, List};

/// A tile's width and height at most.
pub const MAX_TILE_AXIS: usize = 2048;
/// Edges one fill, stroke or clip keeps at most; past it that primitive
/// is skipped.
pub const MAX_EDGES: usize = 1 << 17;
/// Pixels per point at most: 1600 % of a page at 72 pixels to the inch.
pub const MAX_SCALE: f64 = 16.0;

/// Why a tile was not painted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The page stopped: td-pdf's refusal, or the painter's own budget,
    /// work or cancel as td-pdf names them.
    Pdf(td_pdf::Error),
    /// A tile of no pixels or past `MAX_TILE_AXIS`, a buffer not four
    /// bytes a pixel of it, or a scale not finite, positive and at most
    /// `MAX_SCALE`.
    Tile,
}

impl From<td_pdf::Error> for Error {
    fn from(error: td_pdf::Error) -> Self {
        Self::Pdf(error)
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Pdf(error) => error.fmt(f),
            Self::Tile => f.write_str("a tile outside the painter's bounds"),
        }
    }
}

/// The part of a page's pixels a tile covers: from `left` and `top` of
/// the page's extent at its scale (`extent`), `width` by `height`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Tile {
    pub left: i32,
    pub top: i32,
    pub width: usize,
    pub height: usize,
}

/// What one tile asks: the page, at `scale` pixels per point, the
/// tile of it, the faces standing in for fonts the document does not
/// embed, and the caller's bounds. `budget` takes the interpreter's
/// storage, each content stream (decoded within `stream_limit`) and the
/// painter's scratch; `work` is the painter's allowance of coverage
/// units beside td-pdf's `Effort`; `cancel` is read before every
/// primitive, as `Effort` reads the same flag.
pub struct Request<'r, 'f> {
    pub page: &'r Page,
    pub scale: f64,
    pub tile: Tile,
    pub faces: &'r Faces<'f>,
    pub budget: &'r Budget,
    pub stream_limit: usize,
    pub work: u64,
    pub cancel: &'r AtomicBool,
}

/// What a painted tile met and did not draw: td-pdf's gaps, and how many
/// primitives the painter itself skipped (a fill or stroke past
/// `MAX_EDGES` or td-coverage's per-fill work, a glyph whose outline does not
/// read or whose face is not loaded, an image or shading under a
/// transform with no inverse).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Drawn {
    pub missing: Missing,
    pub skipped: u32,
}

/// The page's extent in pixels at `scale`, wide and high as it is shown:
/// its crop box turned by `/Rotate`, at `/UserUnit` points a unit.
pub fn extent(page: &Page, scale: f64) -> (f64, f64) {
    let s = scale * page.user_unit;
    let (w, h) = (page.crop_box.width() * s, page.crop_box.height() * s);
    match page.rotate {
        90 | 270 => (h, w),
        _ => (w, h),
    }
}

/// The map from the page's default user space to its pixels at `scale`,
/// y down from the top left of the page as it is shown.
pub fn page_matrix(page: &Page, scale: f64) -> Matrix {
    let s = scale * page.user_unit;
    let b = page.crop_box;
    let (a, b_, c, d, e, f) = match page.rotate {
        90 => (0.0, s, s, 0.0, -s * b.y0, -s * b.x0),
        180 => (-s, 0.0, 0.0, s, s * b.x1, -s * b.y0),
        270 => (0.0, -s, -s, 0.0, s * b.y1, s * b.x1),
        _ => (s, 0.0, 0.0, -s, -s * b.x0, s * b.y1),
    };
    Matrix {
        a,
        b: b_,
        c,
        d,
        e,
        f,
    }
}

/// Paints `request`'s tile of its page into `out`, premultiplied
/// blue, green, red and alpha rows from the top with no padding, as
/// td-ui's `picture::Fitted` holds them: the page's paper white, then
/// its content. Only a refusal of td-pdf's, the budget, the work or
/// cancel stops it; what it met and did not draw it returns.
pub fn draw_tile(
    doc: &mut Document<'_>,
    request: &Request<'_, '_>,
    effort: &mut Effort<'_>,
    out: &mut [u8],
) -> Result<Drawn, Error> {
    let device = begin(request, out)?;
    let mut painter = paint::Painter::new(request, device, out)?;
    let missing = doc.draw_page(
        request.page,
        &mut painter,
        request.budget,
        request.stream_limit,
        effort,
    )?;
    Ok(Drawn {
        missing,
        skipped: painter.skipped(),
    })
}

/// Checks `request` and `out` against the painter's bounds, lays the
/// paper, and gives the map from the page's default user space to the
/// tile's pixels.
fn begin(request: &Request<'_, '_>, out: &mut [u8]) -> Result<Matrix, Error> {
    let tile = request.tile;
    let pixels = tile
        .width
        .checked_mul(tile.height)
        .and_then(|n| n.checked_mul(4));
    let fits = tile.width > 0
        && tile.height > 0
        && tile.width <= MAX_TILE_AXIS
        && tile.height <= MAX_TILE_AXIS
        && pixels == Some(out.len());
    let scaled = request.scale.is_finite() && request.scale > 0.0 && request.scale <= MAX_SCALE;
    if !(fits && scaled) {
        return Err(Error::Tile);
    }
    if request.cancel.load(core::sync::atomic::Ordering::Relaxed) {
        return Err(Error::Pdf(td_pdf::Error::Cancelled));
    }
    out.fill(255);
    let page = page_matrix(request.page, request.scale);
    Ok(Matrix {
        e: page.e - f64::from(tile.left),
        f: page.f - f64::from(tile.top),
        ..page
    })
}
