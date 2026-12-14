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
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use td_widgets::pinned;

use crate::atlas::Style;
use crate::face::{Face, Sizing};
pub use crate::face_file::SETTING;
use crate::face_file::{self, Family, Place, INSTALL_HINT, REGULAR};
use crate::prose::Faces;
use crate::raster::TextFamily;
use crate::sfnt::Error;
use crate::typeface::Typeface;

static STORAGE: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

fn diagnostic(
    admission: &dyn td_alloc::Reservations,
    location: std::fmt::Arguments<'_>,
    why: Error,
) -> String {
    if matches!(why, Error::Refused(_)) {
        return String::new();
    }
    td_alloc::format_in(admission, format_args!("{location}: {why}")).unwrap_or_default()
}

// Pinned names are single components. Display the path without a second buffer.
fn file_error(
    admission: &dyn td_alloc::Reservations,
    dir: &Path,
    name: &str,
    why: Error,
) -> String {
    let bytes = dir.as_os_str().as_bytes();
    let separator = if bytes.is_empty() || bytes.ends_with(b"/") {
        ""
    } else {
        "/"
    };
    diagnostic(
        admission,
        format_args!("{}{separator}{name}", dir.display()),
        why,
    )
}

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
    Typeface::new(bytes, None).map_err(|why| file_error(&STORAGE, dir, REGULAR, why))
}

/// The four styles from `dir` as a widget program's `Typeface`, for one
/// whose glyphs are bold or italic; a refused face is an error naming the
/// directory and the pair of styles the refusing step read.
pub fn load_styled_from(dir: &Path) -> Result<Typeface, String> {
    four_styles(dir, pinned::styled)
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
    four_styles(dir, |bytes| pinned::terminal(bytes, sizing))
}

fn name(family: Family, style: Style) -> &'static str {
    match style {
        Style::Regular => family.regular,
        Style::Bold => family.bold,
        Style::Italic => family.italic,
        Style::BoldItalic => family.bold_italic,
    }
}

fn read_styles(dir: &Path, family: Family) -> Result<[Vec<u8>; 4], String> {
    pinned::read_styles(|style| face_file::read(dir, name(family, style)))
}

/// The four styles' bytes from `dir`, read in turn, made into a face by
/// `make`, whose refusal names the pair of styles the refusing step read;
/// an error names the directory.
fn four_styles<T>(
    dir: &Path,
    make: impl FnOnce([Vec<u8>; 4]) -> Result<T, (pinned::Pair, Error)>,
) -> Result<T, String> {
    make(read_styles(dir, Family::MONO)?).map_err(|(pair, why)| {
        let [first, second] = pair.styles().map(|style| name(Family::MONO, style));
        diagnostic(
            &STORAGE,
            format_args!("{} ({first} or {second})", dir.display()),
            why,
        )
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
    Faces::new(
        read_styles(sans, Family::SANS)?,
        read_styles(serif, Family::SERIF)?,
    )
    .map_err(|refused| {
        let (dir, family) = match refused.family {
            TextFamily::Serif => (serif, Family::SERIF),
            _ => (sans, Family::SANS),
        };
        file_error(&STORAGE, dir, name(family, refused.style), refused.error)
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
    fn invalid_styles_name_the_path_unless_storage_was_refused() {
        let error = Error::Malformed("table");
        for bytes in [b"".as_slice(), b"/", b"font", b"font//", b"font/\xff"] {
            let dir = Path::new(OsStr::from_bytes(bytes));
            assert_eq!(
                file_error(&STORAGE, dir, REGULAR, error),
                format!("{}: {error}", dir.join(REGULAR).display())
            );
        }
        let dir = Path::new("font");
        assert!(file_error(&td_alloc::Alloc::new(0), dir, REGULAR, error).is_empty());
        let one = td_alloc::Alloc::new(1);
        assert!(file_error(&one, dir, REGULAR, Error::Refused("outline")).is_empty());
        assert!(td_alloc::Reservations::admit_allocation(&one).is_ok());
    }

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
