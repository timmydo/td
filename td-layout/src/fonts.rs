//! CSS font selection and measurement for page layout.
use crate::inline::{FontLine, FontMetrics, UNIT};
use crate::viewport::Zoom;
use core::borrow::BorrowMut;
use td_css::values::{ComputedValue, Family, Property};
use td_css::ComputedStyle;
use td_font::metrics::Reach;
use td_font::prose::{FontData, Metrics, Scale, Size, TextFamily};
use td_font::style::Style;

/// Distinct styles a measure remembers the font of: a style is the
/// pool's, so its address names it for the length of one layout.
const REMEMBERED: usize = 16;

/// What a computed style draws its text with: a prose family, a style
/// and a size in device pixels per em.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Font {
    pub family: TextFamily,
    pub style: Style,
    pub size: Size,
}

/// The prose family a computed family list names by its first entry
/// td-web knows, else `body` (Sans, or Serif after `F8`).
pub fn family(style: &ComputedStyle, body: TextFamily) -> TextFamily {
    let Some(ComputedValue::FontFamily(list)) = style.get(Property::FontFamily) else {
        return body;
    };
    for entry in list.iter() {
        let known = match entry {
            Family::Generic(name) => generic(name),
            Family::Named(name) => named(name.as_str()),
        };
        if let Some(family) = known {
            return family;
        }
    }
    body
}

/// The prose family a generic family name is, if td draws it.
pub fn generic(name: &str) -> Option<TextFamily> {
    match name {
        "monospace" | "ui-monospace" => Some(TextFamily::Mono),
        "serif" | "ui-serif" => Some(TextFamily::Serif),
        "sans-serif" | "system-ui" | "ui-sans-serif" => Some(TextFamily::Sans),
        _ => None,
    }
}

/// The prose family a family name is, if td draws it itself: a
/// generic, `Noto Sans` or `Noto Serif`.
pub fn named(name: &str) -> Option<TextFamily> {
    if name.eq_ignore_ascii_case("noto sans") {
        Some(TextFamily::Sans)
    } else if name.eq_ignore_ascii_case("noto serif") {
        Some(TextFamily::Serif)
    } else {
        generic(name)
    }
}

/// `style`'s font at `scale`, its body text in `body`: bold from a weight
/// of 600, italic for italic and oblique, and its computed pixels times
/// the scale, rounded to a device pixel within the prose size bounds.
pub fn font(style: &ComputedStyle, body: TextFamily, scale: Scale) -> Font {
    font_at(style, body, scale, Zoom::NORMAL)
}

fn font_at(style: &ComputedStyle, body: TextFamily, scale: Scale, zoom: Zoom) -> Font {
    let bold =
        matches!(style.get(Property::FontWeight), Some(ComputedValue::Weight(w)) if *w >= 600);
    let italic = matches!(
        style.get(Property::FontStyle),
        Some(ComputedValue::Keyword("italic" | "oblique"))
    );
    let style_of = match (bold, italic) {
        (false, false) => Style::Regular,
        (true, false) => Style::Bold,
        (false, true) => Style::Italic,
        (true, true) => Style::BoldItalic,
    };
    Font {
        family: family(style, body),
        style: style_of,
        size: device_size(style.font_size() * zoom.density(scale.value() as i64)),
    }
}

/// CSS pixels times the scale, rounded, clamped to the prose size bounds.
pub fn size(pixels: f64, scale: Scale) -> Size {
    device_size(pixels * scale.value() as f64)
}

fn device_size(device: f64) -> Size {
    let rounded = if device.is_finite() && device > 0.0 {
        td_math::f64::round(device).min(u32::MAX as f64) as u32
    } else {
        0
    };
    Size::clamped(rounded)
}

/// CSS advances and line boxes in 1/64 px over the caller's prose metrics.
pub struct Measure<M = Metrics> {
    metrics: M,
    body: TextFamily,
    zoom: Zoom,
    /// Recently asked styles by address, and their fonts. Cleared by
    /// `forget` before each layout, which names other styles.
    remembered: [(usize, Option<(Scale, Font)>); REMEMBERED],
}

impl Measure {
    /// Measure shared font data with cache storage charged to `budget`.
    pub fn from_data(
        data: Option<&FontData>,
        scale: Scale,
        body: TextFamily,
        budget: &td_alloc::Budget,
    ) -> Self {
        Self::new(Metrics::from_data_in(data, scale, budget), body)
    }
}

impl<M: BorrowMut<Metrics>> Measure<M> {
    pub fn new(metrics: M, body: TextFamily) -> Self {
        Self {
            metrics,
            body,
            zoom: Zoom::NORMAL,
            remembered: [(0, None); REMEMBERED],
        }
    }

    pub fn scale(&self) -> Scale {
        self.metrics.borrow().scale()
    }

    pub fn set_zoom(&mut self, zoom: Zoom) {
        if self.zoom != zoom {
            self.forget();
            self.zoom = zoom;
        }
    }

    pub fn body(&self) -> TextFamily {
        self.body
    }

    pub fn metrics(&mut self) -> &mut M {
        &mut self.metrics
    }

    /// Forgets the styles remembered: a styled document dropped can leave
    /// another style at a remembered address.
    pub fn forget(&mut self) {
        self.remembered = [(0, None); REMEMBERED];
    }

    /// `style`'s font, remembered by its address.
    pub fn font(&mut self, style: &ComputedStyle) -> Font {
        let address = core::ptr::from_ref(style) as usize;
        let slot = (address >> 4) % REMEMBERED;
        let scale = self.scale();
        if let Some((at, Some((cached_scale, font)))) = self.remembered.get(slot) {
            if *at == address && *cached_scale == scale {
                return *font;
            }
        }
        let found = font_at(style, self.body, scale, self.zoom);
        if let Some(entry) = self.remembered.get_mut(slot) {
            *entry = (address, Some((scale, found)));
        }
        found
    }

    /// A scalar's advance in `font`, in 1/64 CSS px.
    pub fn advance_in(&mut self, font: Font, scalar: char) -> u32 {
        let device =
            self.metrics
                .borrow_mut()
                .advance_at(font.size, font.family, font.style, scalar);
        css_at(device, self.scale(), self.zoom)
    }

    /// How far ink of `font` reaches past its line box, in device pixels.
    pub fn reach(&self, font: Font) -> Reach {
        self.metrics.borrow().reach_at(font.size)
    }
}

/// The span down the page in CSS px the ink of glyphs of `style` on a
/// baseline at `baseline` can cover: drawn from td-font's `top_at` down its
/// line box at their size, which a tight `line-height` makes taller than
/// td-layout's, and passing that by its reach, a device pixel more each
/// way for the pen's rounding.
pub fn glyph_ink<M: BorrowMut<Metrics>>(
    measure: &mut Measure<M>,
    style: &ComputedStyle,
    baseline: f64,
    scale: f64,
) -> (f64, f64) {
    let font = measure.font(style);
    let reach = measure.reach(font);
    let line = measure.metrics.borrow().line_at(font.size);
    let above = f64::from(line.baseline) + f64::from(reach.above) + 1.0;
    let below = f64::from(line.height) - f64::from(line.baseline) + f64::from(reach.below) + 1.0;
    (baseline - above / scale, baseline + below / scale)
}

/// Device units of 1/64 px at `scale` as 1/64 CSS px, rounded.
pub fn css(device: u32, scale: Scale) -> u32 {
    css_at(device, scale, Zoom::NORMAL)
}

fn css_at(device: u32, scale: Scale, zoom: Zoom) -> u32 {
    let density = scale.value() as u64 * u64::from(zoom.percent());
    u32::try_from((u64::from(device) * 100 + density / 2) / density).unwrap_or(u32::MAX)
}

impl<M: BorrowMut<Metrics>> FontMetrics for Measure<M> {
    fn advance(&mut self, style: &ComputedStyle, scalar: char) -> u32 {
        let font = self.font(style);
        self.advance_in(font, scalar)
    }

    fn line(&mut self, style: &ComputedStyle) -> FontLine {
        let font = self.font(style);
        let line = self.metrics.borrow().line_at(font.size);
        let scale = self.metrics.borrow().scale();
        FontLine {
            height: css_at(line.height.saturating_mul(UNIT), scale, self.zoom),
            baseline: css_at(line.baseline.saturating_mul(UNIT), scale, self.zoom),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_css::selectors::Element;
    use td_css::{Origin, StyleSet};

    #[derive(Clone, Copy)]
    struct P;
    impl Element for P {
        fn tag_name(&self) -> &str {
            "p"
        }
        fn attribute(&self, _: &str) -> Option<&str> {
            None
        }
        fn parent(&self) -> Option<Self> {
            None
        }
        fn previous_sibling(&self) -> Option<Self> {
            None
        }
        fn next_sibling(&self) -> Option<Self> {
            None
        }
        fn first_child(&self) -> Option<Self> {
            None
        }
        fn has_text(&self) -> bool {
            true
        }
        fn is_link(&self) -> bool {
            false
        }
    }

    fn styled(css: &str) -> ComputedStyle {
        StyleSet::new(&[(Origin::Author, css)])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap()
    }

    #[test]
    fn a_family_list_names_the_first_family_td_web_knows() {
        let body = TextFamily::Serif;
        for (css, want) in [
            ("p{font-family:Georgia, serif}", TextFamily::Serif),
            ("p{font-family:'Fira Code', monospace}", TextFamily::Mono),
            ("p{font-family:ui-monospace}", TextFamily::Mono),
            ("p{font-family:system-ui, serif}", TextFamily::Sans),
            ("p{font-family:'Noto Sans'}", TextFamily::Sans),
            (
                "p{font-family:\"noto serif\", sans-serif}",
                TextFamily::Serif,
            ),
            ("p{font-family:\"td-body\"}", body),
            ("p{font-family:Helvetica, Arial}", body),
        ] {
            assert_eq!(family(&styled(css), body), want, "{css}");
        }
    }

    #[test]
    fn weight_style_and_size_choose_the_font() {
        let scale = Scale::new(2).unwrap();
        let font = font(
            &styled("p{font-weight:700;font-style:oblique;font-size:20.3px}"),
            TextFamily::Sans,
            scale,
        );
        assert_eq!(font.style, Style::BoldItalic);
        assert_eq!(font.size, Size::new(41).unwrap());
        let light = super::font(
            &styled("p{font-weight:599;font-size:1px}"),
            TextFamily::Sans,
            scale,
        );
        assert_eq!(light.style, Style::Regular);
        assert_eq!(light.size, Size::new(6).unwrap(), "clamped");
        let tie = 8.25_f64;
        assert_eq!(size(tie.next_down(), scale), Size::new(16).unwrap());
        assert_eq!(size(tie, scale), Size::new(17).unwrap());
        assert_eq!(size(1000.0, scale), Size::new(192).unwrap());
        assert_eq!(size(f64::NAN, scale), Size::new(6).unwrap());
    }

    #[test]
    fn a_style_remembered_at_another_scale_is_sized_again() {
        let budget = td_alloc::Budget::new(td_alloc::Budget::metadata_bytes()).unwrap();
        let first = Scale::default();
        let second = Scale::new(2).unwrap();
        let style = styled("p{font-size:16px}");
        let mut measure = Measure::from_data(None, first, TextFamily::Sans, &budget);
        assert_eq!(measure.font(&style).size, Size::new(16).unwrap());
        *measure.metrics() = Metrics::from_data_in(None, second, &budget);
        assert_eq!(measure.font(&style).size, Size::new(32).unwrap());
    }

    #[test]
    fn css_rounds_the_full_device_range() {
        assert_eq!(css(u32::MAX, Scale::default()), u32::MAX);
        assert_eq!(css(u32::MAX, Scale::new(2).unwrap()), 1 << 31);
        assert_eq!(css(u32::MAX, Scale::new(4).unwrap()), 1 << 30);
    }

    #[test]
    fn on_the_cell_every_scalar_is_a_cell_in_css_pixels_at_every_scale() {
        for scale in 1..=4 {
            let scale = Scale::new(scale).unwrap();
            let budget = td_alloc::Budget::new(td_alloc::Budget::metadata_bytes()).unwrap();
            let mut measure = Measure::from_data(None, scale, TextFamily::Sans, &budget);
            let style = styled("p{font-size:40px}");
            assert_eq!(measure.advance(&style, 'x'), 8 * UNIT);
            assert_eq!(
                measure.line(&style),
                FontLine {
                    height: 16 * UNIT,
                    baseline: 14 * UNIT
                }
            );
        }
    }
}
