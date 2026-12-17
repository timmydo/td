//! Page painting and layout share td-layout's CSS font adapter; this
//! wrapper of it chooses a page's own font for each scalar
//! (td-web/DESIGN.md, "Web fonts").
use td_alloc::BudgetShared;
use td_css::ComputedStyle;
use td_draw::GlyphStyle;
use td_font::metrics::Reach;
use td_font::prose::{FontData, Metrics, PageFaces, Scale, Size, TextFamily};
use td_font::style::Style;
use td_layout::fonts as layout;
use td_layout::inline::{FontLine, FontMetrics};

use crate::faces::{Chain, Coverage, PageFonts};

pub use td_layout::fonts::{css, family, size};
pub(crate) use td_layout::fonts::{generic, named};

/// Distinct styles a measure remembers the page fonts' chain of: a
/// style is the pool's, so its address names it for one layout.
const REMEMBERED: usize = 16;

/// What a computed style draws its text with: a prose family, a style
/// and a size in device pixels per em, and the page's own fonts its
/// family list names.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Font {
    pub family: TextFamily,
    pub style: Style,
    pub size: Size,
    /// The page's own fonts its family list names, tried first for each
    /// scalar (td-web/DESIGN.md, "Web fonts"); empty without them.
    pub chain: Chain,
}

impl Font {
    /// This font, drawing from `family`: a scalar's page font, say.
    pub fn in_family(self, family: TextFamily) -> Self {
        Self { family, ..self }
    }

    /// A glyph style drawing `ink` on `ground` in this font.
    pub fn glyph(self, ink: u32, ground: u32) -> GlyphStyle {
        let base = GlyphStyle::medium(ink, ground)
            .with_family(self.family)
            .with_size(self.size);
        GlyphStyle {
            font_style: self.style,
            ..base
        }
    }
}

impl From<layout::Font> for Font {
    fn from(
        layout::Font {
            family,
            style,
            size,
        }: layout::Font,
    ) -> Self {
        Self {
            family,
            style,
            size,
            chain: Chain::default(),
        }
    }
}

impl From<Font> for layout::Font {
    fn from(
        Font {
            family,
            style,
            size,
            ..
        }: Font,
    ) -> Self {
        Self {
            family,
            style,
            size,
        }
    }
}

pub fn font(style: &ComputedStyle, body: TextFamily, scale: Scale) -> Font {
    layout::font(style, body, scale).into()
}

/// td-layout's CSS font adapter over td-font's metrics, which a page's
/// layout and paint share, measuring each scalar in the page's own font
/// that has it. It lends td-layout itself as `FontMetrics`, and the
/// measure it wraps only for `glyph_ink`, whose reach takes in the
/// page's fonts, so layout, ink bounds, replay and hit-testing all make
/// the same choice.
pub struct Measure {
    inner: layout::Measure<Metrics>,
    /// Recently asked styles by address, and their page fonts' chain.
    /// Cleared with the adapter's styles and when the fonts change.
    chains: [(usize, Option<Chain>); REMEMBERED],
    /// The page's own fonts it measures with, as `set_fonts` gave them.
    fonts: Option<BudgetShared<PageFonts>>,
    /// What the fonts map, for measuring, a paint's replay among it.
    coverage: Coverage,
    /// The same, lent to a paint's resolvers, which choose while the
    /// replay holds the measure: two, so neither forgets for the other.
    lent: Coverage,
}

impl Measure {
    /// Measure shared font data with cache storage charged to `budget`.
    pub fn from_data(
        data: Option<&FontData>,
        scale: Scale,
        body: TextFamily,
        budget: &td_alloc::Budget,
    ) -> Self {
        Self::wrapping(layout::Measure::from_data(data, scale, body, budget))
    }

    pub fn new(metrics: impl Into<Metrics>, body: TextFamily) -> Self {
        Self::wrapping(layout::Measure::new(metrics.into(), body))
    }

    fn wrapping(inner: layout::Measure<Metrics>) -> Self {
        Self {
            inner,
            chains: [(0, None); REMEMBERED],
            fonts: None,
            coverage: Coverage::default(),
            lent: Coverage::default(),
        }
    }

    /// Measures with a page's own fonts from now on, or none, in place of
    /// those given before: td-font's metrics take their faces, and the
    /// fonts and scalars remembered are forgotten.
    pub fn set_fonts(&mut self, fonts: Option<BudgetShared<PageFonts>>) {
        let metrics = self.inner.metrics();
        match &fonts {
            Some(fonts) => metrics.set_page(fonts.faces()),
            None => metrics.set_page(&PageFaces::default()),
        }
        let coverage = || {
            fonts
                .as_ref()
                .map_or_else(Coverage::default, |fonts| Coverage::of(fonts))
        };
        self.coverage = coverage();
        self.lent = coverage();
        self.fonts = fonts;
        self.forget();
    }

    /// The page's own fonts it measures with.
    pub fn fonts(&self) -> Option<&BudgetShared<PageFonts>> {
        self.fonts.as_ref()
    }

    /// Measures with the fonts `laid` was measured with, unless it does:
    /// what paints, replays or places over a layout asks this first, so
    /// its advances are the layout's. A paint does so itself; `text` and
    /// `view` take any `FontMetrics`, so their caller does before lending
    /// this measure. A share of them refused (a count past its bound)
    /// measures with none.
    pub fn follow(&mut self, laid: &crate::page::Laid) {
        self.set_zoom(laid.want.zoom);
        let same = match (&self.fonts, laid.fonts()) {
            (Some(mine), Some(its)) => BudgetShared::ptr_eq(mine, its),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.set_fonts(laid.fonts().and_then(|fonts| fonts.try_clone().ok()));
        }
    }

    /// The family `font` draws `scalar` in: its page font, else its own.
    pub fn family_of(&mut self, font: Font, scalar: char) -> TextFamily {
        match &self.fonts {
            Some(fonts) if !font.chain.is_empty() => {
                fonts.family(font.chain, font.family, scalar, &mut self.coverage)
            }
            _ => font.family,
        }
    }

    /// What draws each scalar of `font` for a paint, which cannot hold
    /// the measure while td-layout replays advances through it: its own
    /// share of the page's fonts and, lent, the measure's second
    /// coverage, the same choice `family_of` makes. The replay keeps the
    /// first. `give_back` returns the one lent, so what it learned is
    /// kept for the next paint; a resolver asked while another is out
    /// remembers nothing.
    pub fn resolver(&mut self, font: Font) -> Resolver {
        let fonts = self
            .fonts
            .as_ref()
            .filter(|_| !font.chain.is_empty())
            .and_then(|fonts| fonts.try_clone().ok());
        let coverage = match fonts {
            Some(_) => core::mem::take(&mut self.lent),
            None => Coverage::default(),
        };
        Resolver {
            fonts,
            font,
            coverage,
        }
    }

    /// The coverage `resolver` lent, back: unless the fonts changed
    /// meanwhile, which forgot what it learned, or it has no places (a
    /// resolver asked while another was out) and the measure's does.
    pub fn give_back(&mut self, resolver: Resolver) {
        let Resolver {
            fonts, coverage, ..
        } = resolver;
        let same = match (&fonts, &self.fonts) {
            (Some(lent), Some(mine)) => BudgetShared::ptr_eq(lent, mine),
            _ => false,
        };
        if same && (coverage.has_places() || !self.lent.has_places()) {
            self.lent = coverage;
        }
    }

    /// Whether both of the measure's coverages remember whether page
    /// font `place` has `scalar`. In tests.
    #[cfg(test)]
    pub(crate) fn remembers(&self, place: u8, scalar: char) -> bool {
        self.coverage.remembers(place, scalar) && self.lent.remembers(place, scalar)
    }

    pub(crate) fn set_zoom(&mut self, zoom: td_layout::viewport::Zoom) {
        self.inner.set_zoom(zoom);
    }

    pub fn scale(&self) -> Scale {
        self.inner.scale()
    }
    pub fn body(&self) -> TextFamily {
        self.inner.body()
    }
    pub fn metrics(&mut self) -> &mut Metrics {
        self.inner.metrics()
    }

    /// Forgets the styles remembered: a styled document dropped can leave
    /// another style at a remembered address.
    pub fn forget(&mut self) {
        self.inner.forget();
        self.chains = [(0, None); REMEMBERED];
    }

    /// `style`'s font, its page fonts' chain remembered by its address.
    pub fn font(&mut self, style: &ComputedStyle) -> Font {
        let mut found: Font = self.inner.font(style).into();
        let Some(fonts) = &self.fonts else {
            return found;
        };
        let address = core::ptr::from_ref(style) as usize;
        let slot = (address >> 4) % REMEMBERED;
        found.chain = match self.chains.get(slot) {
            Some((at, Some(chain))) if *at == address => *chain,
            _ => {
                let chain = fonts.chain(style);
                if let Some(entry) = self.chains.get_mut(slot) {
                    *entry = (address, Some(chain));
                }
                chain
            }
        };
        found
    }

    /// A scalar's advance in `font`, in 1/64 CSS px: in its page font
    /// where it has one (`family_of`).
    pub fn advance_in(&mut self, font: Font, scalar: char) -> u32 {
        let family = self.family_of(font, scalar);
        self.inner.advance_in(font.in_family(family).into(), scalar)
    }

    /// How far ink of `font` reaches past its line box, in device pixels,
    /// the page's own fonts' among it.
    pub fn reach(&self, font: Font) -> Reach {
        self.inner.reach(font.into())
    }

    /// The span down the page in CSS px the ink of glyphs of `style` on a
    /// baseline at `baseline` can cover (td-layout's `glyph_ink`): its
    /// reach takes in the page's own fonts, which `set_fonts` gave the
    /// metrics.
    pub fn glyph_ink(&mut self, style: &ComputedStyle, baseline: f64, scale: f64) -> (f64, f64) {
        layout::glyph_ink(&mut self.inner, style, baseline, scale)
    }
}

/// A font's scalars' families for one paint (`Measure::resolver`).
pub struct Resolver {
    fonts: Option<BudgetShared<PageFonts>>,
    font: Font,
    coverage: Coverage,
}

impl Resolver {
    /// The font `scalar` is drawn in.
    pub fn font(&mut self, scalar: char) -> Font {
        match &self.fonts {
            Some(fonts) => self.font.in_family(fonts.family(
                self.font.chain,
                self.font.family,
                scalar,
                &mut self.coverage,
            )),
            None => self.font,
        }
    }
}

impl FontMetrics for Measure {
    fn advance(&mut self, style: &ComputedStyle, scalar: char) -> u32 {
        let font = self.font(style);
        self.advance_in(font, scalar)
    }
    fn line(&mut self, style: &ComputedStyle) -> FontLine {
        self.inner.line(style)
    }
}
