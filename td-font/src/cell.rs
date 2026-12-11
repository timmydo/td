//! Fixed 8x16 cells borrowed from a PSF2 bitmap section and its scalar index.

use crate::prose::{GeometryError, CELL_HEIGHT, CELL_WIDTH};
use crate::psf2::Index;

pub struct CellFont<'a, S> {
    index: &'a Index<S>,
    glyphs: &'a [[u8; CELL_HEIGHT]],
}

impl<'a, S: AsRef<[u32]>> CellFont<'a, S> {
    /// Borrows an index and the exact bitmap section from the same face.
    pub fn new(index: &'a Index<S>, bitmaps: &'a [u8]) -> Result<Self, GeometryError> {
        let layout = index.layout();
        let (glyphs, tail) = bitmaps.as_chunks();
        if (layout.width(), layout.height()) != (CELL_WIDTH, CELL_HEIGHT)
            || glyphs.len() != layout.glyph_count()
            || !tail.is_empty()
        {
            return Err(GeometryError::InvalidArgument);
        }
        Ok(Self { index, glyphs })
    }

    pub fn rows(&self, scalar: char) -> &'a [u8; CELL_HEIGHT] {
        self.glyphs
            .get(self.index.resolve(scalar))
            .unwrap_or(&[0; CELL_HEIGHT])
    }
}
