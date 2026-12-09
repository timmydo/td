//! Shared style bytes for proportional prose and its monospace fallback.
use crate::family::Family;
use crate::sfnt::{Cell, Error, Font};
use crate::style::Style;
use td_std::sync::Arc;

/// Which faces a glyph is drawn from. `Cell` is the grid every widget
/// lays text out on; the others are prose (`prose`): drawn from the pen
/// at the glyph's `x` with the prose line's baseline below its `y`, at the
/// glyph's `prose::Size`, and clipped only by the draw's clip. A raster
/// without the prose faces draws a prose glyph as a `Cell` one.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum TextFamily {
    #[default]
    Cell,
    Sans,
    Serif,
    /// The monospace face's outlines on a prose line, for code in prose.
    Mono,
}

/// The prose size in pixels per em at scale one; the device size is the
/// scale times it.
pub const SIZE: u16 = 16;
/// The least prose size a glyph may name, in device pixels per em: the
/// outline face's least, at which a Latin x-height is three pixels.
pub const MIN_SIZE: u16 = 6;
/// The greatest prose size a glyph may name, in device pixels per em: a
/// 64-pixel heading at scale three, 96 at two. An atlas page holds 44 to
/// 58 Latin glyphs of Noto at it.
pub const MAX_SIZE: u16 = 192;
/// The largest scale `Scale` admits, at which `Faces::new` checks a face
/// still sizes.
pub const MAX_SCALE: u8 = 4;

/// The optional bold, italic and bold italic files in order.
pub type OtherStyles = [Option<Arc<[u8]>>; 3];

/// One family's style bytes: the regular, then bold, italic and bold
/// italic as it has them.
#[derive(Clone, Debug)]
pub struct Styles {
    regular: Arc<[u8]>,
    others: OtherStyles,
}

impl Styles {
    /// Every style parsed, and the face sized at the least and greatest
    /// prose sizes and the prose size at the least and greatest scales, so
    /// a face that exists sizes at every size a glyph may name.
    fn checked(regular: Arc<[u8]>, others: OtherStyles) -> Result<Self, (Style, Error)> {
        let styles = Self { regular, others };
        for style in [
            Style::Regular,
            Style::Bold,
            Style::Italic,
            Style::BoldItalic,
        ] {
            if let Some(bytes) = styles.family().bytes(style) {
                Font::parse(bytes).map_err(|why| (style, why))?;
            }
        }
        for pixels in [SIZE, SIZE * u16::from(MAX_SCALE), MIN_SIZE, MAX_SIZE] {
            Cell::sized(&styles.regular, f32::from(pixels)).map_err(|why| (Style::Regular, why))?;
        }
        Ok(styles)
    }

    pub fn family(&self) -> Family<'_> {
        let [bold, italic, bold_italic] = &self.others;
        Family {
            regular: &self.regular,
            bold: bold.as_deref(),
            italic: italic.as_deref(),
            bold_italic: bold_italic.as_deref(),
        }
    }

    /// Shared regular, bold, italic and bold italic file handles.
    pub fn styles(&self) -> (&Arc<[u8]>, &OtherStyles) {
        (&self.regular, &self.others)
    }

    /// Validate all four styles in order, reporting the family on failure.
    pub fn complete(
        family: TextFamily,
        [regular, bold, italic, bold_italic]: [Arc<[u8]>; 4],
    ) -> Result<Self, Refused> {
        Self::checked(regular, [Some(bold), Some(italic), Some(bold_italic)]).map_err(
            |(style, error)| Refused {
                family,
                style,
                error,
            },
        )
    }
}

/// Validated font bytes shared by measurement and raster faces.
#[derive(Clone, Debug)]
pub struct FontData {
    sans: Styles,
    serif: Styles,
    mono: Option<Styles>,
}

/// A family's style `Faces::new` refused, and why.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Refused {
    pub family: TextFamily,
    pub style: Style,
    pub error: Error,
}

impl core::fmt::Display for Refused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?} {:?}: {}", self.family, self.style, self.error)
    }
}

impl core::error::Error for Refused {}

pub type StyleBytes = (Arc<[u8]>, OtherStyles);

impl FontData {
    /// Validate Sans and Serif in regular, bold, italic and bold italic order.
    pub fn new(sans: [Arc<[u8]>; 4], serif: [Arc<[u8]>; 4]) -> Result<Self, Refused> {
        Ok(Self::from_families(
            Styles::complete(TextFamily::Sans, sans)?,
            Styles::complete(TextFamily::Serif, serif)?,
        ))
    }

    pub fn from_families(sans: Styles, serif: Styles) -> Self {
        Self {
            sans,
            serif,
            mono: None,
        }
    }

    pub fn sans(&self) -> &Styles {
        &self.sans
    }
    pub fn serif(&self) -> &Styles {
        &self.serif
    }
    pub fn mono(&self) -> Option<&Styles> {
        self.mono.as_ref()
    }

    pub fn with_mono(mut self, styles: impl Into<StyleBytes>) -> Result<Self, Error> {
        let (regular, others) = styles.into();
        self.mono = Some(Styles::checked(regular, others).map_err(|(_, why)| why)?);
        Ok(self)
    }
}
