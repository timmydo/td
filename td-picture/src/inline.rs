//! A page's inline pictures as its layouts lay them (td-web/DESIGN.md
//! §10, "Subresources"): each decoded picture, the copies
//! fitted to the boxes it is laid in, and the set a layout lays, by node.
//! Where the pictures come from, and on what thread, is the caller's.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub use crate::Blank;
use td_alloc::Resident;
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_html::document::NodeId;
pub use td_layout::block::painted_box_by_ratio as by_ratio;
use td_layout::block::{painted_dimensions, IntrinsicSize};
use td_pixels::Fitted;

/// The prefix for readers with a fixed list and the canvas bitmap limit.
pub const MAX_PICTURES: usize = 128;

/// Told what dropped, on the thread its last drop runs on: a caller that
/// keeps a page's last drops on one thread checks it so. Shared by every
/// value it rides on, and never let go.
pub type Witness = &'static (dyn Fn(&'static str) + Send + Sync);

/// A witness riding on a value, told `what` when the value drops; none by
/// default.
pub struct Witnessed {
    witness: Option<Witness>,
    what: &'static str,
}

impl Witnessed {
    /// No one told.
    pub const fn none(what: &'static str) -> Self {
        Self {
            witness: None,
            what,
        }
    }

    pub fn new(what: &'static str, witness: Witness) -> Self {
        Self {
            witness: Some(witness),
            what,
        }
    }

    /// The same witness, told `what` of another value.
    fn also(&self, what: &'static str) -> Self {
        Self {
            witness: self.witness,
            what,
        }
    }
}

impl Drop for Witnessed {
    fn drop(&mut self) {
        if let Some(witness) = &self.witness {
            witness(self.what);
        }
    }
}

/// A decoded picture: its pixels, premultiplied in the raster's order at
/// its own size, charged to its page's pictures term, shared by the
/// caller's pictures and the layouts that lay it.
pub struct Inline {
    picture: Resident<Fitted>,
    /// Its intrinsic size: its pixels as stored (a JPEG may be decoded at
    /// a smaller scale), a painted one's in 1/64 CSS px (`painted`), or a
    /// painted one's ratio alone (`ratio`). Saturated to `u32`, as a
    /// layout's sizes are.
    natural: (u32, u32),
    /// Every pixel opaque: drawn by copying, not blending.
    opaque: bool,
    /// Its pixels a clear pixel beside its natural size, not a painting
    /// (`blank`).
    blank: Option<Blank>,
    /// Its pixels to a CSS px: a `srcset` candidate's, else 1. An `f32`,
    /// to keep an `Inline` small.
    density: f32,
    /// What `natural` is.
    kind: Natural,
    /// A painted one's body, kept to paint it again at another box: the
    /// caller's, charged where it chose (`with_source`).
    source: Option<BudgetShared<BudgetVec<u8>>>,
    /// The box in device pixels it was painted for (`with_box`), each
    /// side saturated to `u32`; none, which no box laid is, as (0, 0).
    painted_for: (u32, u32),
    /// Which picture it is (`serial`).
    serial: u64,
    witness: Witnessed,
}

/// The next `Inline`'s serial.
static SERIAL: AtomicU64 = AtomicU64::new(0);

/// What an `Inline`'s natural size is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Natural {
    /// Its pixels.
    Pixels,
    /// Its drawing's, in 1/64 CSS px, whatever pixels it was painted in
    /// (`Inline::painted`).
    Painted,
    /// Its drawing's ratio alone, its width to its height
    /// (`Inline::ratio`).
    Ratio,
}

impl Inline {
    /// Place a painted picture by its natural size or ratio, keeping its charge,
    /// blank state and the caller's drop witness.
    pub fn from_painted(painted: crate::Painted, witness: Option<Witness>) -> Self {
        let inline = if painted.ratio_only {
            Self::ratio(painted.picture, painted.natural, witness)
        } else {
            Self::painted(painted.picture, painted.natural, witness)
        };
        inline.with_blank(painted.blank)
    }

    /// `picture`, of intrinsic size `natural`; told `inline` as it drops,
    /// and its fitted copies `fit`.
    pub fn new(
        picture: Resident<Fitted>,
        natural: (usize, usize),
        witness: Option<Witness>,
    ) -> Self {
        let opaque = picture.bgra.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let saturate = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Self {
            picture,
            natural: (saturate(natural.0), saturate(natural.1)),
            opaque,
            blank: None,
            density: 1.0,
            kind: Natural::Pixels,
            source: None,
            painted_for: (0, 0),
            // A 64-bit count never comes round again.
            serial: SERIAL.fetch_add(1, Ordering::Relaxed),
            witness: Witnessed {
                witness,
                what: "inline",
            },
        }
    }

    /// At `density` pixels to a CSS px, a `srcset` candidate's: one not
    /// positive and finite (a `0x`, an infinite `w` density) is laid as
    /// `intrinsic` says.
    pub fn with_density(self, density: f64) -> Self {
        Self {
            density: density as f32,
            ..self
        }
    }

    /// Keeping `source`, the body it was painted from, to paint it again
    /// at another box; let go with it.
    pub fn with_source(self, source: BudgetShared<BudgetVec<u8>>) -> Self {
        Self {
            source: Some(source),
            ..self
        }
    }

    /// Its pixels a clear pixel beside its natural size and ratio, which
    /// a layout lays it by, recording its box with no copy of that pixel
    /// fitted to it and nothing drawn there.
    pub fn with_blank(self, blank: Option<Blank>) -> Self {
        Self { blank, ..self }
    }

    /// What its clear pixel is, if it is one (`with_blank`).
    pub fn blank(&self) -> Option<Blank> {
        self.blank
    }

    /// Painted for a box of `width` by `height` device pixels: in that
    /// box's pixels, or each side over a whole factor rounded up, which a
    /// layout laying it there draws at that factor with no copy.
    pub fn with_box(self, (width, height): (usize, usize)) -> Self {
        let saturate = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Self {
            painted_for: (saturate(width), saturate(height)),
            ..self
        }
    }

    /// The box in device pixels it was painted for, if it was.
    pub fn painted_for(&self) -> Option<(usize, usize)> {
        let widen = |n: u32| usize::try_from(n).unwrap_or(usize::MAX);
        let (w, h) = self.painted_for;
        (w > 0 && h > 0).then(|| (widen(w), widen(h)))
    }

    /// Which picture it is: each made (`new`, `painted`, `ratio`) is
    /// another, never one let go, and kept by its `with_*`s and its
    /// copies (`FitCopy::from`).
    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// The body it was painted from, if it keeps one.
    pub fn source(&self) -> Option<&BudgetShared<BudgetVec<u8>>> {
        self.source.as_ref()
    }

    /// Painted from a drawing (`painted`, `ratio`), not decoded: what may
    /// be painted again at another box.
    pub fn is_painted(&self) -> bool {
        self.kind != Natural::Pixels
    }

    /// Its pixels to a CSS px, as `with_density` set it.
    pub fn density(&self) -> f64 {
        f64::from(self.density)
    }

    /// `picture`, painted from a drawing whose natural size is `natural`
    /// CSS px, each rounded to 1/64 and saturated (not a number is 0):
    /// laid at that size over its density, whatever pixels it was
    /// painted in, its ratio its natural size's.
    pub fn painted(
        picture: Resident<Fitted>,
        natural: (f64, f64),
        witness: Option<Witness>,
    ) -> Self {
        Self {
            natural: painted_dimensions(natural, false),
            kind: Natural::Painted,
            ..Self::new(picture, (0, 0), witness)
        }
    }

    /// `picture`, painted from a drawing with a natural ratio, `ratio`'s
    /// width to its height, and no natural width or height: a layout lays
    /// it by the ratio alone, filling the width it has (td-layout's ratio
    /// alone), whatever pixels it was painted in and its density. Kept to
    /// one part in 2²⁴; one not positive and finite is no ratio,
    /// laid as a picture of no natural size is.
    pub fn ratio(picture: Resident<Fitted>, ratio: (f64, f64), witness: Option<Witness>) -> Self {
        Self {
            natural: painted_dimensions(ratio, true),
            kind: Natural::Ratio,
            ..Self::new(picture, (0, 0), witness)
        }
    }

    /// Its intrinsic size for a layout, in 1/64 CSS px: its natural size
    /// over its density, rounded and saturating, its ratio its natural
    /// size's. An infinite density is 0x0 CSS px with no ratio, as HTML's
    /// natural size is, and so is a painted one with a zero side; a
    /// density of 0 or not a number is laid at 1.
    pub fn intrinsic(&self) -> IntrinsicSize {
        self.natural_size().intrinsic()
    }

    /// The layout inputs that survive releasing the pixels.
    pub fn natural_size(&self) -> NaturalSize {
        NaturalSize {
            natural: self.natural,
            kind: self.kind,
            density: self.density,
        }
    }
}

/// A picture's dimensions or ratio, independent of its storage.
#[derive(Clone, Copy, Debug)]
pub struct NaturalSize {
    natural: (u32, u32),
    kind: Natural,
    density: f32,
}

impl NaturalSize {
    /// As `Shown::at`, for a candidate whose density depends on the viewport.
    pub fn at(self, density: f64) -> Self {
        Self {
            density: density as f32,
            ..self
        }
    }

    pub fn intrinsic(self) -> IntrinsicSize {
        let (width, height) = self.natural;
        if self.kind == Natural::Ratio {
            return IntrinsicSize {
                width: None,
                height: None,
                ratio: (width > 0 && height > 0).then_some((width, height)),
            };
        }
        let density = f64::from(self.density);
        let density = if density.is_nan() || density <= 0.0 {
            1.0
        } else {
            density
        };
        // A painted one's natural size is already in 1/64 CSS px.
        let density = if self.kind == Natural::Painted {
            density * 64.0
        } else {
            density
        };
        if density == 1.0 {
            return IntrinsicSize::picture_px(width, height);
        }
        // `as` saturates: an f64 past u32 is u32::MAX, NaN none.
        let sixty_fourths = |n: u32| td_math::f64::round(f64::from(n) * 64.0 / density) as u32;
        IntrinsicSize {
            ratio: (density.is_finite() && width > 0 && height > 0).then_some((width, height)),
            ..IntrinsicSize::picture(sixty_fourths(width), sixty_fourths(height))
        }
    }
}

impl Inline {
    pub fn picture(&self) -> &Fitted {
        &self.picture
    }

    pub fn opaque(&self) -> bool {
        self.opaque
    }

    /// Its natural size as stored: its pixels, a decoded picture's; a
    /// painted one's in 1/64 CSS px (`Inline::painted`); or a painted
    /// one's ratio alone, its larger side 2²⁴ (`Inline::ratio`).
    pub fn natural(&self) -> (usize, usize) {
        let widen = |n: u32| usize::try_from(n).unwrap_or(usize::MAX);
        (widen(self.natural.0), widen(self.natural.1))
    }

    /// The whole multiple of its size `width` by `height` device pixels
    /// is, if they are one: a box it is drawn in with no copy.
    pub fn factor(&self, width: usize, height: usize) -> Option<usize> {
        let factor = width.checked_div(self.picture.width)?;
        (factor > 0
            && factor.checked_mul(self.picture.width) == Some(width)
            && factor.checked_mul(self.picture.height) == Some(height))
        .then_some(factor)
    }

    /// The picture fitted to `width` by `height` device pixels, charged
    /// to `term`: none when refused.
    pub fn fit(
        &self,
        width: usize,
        height: usize,
        term: &Budget,
        work: &mut u64,
        cancel: &AtomicBool,
    ) -> Option<FitCopy> {
        let cost = self.picture.fit_exact_cost(width, height)?;
        // Its steps spent only once its room is had.
        let left = work.checked_sub(cost.steps)?;
        let bytes = width.checked_mul(height)?.checked_mul(4)?;
        let charge = term.charge(bytes).ok()?;
        let scratch = term.charge(cost.scratch).ok()?;
        *work = left;
        let fitted = self
            .picture
            .fit_exact_until(term, width, height, &|| cancel.load(Ordering::SeqCst))?;
        drop(scratch);
        let capacity = fitted.bgra.capacity();
        Some(FitCopy {
            fitted: Resident::new(fitted, charge, capacity).ok()?,
            // An average of opaque pixels is opaque.
            opaque: self.opaque,
            from: self.serial,
            _witness: self.witness.also("fit"),
        })
    }
}

/// How a copy lays a tile side by side: `across` by `down` of them, the
/// tile k along an axis at k times that axis's pitch, rounded, in device
/// pixels. A pitch of the tile's side lays them abutting; a longer one,
/// `background-repeat: space`'s, leaves clear pixels between.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub across: usize,
    pub down: usize,
    pub pitch: (f64, f64),
}

impl Grid {
    /// One tile alone.
    pub const ONE: Self = Self {
        across: 1,
        down: 1,
        pitch: (0.0, 0.0),
    };

    /// Where tile `k` along an axis of `pitch` starts.
    fn offset(k: usize, pitch: f64) -> Option<usize> {
        let at = td_math::f64::round(k as f64 * pitch);
        (at >= 0.0 && at < usize::MAX as f64).then_some(at as usize)
    }

    /// The copy's size for a tile of `width` by `height`: the last tile's
    /// far edges.
    pub fn size(&self, width: usize, height: usize) -> Option<(usize, usize)> {
        let side = |n: usize, pitch: f64, tile: usize| {
            Self::offset(n.checked_sub(1)?, pitch)?.checked_add(tile)
        };
        Some((
            side(self.across, self.pitch.0, width)?,
            side(self.down, self.pitch.1, height)?,
        ))
    }
}

impl Inline {
    /// The picture fitted to a tile of `width` by `height` device pixels,
    /// laid side by side into one copy as `grid` says, charged to `term`
    /// within `work` steps, a step a pixel of the copy laid beside the
    /// fitting's: what a background picture repeated finer than a few
    /// pixels is drawn from, so it is drawn a few times rather than once
    /// a pixel. None when refused.
    pub fn fit_tiled(
        &self,
        width: usize,
        height: usize,
        grid: Grid,
        term: &Budget,
        work: &mut u64,
        cancel: &AtomicBool,
    ) -> Option<FitCopy> {
        if width == 0 || height == 0 {
            return None;
        }
        if grid.across <= 1 && grid.down <= 1 {
            return self.fit(width, height, term, work, cancel);
        }
        let (wide, tall) = grid.size(width, height)?;
        let pixels = wide.checked_mul(tall)?;
        // The tile itself where it is not the picture's own size.
        let own = (self.picture.width, self.picture.height) == (width, height);
        let tile = match own {
            true => None,
            false => Some(self.fit(width, height, term, work, cancel)?),
        };
        let source: &Fitted = tile.as_ref().map_or(&self.picture, FitCopy::fitted);
        let left = work.checked_sub(u64::try_from(pixels).ok()?)?;
        let charge = term.charge(pixels.checked_mul(4)?).ok()?;
        let mut block = Fitted::transparent(term, wide, tall)?;
        *work = left;
        let row = width.checked_mul(4)?;
        for down in 0..grid.down {
            let top = Grid::offset(down, grid.pitch.1)?;
            for y in 0..height {
                if y % 64 == 0 && cancel.load(Ordering::SeqCst) {
                    return None;
                }
                let from = y.checked_mul(row)?;
                let line = source.bgra.get(from..from.checked_add(row)?)?;
                let start = top.checked_add(y)?.checked_mul(wide)?;
                for across in 0..grid.across {
                    let to = start
                        .checked_add(Grid::offset(across, grid.pitch.0)?)?
                        .checked_mul(4)?;
                    block
                        .bgra
                        .get_mut(to..to.checked_add(row)?)?
                        .copy_from_slice(line);
                }
            }
        }
        // The tile let go, its charge with it.
        drop(tile);
        let capacity = block.bgra.capacity();
        let abutting = width.checked_mul(grid.across) == Some(wide)
            && height.checked_mul(grid.down) == Some(tall);
        Some(FitCopy {
            fitted: Resident::new(block, charge, capacity).ok()?,
            opaque: self.opaque && abutting,
            from: self.serial,
            _witness: self.witness.also("fit"),
        })
    }
}

/// A picture fitted to the box a layout lays it in, charged to its page's
/// pictures term, shared by the layouts that lay that picture at that
/// size.
pub struct FitCopy {
    fitted: Resident<Fitted>,
    opaque: bool,
    /// The serial of the picture it was fitted from.
    from: u64,
    /// Held for its drop.
    _witness: Witnessed,
}

impl FitCopy {
    pub fn fitted(&self) -> &Fitted {
        &self.fitted
    }

    pub fn opaque(&self) -> bool {
        self.opaque
    }

    /// The serial of the picture it was fitted from (`Inline::serial`).
    pub fn from(&self) -> u64 {
        self.from
    }
}

/// A picture a layout lays: its `img`, the density it is laid at, and
/// the picture.
pub struct Shown {
    node: NodeId,
    density: f32,
    inline: BudgetShared<Inline>,
}

// A set's entry costs what it did before it carried a density.
const _: () =
    assert!(core::mem::size_of::<Shown>() == core::mem::size_of::<(usize, BudgetShared<Inline>)>());

impl Shown {
    /// `inline` laid for `node` at its own density.
    pub fn new(node: NodeId, inline: BudgetShared<Inline>) -> Self {
        Self {
            node,
            density: inline.density,
            inline,
        }
    }

    /// Laid at `density` rather than its own: a `w` candidate's in the
    /// environment the layout is for, whose `sizes` may differ from the
    /// one it was chosen in.
    pub fn at(self, density: f64) -> Self {
        Self {
            density: density as f32,
            ..self
        }
    }
}

/// A background picture a layout lays, by the URL a style names it with:
/// the index of the sheet that declared it and its text as written
/// (td-css's `Images::sheet` and `Images::url`), which the caller
/// resolved and fetched.
pub struct Backdrop {
    pub sheet: Option<u16>,
    pub url: BudgetString,
    pub inline: BudgetShared<Inline>,
    key: u64,
}

impl Backdrop {
    pub fn new(sheet: Option<u16>, url: BudgetString, inline: BudgetShared<Inline>) -> Self {
        let key = url_key(sheet, url.as_str());
        Self {
            sheet,
            url,
            inline,
            key,
        }
    }
}

/// The bytes of URL text one walk over a layout's boxes may read to find
/// their background pictures by (`Set::find_backdrop`, and td-web's
/// gathering), `URL_READ` more for each URL: past it, the boxes after
/// name none. A walk that reads a computed value once while it recurs
/// spends it only on many distinct ones.
pub const MAX_URL_WORK: usize = 4 << 20;
/// What a URL read costs beside its bytes.
pub const URL_READ: usize = 64;

/// The key a background picture is found by: FNV-1a over the index of
/// the sheet naming it and its text.
pub fn url_key(sheet: Option<u16>, text: &str) -> u64 {
    let sheet = sheet.map_or(0, |at| u32::from(at) + 1).to_le_bytes();
    let mut key: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sheet.iter().chain(text.as_bytes()) {
        key = (key ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
    }
    key
}

/// Takes `cost` from `work`, all of it where it holds less: whether it
/// held it.
pub fn spend(work: &mut usize, cost: usize) -> bool {
    match work.checked_sub(cost) {
        Some(left) => {
            *work = left;
            true
        }
        None => {
            *work = 0;
            false
        }
    }
}

/// The pictures a layout lays, by node, its background pictures by URL,
/// and the term their fitted copies are charged to.
pub struct Set {
    shown: BudgetVec<Shown>,
    sizes: Option<BudgetVec<(NodeId, NaturalSize)>>,
    backdrops: BudgetVec<Backdrop>,
    term: Budget,
    /// The overlap steps a layout's copies may take.
    work: u64,
}

impl Set {
    /// `shown`, ordered here by node; copies charged to `term` within
    /// `work` overlap steps.
    pub fn new(mut shown: BudgetVec<Shown>, term: &Budget, work: u64) -> Result<Self, BudgetError> {
        shown.sort_unstable_by_key(|shown| (shown.node.index(), shown.node.generation()));
        Ok(Self {
            shown,
            sizes: None,
            backdrops: BudgetVec::new(term)?,
            term: term.try_clone()?,
            work,
        })
    }

    /// Keep natural sizes in layout for nodes without resident pixels.
    pub fn with_sizes(mut self, mut sizes: BudgetVec<(NodeId, NaturalSize)>) -> Self {
        sizes.sort_unstable_by_key(|(n, _)| (n.index(), n.generation()));
        self.sizes = Some(sizes);
        self
    }

    /// With `backdrops`, ordered here by key.
    pub fn with_backdrops(mut self, mut backdrops: BudgetVec<Backdrop>) -> Self {
        backdrops.sort_unstable_by_key(|b| b.key);
        self.backdrops = backdrops;
        self
    }

    /// The index of the background picture a style names `url` in
    /// `sheet` by, if it has come: found by its key, each text of that
    /// key compared, the URL's bytes taken from `work` to hash it, with
    /// `URL_READ`, a unit for each entry of that key walked past, and its
    /// bytes again for each text compared. None once `work` is spent.
    pub fn find_backdrop(
        &self,
        sheet: Option<usize>,
        url: &str,
        work: &mut usize,
    ) -> Option<usize> {
        let sheet = match sheet {
            Some(at) => Some(u16::try_from(at).ok()?),
            None => None,
        };
        if !spend(work, url.len().saturating_add(URL_READ)) {
            return None;
        }
        let key = url_key(sheet, url);
        let from = self.backdrops.partition_point(|b| b.key < key);
        for (at, b) in self.backdrops.get(from..)?.iter().enumerate() {
            if b.key != key {
                return None;
            }
            if !spend(work, 1) {
                return None;
            }
            if b.sheet != sheet || b.url.as_str().len() != url.len() {
                continue;
            }
            if !spend(work, url.len()) {
                return None;
            }
            if b.url.as_str() == url {
                return Some(from + at);
            }
        }
        None
    }

    /// Background picture `at` (`find_backdrop`).
    pub fn backdrop(&self, at: usize) -> Option<&BudgetShared<Inline>> {
        self.backdrops.get(at).map(|b| &b.inline)
    }

    /// Whether it lays any background picture.
    pub fn has_backdrops(&self) -> bool {
        !self.backdrops.is_empty()
    }

    fn find(&self, node: NodeId) -> Option<&Shown> {
        let at = self
            .shown
            .binary_search_by_key(&(node.index(), node.generation()), |shown| {
                (shown.node.index(), shown.node.generation())
            })
            .ok()?;
        self.shown.get(at)
    }

    /// The picture laid for `node`, if it has come.
    pub fn get(&self, node: NodeId) -> Option<&BudgetShared<Inline>> {
        self.find(node).map(|shown| &shown.inline)
    }

    /// The intrinsic size `node`'s picture is laid at, at the density the
    /// set gives it (`Inline::intrinsic`), if it has come.
    pub fn intrinsic(&self, node: NodeId) -> Option<IntrinsicSize> {
        if let Some(shown) = self.find(node) {
            return Some(
                shown
                    .inline
                    .natural_size()
                    .at(f64::from(shown.density))
                    .intrinsic(),
            );
        }
        let sizes = self.sizes.as_ref()?;
        let at = sizes
            .binary_search_by_key(&(node.index(), node.generation()), |(n, _)| {
                (n.index(), n.generation())
            })
            .ok()?;
        sizes.get(at).map(|(_, size)| size.intrinsic())
    }

    pub fn term(&self) -> &Budget {
        &self.term
    }

    pub fn work(&self) -> u64 {
        self.work
    }
}
