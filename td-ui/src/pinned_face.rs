//! The pinned outline face as a widget program's `Typeface`, read through
//! `face_file` from the first place it finds the face. A program that
//! cannot read it draws with the bitmap face and says so once, naming
//! `./install-fonts`; it never fails to start for want of it. A consumer
//! passes its `SETTING` value, as it passes the Wayland endpoint's, and
//! `bitmap` keeps it on the bitmap face without reading anything. A widget
//! program reads the regular style alone unless it draws bold or italic
//! glyphs, when it reads all four (`load_styled_or_note`); a terminal reads
//! all four as one `Face`, fitted to its cell or at a size of its own
//! (`styles_or_note`), which `vt_render::render_with` draws through. A
//! program that draws prose reads the proportional families' four styles
//! each as `prose::Faces` (`prose_or_note`), sharing its monospace
//! typeface's bytes; without them its prose draws on the cell.
//!
//! Driven capture uses the embedded bitmap face without file access.

use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use td_widgets::pinned;

use crate::atlas::Style;
use crate::face::{Face, Sizing};
pub use crate::face_file::SETTING;
use crate::face_file::{self, Family, Place, BOLD, BOLD_ITALIC, INSTALL_HINT, ITALIC, REGULAR};
use crate::prose::Faces;
use crate::raster::TextFamily;
use crate::typeface::Typeface;

fn outline<T>(
    program: &str,
    setting: Option<&OsStr>,
    read: impl FnOnce() -> Result<T, String>,
) -> Option<T> {
    pinned::load(face_file::wanted(setting), read, |why| note(program, why))
}

/// The embedded face, parsed once per process, for every frame the seam
/// paints.
pub(crate) fn bitmap() -> Result<td_font::cell::CellFont<'static, Vec<u32>>, crate::raster::Error> {
    use crate::{font::Font, raster};
    use std::sync::OnceLock;
    static FACE: OnceLock<Option<Font>> = OnceLock::new();
    let font = FACE
        .get_or_init(|| crate::font::pinned().ok())
        .as_ref()
        // The face is a compile-time constant. A build whose face does not
        // parse cannot paint at all, which is the seam's limit, not a fault
        // of the request.
        .ok_or(raster::Error::Limit)?;
    raster::cell_font(font)
}

/// The face's regular style from the first of `face_file::host_places`
/// that holds it.
pub fn load() -> Result<Typeface, String> {
    load_in(&face_file::host_places())
}

/// The regular style from the first of `places` that holds it.
pub fn load_in(places: &[Place]) -> Result<Typeface, String> {
    load_from(&face_file::find(places)?)
}

/// The regular style from `dir`, read as `face_file::read` reads it; a
/// refused face is an error naming the path.
pub fn load_from(dir: &Path) -> Result<Typeface, String> {
    let bytes = face_file::read(dir, REGULAR)?;
    Typeface::new(bytes, None).map_err(|why| match why {
        crate::sfnt::Error::Refused(_) => String::new(),
        _ => format!("{}: {why}", dir.join(REGULAR).display()),
    })
}

/// The four styles from `dir` as a widget program's `Typeface`, for one
/// whose glyphs are bold or italic; a refused face is an error naming the
/// directory and the pair of styles the refusing step read.
pub fn load_styled_from(dir: &Path) -> Result<Typeface, String> {
    four_styles(dir, |[regular, bold, italic, bold_italic]| {
        let upright = Typeface::new(regular, Some(bold)).map_err(|why| ([REGULAR, BOLD], why))?;
        upright
            .with_slant(Some(italic), Some(bold_italic))
            .map_err(|why| ([ITALIC, BOLD_ITALIC], why))
    })
}

/// `load_styled_from` the first of `places` that holds the regular style:
/// every style is read from that one directory.
pub fn load_styled_in(places: &[Place]) -> Result<Typeface, String> {
    load_styled_from(&face_file::find(places)?)
}

/// `load_or_note` reading the four styles: a missing style is the whole
/// face refused, as `styles_or_note` says, so the program's styled text
/// never draws upright in an outline face beside a bitmap fallback.
pub fn load_styled_or_note(program: &str, setting: Option<&OsStr>) -> Option<Typeface> {
    load_styled_with(program, setting, face_file::host_places)
}

fn load_styled_with(
    program: &str,
    setting: Option<&OsStr>,
    places: impl FnOnce() -> Vec<Place>,
) -> Option<Typeface> {
    outline(program, setting, || load_styled_in(&places()))
}

/// `load_styled_or_note` from `places`.
pub fn load_styled_in_or_note(
    places: &[Place],
    program: &str,
    setting: Option<&OsStr>,
) -> Option<Typeface> {
    outline(program, setting, || load_styled_in(places))
}

/// `load`, or a line on standard error naming `program`, why it draws
/// with the bitmap face instead and how to install the face; a failed
/// write is ignored, never a panic. A `setting` of `bitmap` asks for the
/// bitmap face: nothing is read and nothing is said.
pub fn load_or_note(program: &str, setting: Option<&OsStr>) -> Option<Typeface> {
    outline(program, setting, load)
}

/// `load_or_note` from `places`.
pub fn load_in_or_note(
    places: &[Place],
    program: &str,
    setting: Option<&OsStr>,
) -> Option<Typeface> {
    outline(program, setting, || load_in(places))
}

/// The pinned face's four styles from `dir`, sized as `sizing` asks; a
/// refused face is an error naming the directory and the pair of styles
/// the refusing step read.
pub fn styles_from(dir: &Path, sizing: Sizing) -> Result<Face, String> {
    four_styles(dir, |[regular, bold, italic, bold_italic]| {
        let upright = Face::with_sizing(regular.into(), Some(bold.into()), sizing)
            .map_err(|why| ([REGULAR, BOLD], why))?;
        upright
            .with_slant(Some(italic.into()), Some(bold_italic.into()))
            .map_err(|why| ([ITALIC, BOLD_ITALIC], why))
    })
}

/// The four styles' bytes from `dir`, read in turn, made into a face by
/// `make`, whose refusal names the pair of styles the refusing step read;
/// an error names the directory.
fn four_styles<T>(
    dir: &Path,
    make: impl FnOnce([Vec<u8>; 4]) -> Result<T, ([&'static str; 2], crate::sfnt::Error)>,
) -> Result<T, String> {
    let read = |name: &str| face_file::read(dir, name);
    let bytes = [
        read(REGULAR)?,
        read(BOLD)?,
        read(ITALIC)?,
        read(BOLD_ITALIC)?,
    ];
    make(bytes).map_err(|([first, second], why)| match why {
        crate::sfnt::Error::Refused(_) => String::new(),
        _ => format!("{} ({first} or {second}): {why}", dir.display()),
    })
}

/// The four styles from the first of `places` that holds the regular
/// style: every style is read from that one directory.
pub fn styles_in(places: &[Place], sizing: Sizing) -> Result<Face, String> {
    styles_from(&face_file::find(places)?, sizing)
}

/// `styles_in` `face_file::host_places`, or a line on standard error
/// naming `program`, why it draws with the bitmap face instead and how to
/// install the face, as `load_or_note` says it; a `setting` of `bitmap`
/// reads and says nothing. A missing style is the whole face refused: a
/// terminal draws in Unifont rather than in a face that cannot draw every
/// rendition.
pub fn styles_or_note(program: &str, sizing: Sizing, setting: Option<&OsStr>) -> Option<Face> {
    outline(program, setting, || {
        styles_in(&face_file::host_places(), sizing)
    })
}

/// `styles_or_note` from `places`.
pub fn styles_in_or_note(
    places: &[Place],
    program: &str,
    sizing: Sizing,
    setting: Option<&OsStr>,
) -> Option<Face> {
    outline(program, setting, || styles_in(places, sizing))
}

/// Noto Sans and Noto Serif, four styles each, as `prose::Faces`: each
/// family from the first of `places` that holds its regular style, every
/// style of a family from that one directory. A refused face is an error
/// naming its file.
pub fn prose_in(places: &[Place]) -> Result<Faces, String> {
    let sans = Family::SANS.find(places)?;
    let serif = Family::SERIF.find(places)?;
    prose_from(&sans, &serif)
}

/// The two families from `sans` and `serif`, as `prose_in` reads them.
pub fn prose_from(sans: &Path, serif: &Path) -> Result<Faces, String> {
    let read = |dir: &Path, family: Family| -> Result<[Vec<u8>; 4], String> {
        Ok([
            face_file::read(dir, family.regular)?,
            face_file::read(dir, family.bold)?,
            face_file::read(dir, family.italic)?,
            face_file::read(dir, family.bold_italic)?,
        ])
    };
    Faces::new(read(sans, Family::SANS)?, read(serif, Family::SERIF)?).map_err(|refused| {
        let (dir, family) = match refused.family {
            TextFamily::Serif => (serif, Family::SERIF),
            _ => (sans, Family::SANS),
        };
        let name = match refused.style {
            Style::Regular => family.regular,
            Style::Bold => family.bold,
            Style::Italic => family.italic,
            Style::BoldItalic => family.bold_italic,
        };
        format!("{}: {}", dir.join(name).display(), refused.error)
    })
}

/// `prose_in` the places `face_file` searches for the families (Sans's
/// and Serif's are the same), with `mono`'s styles shared as the faces'
/// monospace face; or a line on standard error naming `program`, why its
/// prose draws on the cell instead and how to install the faces. A
/// `setting` of `bitmap` reads and says nothing. A monospace face refused
/// at a prose size is said too, and the faces keep without it.
pub fn prose_or_note(
    program: &str,
    setting: Option<&OsStr>,
    mono: Option<&Typeface>,
) -> Option<Faces> {
    prose_with(program, setting, mono, || {
        prose_in(&Family::SANS.host_places())
    })
}

/// `prose_or_note` from `places`.
pub fn prose_in_or_note(
    places: &[Place],
    program: &str,
    setting: Option<&OsStr>,
    mono: Option<&Typeface>,
) -> Option<Faces> {
    prose_with(program, setting, mono, || prose_in(places))
}

fn prose_with(
    program: &str,
    setting: Option<&OsStr>,
    mono: Option<&Typeface>,
    read: impl FnOnce() -> Result<Faces, String>,
) -> Option<Faces> {
    let faces = pinned::load(face_file::wanted(setting), read, |why| {
        note_prose(program, why)
    })?;
    let Some(mono) = mono else {
        return Some(faces);
    };
    match faces.clone().with_mono(mono) {
        Ok(faces) => Some(faces),
        Err(why) => {
            let _ = writeln!(
                std::io::stderr(),
                "{program}: monospace face refused at a prose size ({why}); \
                 prose in it draws from the bitmap face"
            );
            Some(faces)
        }
    }
}

/// The one line a program whose prose draws on the cell for want of the
/// proportional faces says; a failed write is ignored.
fn note_prose(program: &str, why: &str) {
    let _ = writeln!(
        std::io::stderr(),
        "{program}: proportional faces unavailable ({why}); prose draws on the cell: {INSTALL_HINT}"
    );
}

/// The one line a program that draws with Unifont for want of the face
/// says; a failed write is ignored.
fn note(program: &str, why: &str) {
    let _ = writeln!(
        std::io::stderr(),
        "{program}: outline face unavailable ({why}); using Unifont: {INSTALL_HINT}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styled_bitmap_skips_host_places() {
        let mut lookups = 0;
        let face = load_styled_with("test", Some(OsStr::new("bitmap")), || {
            lookups += 1;
            Vec::new()
        });
        assert!(face.is_none());
        assert_eq!(lookups, 0);
    }
}
