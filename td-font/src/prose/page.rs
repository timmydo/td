//! A document's own fonts beside the prose families (DESIGN.md, "Page
//! fonts"): each one style of TrueType or CFF 1 outlines, by place.
use crate::sfnt::{Error, FaceBytes, Font};

/// Every index representable in a page glyph's family.
pub const MAX_PAGE_FACES: usize = u8::MAX as usize + 1;

/// A page's own fonts, each named in a glyph's style by its place
/// (`TextFamily::Page`). They are held, not checked at every size as a
/// family is: a font that refuses a glyph's size or outline draws that
/// glyph from the bitmap face, at the advance measured.
#[derive(Clone, Debug)]
pub struct PageFaces {
    faces: [Option<FaceBytes>; MAX_PAGE_FACES],
}

impl Default for PageFaces {
    fn default() -> Self {
        Self {
            faces: core::array::from_fn(|_| None),
        }
    }
}

impl PageFaces {
    /// Adds a font, refused when its bytes do not parse as a face
    /// or when `MAX_PAGE_FACES` are held. Returns its place.
    pub fn add(&mut self, bytes: FaceBytes) -> Result<u8, Error> {
        Self::validate(&bytes)?;
        let place = self
            .faces
            .iter()
            .position(Option::is_none)
            .ok_or(Error::Limit("page faces"))?;
        let slot = self
            .faces
            .get_mut(place)
            .ok_or(Error::Limit("page faces"))?;
        *slot = Some(bytes);
        u8::try_from(place).map_err(|_| Error::Limit("page faces"))
    }

    /// These fonts and one more, at the first empty place: refused as
    /// `add` refuses it, these unchanged.
    pub fn with(&self, bytes: FaceBytes) -> Result<Self, Error> {
        let mut more = self.clone();
        more.add(bytes)?;
        Ok(more)
    }

    /// The font at `place`.
    pub fn get(&self, place: u8) -> Option<&FaceBytes> {
        self.faces.get(usize::from(place))?.as_ref()
    }

    /// Whether the font at `place` has a glyph for `scalar`.
    pub fn maps(&self, place: u8, scalar: char) -> bool {
        self.get(place)
            .and_then(|bytes| Font::page_metrics(bytes).ok()?.glyph(scalar))
            .is_some()
    }

    /// Whether both hold the very same fonts in the same places.
    pub fn same(&self, other: &Self) -> bool {
        self.faces.iter().zip(&other.faces).all(|pair| match pair {
            (Some(a), Some(b)) => a.same(b),
            (None, None) => true,
            _ => false,
        })
    }
}
