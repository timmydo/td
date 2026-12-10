//! Page painting and layout share td-layout's CSS font adapter.
use td_css::ComputedStyle;
use td_draw::GlyphStyle;
use td_font::metrics::Reach;
use td_font::prose::{FontData, Metrics, Scale, Size, TextFamily};
use td_font::style::Style;
use td_layout::fonts as layout;
use td_layout::inline::{FontLine, FontMetrics};

pub use td_layout::fonts::{css, family, size};

/// What a computed style draws its text with: a prose family, a style
/// and a size in device pixels per em.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Font {
    pub family: TextFamily,
    pub style: Style,
    pub size: Size,
}

impl Font {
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
        }
    }
}
impl From<Font> for layout::Font {
    fn from(
        Font {
            family,
            style,
            size,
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

/// A page measures layout and paint with the same font cache.
pub struct Measure(layout::Measure<Metrics>);

impl core::ops::Deref for Measure {
    type Target = layout::Measure<Metrics>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl core::ops::DerefMut for Measure {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Measure {
    /// Measure shared font data with cache storage charged to `budget`.
    pub fn from_data(
        data: Option<&FontData>,
        scale: Scale,
        body: TextFamily,
        budget: &td_alloc::Budget,
    ) -> Self {
        Self(layout::Measure::from_data(data, scale, body, budget))
    }

    pub fn new(metrics: impl Into<Metrics>, body: TextFamily) -> Self {
        Self(layout::Measure::new(metrics.into(), body))
    }
    pub fn scale(&self) -> Scale {
        self.0.scale()
    }
    pub fn body(&self) -> TextFamily {
        self.0.body()
    }
    pub fn metrics(&mut self) -> &mut Metrics {
        self.0.metrics()
    }
    pub fn forget(&mut self) {
        self.0.forget()
    }
    pub fn font(&mut self, style: &ComputedStyle) -> Font {
        self.0.font(style).into()
    }
    pub fn advance_in(&mut self, font: Font, scalar: char) -> u32 {
        self.0.advance_in(font.into(), scalar)
    }
    pub fn reach(&self, font: Font) -> Reach {
        self.0.reach(font.into())
    }
}

impl FontMetrics for Measure {
    fn advance(&mut self, style: &ComputedStyle, scalar: char) -> u32 {
        self.0.advance(style, scalar)
    }
    fn line(&mut self, style: &ComputedStyle) -> FontLine {
        self.0.line(style)
    }
}
