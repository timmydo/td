//! The library's page-only bridge to td-font's CFF reader.
use crate::atlas::Atlas;
use crate::coverage::Work;
use crate::face::{Face, FaceBytes};
use crate::sfnt::{Error, Font, Outline};
use td_font::{cff::READ_WORK, prose::PageFaces};

impl Face {
    /// One page font, drawn into a reused atlas. Only this constructor
    /// supplies a decoder for OpenType CFF page faces.
    pub fn page_in(atlas: Atlas, regular: FaceBytes, size: f32) -> Result<Self, Error> {
        Self::page_by(atlas, regular, size, cff)
    }
}

fn cff(
    font: &Font<'_>,
    glyph: u16,
    scale: f32,
    out: &mut Outline,
    work: &mut Work,
) -> Result<(), Error> {
    work.take(u64::from(READ_WORK))?;
    let mut cost = 0;
    let decoded = PageFaces::cff_outline(
        font,
        glyph,
        scale,
        out,
        &mut cost,
        work.left().min(u64::from(u32::MAX)) as u32,
    );
    if let Err(why) = work.take(u64::from(cost)) {
        out.clear();
        return Err(why);
    }
    decoded
}
