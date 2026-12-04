//! A page's inline pictures as its layouts lay them (td-web/DESIGN.md
//! §10, "Subresources"): each decoded picture, the copies
//! fitted to the boxes it is laid in, and the set a layout lays, by node.
//! Where the pictures come from, and on what thread, is the caller's.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::memory::Resident;
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetVec};
use td_html::document::NodeId;
use td_layout::block::IntrinsicSize;
use td_ui::picture::Fitted;

/// The most `img` elements a page lays a picture for.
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

/// What an `Inline` that is a clear pixel is (`Inline::with_blank`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Blank {
    /// Measured only: an inline drawing not yet painted at the box it is
    /// laid in, its box of no area, or its painting refused; painted
    /// there next.
    Measured,
    /// Empty at any box: an image of a zero natural side, which draws
    /// nothing whatever box it is laid in; never painted again.
    Empty,
}

/// The larger side of a ratio as an `Inline` keeps it.
const RATIO_SIDE: f64 = (1u32 << 24) as f64;

/// What a painted drawing's `Inline` keeps of its natural size in CSS
/// px: each side in 1/64 CSS px, rounded and saturated (not a number is
/// 0); or, `ratio_only`, its ratio, the larger side `RATIO_SIDE`, each at
/// least 1 so a thin one keeps a ratio, none (0, 0) unless both are
/// positive and finite.
fn kept(natural: (f64, f64), ratio_only: bool) -> (u32, u32) {
    let (width, height) = natural;
    if !ratio_only {
        // `as` saturates, and takes NaN to 0.
        let sixty_fourths = |n: f64| (n * 64.0).round() as u32;
        return (sixty_fourths(width), sixty_fourths(height));
    }
    let most = width.max(height);
    if width > 0.0 && height > 0.0 && most.is_finite() {
        let side = |n: f64| ((n / most * RATIO_SIDE).round() as u32).max(1);
        (side(width), side(height))
    } else {
        (0, 0)
    }
}

/// The box a drawing of natural size `natural`, its ratio alone when
/// `ratio_only`, laid inline in `object` with one side zero and the
/// other positive, is laid in once it comes, as `Inline` keeps its ratio
/// and a layout lays a box sized on one side by it (td-layout's
/// `by_ratio`): the box, its zero side given by that ratio. None for a
/// box with no zero side, or none positive, or a drawing with no ratio.
/// A zero side the page set, `height: 0`, is taken for one it left auto.
pub fn by_ratio(natural: (f64, f64), ratio_only: bool, object: (f64, f64)) -> Option<(f64, f64)> {
    let ratio = td_layout::block::ratio_of(kept(natural, ratio_only))?;
    match object {
        (width, height) if width > 0.0 && height == 0.0 => {
            Some((width, td_layout::block::by_ratio(width, ratio, true)))
        }
        (width, height) if width == 0.0 && height > 0.0 => {
            Some((td_layout::block::by_ratio(height, ratio, false), height))
        }
        _ => None,
    }
}

impl Inline {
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
            natural: kept(natural, false),
            kind: Natural::Painted,
            ..Self::new(picture, (0, 0), witness)
        }
    }

    /// `picture`, painted from a drawing with a natural ratio, `ratio`'s
    /// width to its height, and no natural width or height: a layout lays
    /// it by the ratio alone, filling the width it has (td-layout's ratio
    /// alone), whatever pixels it was painted in and its density. Kept to
    /// one part in `RATIO_SIDE`; one not positive and finite is no ratio,
    /// laid as a picture of no natural size is.
    pub fn ratio(picture: Resident<Fitted>, ratio: (f64, f64), witness: Option<Witness>) -> Self {
        Self {
            natural: kept(ratio, true),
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
        self.intrinsic_at(self.density)
    }

    /// `intrinsic` at `density` rather than its own.
    fn intrinsic_at(&self, density: f32) -> IntrinsicSize {
        let (width, height) = self.natural;
        if self.kind == Natural::Ratio {
            return IntrinsicSize {
                width: None,
                height: None,
                ratio: (width > 0 && height > 0).then_some((width, height)),
            };
        }
        let density = f64::from(density);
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
        let sixty_fourths = |n: u32| (f64::from(n) * 64.0 / density).round() as u32;
        IntrinsicSize {
            ratio: (density.is_finite() && width > 0 && height > 0).then_some((width, height)),
            ..IntrinsicSize::picture(sixty_fourths(width), sixty_fourths(height))
        }
    }

    pub fn picture(&self) -> &Fitted {
        &self.picture
    }

    pub fn opaque(&self) -> bool {
        self.opaque
    }

    /// Its natural size as stored: its pixels, a decoded picture's; a
    /// painted one's in 1/64 CSS px (`Inline::painted`); or a painted
    /// one's ratio alone, its larger side `RATIO_SIDE` (`Inline::ratio`).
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
    assert!(std::mem::size_of::<Shown>() == std::mem::size_of::<(usize, BudgetShared<Inline>)>());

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

/// The pictures a layout lays, by node, and the term their fitted copies
/// are charged to.
pub struct Set {
    shown: BudgetVec<Shown>,
    term: Budget,
    /// The overlap steps a layout's copies may take.
    work: u64,
}

impl Set {
    /// `shown`, ordered here by node; copies charged to `term` within
    /// `work` overlap steps.
    pub fn new(mut shown: BudgetVec<Shown>, term: &Budget, work: u64) -> Result<Self, BudgetError> {
        shown.sort_unstable_by_key(|shown| shown.node.index());
        Ok(Self {
            shown,
            term: term.try_clone()?,
            work,
        })
    }

    fn find(&self, node: NodeId) -> Option<&Shown> {
        let at = self
            .shown
            .binary_search_by_key(&node.index(), |shown| shown.node.index())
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
        self.find(node)
            .map(|shown| shown.inline.intrinsic_at(shown.density))
    }

    pub fn term(&self) -> &Budget {
        &self.term
    }

    pub fn work(&self) -> u64 {
        self.work
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;

    /// A set laying an opaque 3x2 picture for `node`, its copies charged
    /// to `term`.
    pub(crate) fn set_of(node: NodeId, term: &Budget) -> Set {
        let bgra = [1, 2, 3, 255].repeat(6);
        let charge = term.charge(bgra.len()).unwrap();
        let capacity = bgra.capacity();
        let fitted = Fitted {
            width: 3,
            height: 2,
            bgra,
        };
        let inline = Inline::new(
            Resident::new(fitted, charge, capacity).unwrap(),
            (3, 2),
            None,
        );
        assert!(inline.opaque());
        let mut shown = BudgetVec::new(term).unwrap();
        shown
            .try_push(Shown::new(node, BudgetShared::new(term, inline).unwrap()))
            .unwrap();
        Set::new(shown, term, 32 << 20).unwrap()
    }

    /// A set is ordered as it is made, so each picture is found by its
    /// node however the caller gave them.
    #[test]
    fn a_set_finds_each_picture_given_out_of_order() {
        let term = Budget::new(1 << 20).unwrap();
        let inline = |shade: u8| {
            let bgra = [shade, shade, shade, 255].to_vec();
            let charge = term.charge(4).unwrap();
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra,
            };
            BudgetShared::new(
                &term,
                Inline::new(Resident::new(fitted, charge, 4).unwrap(), (1, 1), None),
            )
            .unwrap()
        };
        let page = Budget::new(64 << 20).unwrap();
        let markup = "<img src=a><p>x<img src=b><p>y<img src=c><img>";
        let tree = crate::tree::Tree::parse(markup, crate::tree::Source::Markup, &page).unwrap();
        let nodes = tree.pictures();
        assert_eq!(nodes.len(), 3);
        let mut shown = BudgetVec::new(&term).unwrap();
        for (at, shade) in [(2, 90), (0, 20), (1, 50)] {
            shown
                .try_push(Shown::new(nodes[at], inline(shade)))
                .unwrap();
        }
        let set = Set::new(shown, &term, 0).unwrap();
        for (at, shade) in [(0, 20), (1, 50), (2, 90)] {
            let found = set.get(nodes[at]).unwrap();
            assert_eq!(found.picture().bgra[0], shade);
        }
        // A node with no picture laid: the document's own.
        let (bare, _) = tree.document().nodes().next().unwrap();
        assert!(set.get(bare).is_none());
    }

    #[test]
    fn fit_admits_and_releases_both_buffers_through_its_term() {
        let backing = Budget::with_reservation_limit(4096, usize::MAX).unwrap();
        let image = Fitted {
            width: 2,
            height: 2,
            bgra: vec![255; 16],
        };
        let inline = Inline::new(
            Resident::new(image, backing.charge(16).unwrap(), 16).unwrap(),
            (2, 2),
            None,
        );
        for attempts in 0..=2 {
            let term = Budget::with_reservation_limit(4096, attempts).unwrap();
            let mut work = u64::MAX;
            td_alloc::with_reservation_limit(0, || {
                let fit = inline.fit(3, 3, &term, &mut work, &AtomicBool::new(false));
                assert_eq!(fit.is_some(), attempts == 2);
            });
            assert_eq!(term.used(), Budget::metadata_bytes());
        }
    }

    /// A witness is told what dropped: the picture and each copy fitted
    /// from it; none is told without one.
    #[test]
    fn a_witness_is_told_each_drop() {
        let term = Budget::new(1 << 20).unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        let witness: Witness = Box::leak(Box::new(move |what| {
            let _ = tell.send(what);
        }));
        let bgra = [9, 9, 9, 255].repeat(4);
        let fitted = Fitted {
            width: 2,
            height: 2,
            bgra,
        };
        let charge = term.charge(16).unwrap();
        let inline = Inline::new(
            Resident::new(fitted, charge, 16).unwrap(),
            (2, 2),
            Some(witness),
        );
        let mut work = u64::MAX;
        let copy = inline
            .fit(4, 4, &term, &mut work, &AtomicBool::new(false))
            .unwrap();
        drop(inline);
        assert_eq!(told.try_recv(), Ok("inline"));
        drop(copy);
        assert_eq!(told.try_recv(), Ok("fit"));
        assert!(told.try_recv().is_err());
        drop(Witnessed::none("page"));
    }

    /// A painted picture may keep the body it was painted from, shared,
    /// charged where it is kept and let go with the last holder; a
    /// decoded one is not painted; each keeps its density.
    #[test]
    fn a_painted_picture_keeps_its_body() {
        let term = Budget::new(1 << 20).unwrap();
        let pixel = || {
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra: [9, 9, 9, 255].to_vec(),
            };
            Resident::new(fitted, term.charge(4).unwrap(), 4).unwrap()
        };
        let decoded = Inline::new(pixel(), (1, 1), None);
        assert!(!decoded.is_painted());
        assert!(decoded.source().is_none());
        assert_eq!(decoded.density(), 1.0);
        let bodies = Budget::new(4096).unwrap();
        let empty = bodies.used();
        let mut body = BudgetVec::new(&bodies).unwrap();
        body.try_extend_from_slice(b"<svg/>").unwrap();
        let body = BudgetShared::new(&bodies, body).unwrap();
        let kept = bodies.used();
        let painted = Inline::painted(pixel(), (2.0, 1.0), None)
            .with_density(2.0)
            .with_source(body.try_clone().unwrap());
        assert!(painted.is_painted());
        assert!(Inline::ratio(pixel(), (2.0, 1.0), None).is_painted());
        assert_eq!(painted.density(), 2.0);
        assert_eq!(painted.source().unwrap().as_slice(), b"<svg/>");
        drop(body);
        assert_eq!(bodies.used(), kept);
        drop(painted);
        assert_eq!(bodies.used(), empty);
    }

    /// A picture's intrinsic size is its pixels over its density, in
    /// 1/64 CSS px, its ratio its pixels'; at 1, `picture_px`'s.
    #[test]
    fn a_pictures_intrinsic_size_is_its_pixels_over_its_density() {
        let term = Budget::new(1 << 20).unwrap();
        let inline = |natural: (usize, usize), density: f64| {
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra: [9, 9, 9, 255].to_vec(),
            };
            let charge = term.charge(4).unwrap();
            Inline::new(Resident::new(fitted, charge, 4).unwrap(), natural, None)
                .with_density(density)
        };
        let picture = |w, h, ratio| IntrinsicSize {
            ratio: Some(ratio),
            ..IntrinsicSize::picture(w, h)
        };
        for (natural, density, want) in [
            ((400, 300), 1.0, IntrinsicSize::picture_px(400, 300)),
            ((400, 300), 2.0, picture(200 * 64, 150 * 64, (400, 300))),
            ((400, 300), 1.25, picture(320 * 64, 240 * 64, (400, 300))),
            ((400, 300), 400.0 / 322.4, picture(20634, 15475, (400, 300))),
            (
                (400, 300),
                f64::INFINITY,
                IntrinsicSize {
                    ratio: None,
                    ..IntrinsicSize::picture(0, 0)
                },
            ),
            ((400, 300), 0.0, IntrinsicSize::picture_px(400, 300)),
            ((400, 300), f64::NAN, IntrinsicSize::picture_px(400, 300)),
            ((usize::MAX, 1), 0.5, picture(u32::MAX, 128, (u32::MAX, 1))),
        ] {
            let got = inline(natural, density).intrinsic();
            assert_eq!(
                (got.width, got.height, got.ratio),
                (want.width, want.height, want.ratio),
                "{natural:?} at {density}"
            );
        }
        // Its own size, as stored, whatever its density: what is fitted.
        assert_eq!(inline((400, 300), 2.0).natural(), (400, 300));
        // A set lays it at its own density, or at the one it is given.
        let page = Budget::new(64 << 20).unwrap();
        let tree =
            crate::tree::Tree::parse("<img src=a>", crate::tree::Source::Markup, &page).unwrap();
        let node = tree.pictures()[0];
        let set = |at: Option<f64>| {
            let shared = BudgetShared::new(&term, inline((400, 300), 2.0)).unwrap();
            let shown = Shown::new(node, shared);
            let shown = match at {
                Some(density) => shown.at(density),
                None => shown,
            };
            let mut all = BudgetVec::new(&term).unwrap();
            all.try_push(shown).unwrap();
            Set::new(all, &term, 0).unwrap()
        };
        let own = set(None).intrinsic(node).unwrap();
        assert_eq!((own.width, own.height), (Some(200 * 64), Some(150 * 64)));
        let given = set(Some(4.0)).intrinsic(node).unwrap();
        assert_eq!((given.width, given.height), (Some(100 * 64), Some(75 * 64)));
        // A painted one is laid at its natural size over its density,
        // fractions kept to 1/64, whatever its pixels (one here).
        let painted = |natural: (f64, f64), density: f64| {
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra: [9, 9, 9, 255].to_vec(),
            };
            let charge = term.charge(4).unwrap();
            Inline::painted(Resident::new(fitted, charge, 4).unwrap(), natural, None)
                .with_density(density)
        };
        let laid = |natural: (f64, f64), density: f64| {
            let got = painted(natural, density).intrinsic();
            (got.width, got.height, got.ratio)
        };
        let sized = |w: u32, h: u32| (Some(w), Some(h), Some((w, h)));
        assert_eq!(laid((7.5, 12.0), 1.0), sized(480, 768));
        assert_eq!(laid((1.5, 100.0), 1.0), sized(96, 6400));
        assert_eq!(laid((0.4, 40.0), 1.0), sized(26, 2560));
        assert_eq!(laid((7.5, 12.0), 0.0), sized(480, 768));
        let (w, h, ratio) = laid((7.5, 12.0), 2.0);
        assert_eq!((w, h, ratio), (Some(240), Some(384), Some((480, 768))));
        // A zero side, or one too small to keep, lays it 0 with no ratio.
        for natural in [(0.0, 40.0), (40.0, 0.0), (1e-40, 5e8), (f64::NAN, 4.0)] {
            let (w, h, ratio) = laid(natural, 1.0);
            assert_eq!(ratio, None, "{natural:?}");
            assert!(w == Some(0) || h == Some(0), "{natural:?}");
        }
        // One past a layout's sizes saturates.
        let (w, _, _) = laid((2.5e57, 5e8), 1.0);
        assert_eq!(w, Some(u32::MAX));
        let shared = BudgetShared::new(&term, painted((10.0, 6.0), 1.0)).unwrap();
        let mut all = BudgetVec::new(&term).unwrap();
        all.try_push(Shown::new(node, shared).at(4.0)).unwrap();
        let given = Set::new(all, &term, 0).unwrap().intrinsic(node).unwrap();
        assert_eq!((given.width, given.height), (Some(160), Some(96)));
        // A ratio alone is laid by it at any density, kept to one part in
        // 2^24, a thin one still a ratio; none that is not one.
        let ratio = |ratio: (f64, f64), density: f64| {
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra: [9, 9, 9, 255].to_vec(),
            };
            let charge = term.charge(4).unwrap();
            let inline = Inline::ratio(Resident::new(fitted, charge, 4).unwrap(), ratio, None)
                .with_density(density);
            let got = inline.intrinsic();
            (got.width, got.height, got.ratio)
        };
        let side = 1 << 24;
        assert_eq!(ratio((4.0, 1.0), 1.0), (None, None, Some((side, side / 4))));
        assert_eq!(ratio((1.0, 4.0), 2.0), (None, None, Some((side / 4, side))));
        assert_eq!(ratio((1e-9, 1.0), 1.0), (None, None, Some((1, side))));
        for none in [
            (0.0, 1.0),
            (1.0, 0.0),
            (1.0, f64::NAN),
            (f64::INFINITY, 1.0),
            (-1.0, -2.0),
        ] {
            assert_eq!(ratio(none, 1.0), (None, None, None), "{none:?}");
        }
        // No larger than it was without a density, but for the box it
        // was painted for and its serial: 8 bytes each, a KiB each at
        // `MAX_PICTURES`. A `u32` serial would save nothing: the fields
        // beside it leave less than 4 bytes of padding.
        assert!(std::mem::size_of::<Inline>() <= 128);
    }
}
