//! The files a person chose for a page's file inputs (DESIGN.md, "Form
//! controls"): each one's name, type and bytes, read once into the page's
//! budget from the descriptor td-portal's file chooser handed td-web, and
//! held for the page shown until a form sends them, dropped with the page
//! or a new choice for the input. A chosen file is the person's private
//! data: its name and bytes are zeroed when dropped, best effort as a
//! typed field's text is, and never logged.

use td_alloc::{Budget, BudgetError, BudgetVec};

/// The most bytes one file holds.
pub const MAX_FILE: usize = 16 << 20;
/// The most bytes a page's chosen files hold together, so a form's: with
/// a form's other fields (`MAX_FORM_BODY`) and the parts' heads, the
/// fetch service's 32 MiB request body holds them.
pub const MAX_FILES: usize = 24 << 20;
/// The most files one choice holds: td-portal's file chooser's
/// selections.
pub const MAX_CHOSEN: usize = 32;
/// The most bytes of a file's name kept: a file name's on Linux.
pub const MAX_NAME: usize = 255;
/// A file's type when td-web knows none for its name.
pub const OCTET_STREAM: &str = "application/octet-stream";

/// Why a file is not held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It is past `MAX_FILE`, or past what the page's other files leave
    /// of `MAX_FILES`.
    TooLarge,
    /// The choice holds `MAX_CHOSEN` already.
    TooMany,
    /// No memory for it.
    Memory,
}

impl Refusal {
    pub fn says(self) -> &'static str {
        match self {
            Refusal::TooLarge => {
                "no file chosen: a file is past 16 MiB, or the page's files past 24 MiB"
            }
            Refusal::TooMany => "no file chosen: more than 32 files",
            Refusal::Memory => "no file chosen: no memory",
        }
    }
}

impl From<BudgetError> for Refusal {
    fn from(_: BudgetError) -> Self {
        Refusal::Memory
    }
}

/// One file chosen: its name, its type and its bytes.
pub struct File {
    name: BudgetVec<u8>,
    media: &'static str,
    bytes: BudgetVec<u8>,
}

impl File {
    /// Its name: the last element of the path it was chosen by, control
    /// characters dropped, at most `MAX_NAME` bytes.
    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name).unwrap_or("")
    }

    /// Its type, known by its name's extension, else `OCTET_STREAM`.
    pub fn media(&self) -> &'static str {
        self.media
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for File {
    fn drop(&mut self) {
        self.name.fill(0);
        self.bytes.fill(0);
        core::hint::black_box((self.name.as_slice(), self.bytes.as_slice()));
    }
}

/// One choice's files, in the order chosen.
pub struct Files {
    list: BudgetVec<File>,
    total: usize,
}

impl Files {
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            list: BudgetVec::new(budget)?,
            total: 0,
        })
    }

    /// A file named `name` of `size` bytes added, its bytes zeroed for
    /// its reader to fill once: refused past `MAX_FILE`, past `room`
    /// bytes for the choice's files together (and `MAX_FILES` whatever
    /// `room` says), past `MAX_CHOSEN` files or past the budget, nothing
    /// added.
    pub fn add(
        &mut self,
        budget: &Budget,
        name: &str,
        size: usize,
        room: usize,
    ) -> Result<&mut [u8], Refusal> {
        if self.list.len() >= MAX_CHOSEN {
            return Err(Refusal::TooMany);
        }
        let total = self.total.saturating_add(size);
        if size > MAX_FILE || total > room.min(MAX_FILES) {
            return Err(Refusal::TooLarge);
        }
        let kept = kept_name(budget, name)?;
        let media = media_of(name);
        let bytes = BudgetVec::filled(budget, size, 0)?;
        self.list.try_push(File {
            name: kept,
            media,
            bytes,
        })?;
        self.total = total;
        match self.list.last_mut() {
            Some(file) => Ok(&mut file.bytes),
            None => Err(Refusal::Memory),
        }
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The bytes its files hold together.
    pub fn total(&self) -> usize {
        self.total
    }

    pub fn get(&self, index: usize) -> Option<&File> {
        self.list.get(index)
    }
}

/// `name`'s last path element, control characters dropped, at most
/// `MAX_NAME` bytes of it, cut at a scalar's end.
fn kept_name(budget: &Budget, name: &str) -> Result<BudgetVec<u8>, BudgetError> {
    let last = name.rsplit('/').next().unwrap_or(name);
    let mut kept = td_alloc::BudgetVec::with_capacity(budget, last.len().min(MAX_NAME))?;
    let mut utf8 = [0u8; 4];
    for c in last.chars().filter(|c| !c.is_control()) {
        let piece = c.encode_utf8(&mut utf8).as_bytes();
        if kept.len() + piece.len() > MAX_NAME {
            break;
        }
        kept.try_extend_from_slice(piece)?;
    }
    Ok(kept)
}

/// Upload types for extensions outside the shared picture table.
const TYPES: &[(&str, &str)] = &[
    ("css", "text/css"),
    ("csv", "text/csv"),
    ("htm", "text/html"),
    ("html", "text/html"),
    ("json", "application/json"),
    ("md", "text/markdown"),
    ("pdf", "application/pdf"),
    ("txt", "text/plain"),
    ("xml", "application/xml"),
    ("zip", "application/zip"),
];

fn media_of(name: &str) -> &'static str {
    let Some((_, extension)) = name.rsplit_once('.') else {
        return OCTET_STREAM;
    };
    if let Some(media) = td_picture::media_for_extension(extension) {
        return media;
    }
    TYPES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(extension))
        .map_or(OCTET_STREAM, |(_, media)| media)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn picture_extensions_keep_the_upload_name_policy() {
        assert_eq!(media_of(".png"), "image/png");
        assert_eq!(media_of("x.AviF"), "image/avif");
        assert_eq!(media_of("x.SVG"), "image/svg+xml");
        assert_eq!(media_of("x.heic"), OCTET_STREAM);
    }

    /// A file's name is its path's last element, control characters
    /// dropped, cut whole at `MAX_NAME` bytes; its type is its
    /// extension's, in any case, else `OCTET_STREAM`.
    #[test]
    fn a_files_name_and_type_are_kept_as_they_are_sent() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut files = Files::new(&budget).unwrap();
        let long = "é".repeat(200);
        for name in [
            "/home/td/notes.TXT",
            "a\nb\u{7}c.png",
            long.as_str(),
            "plain",
            "archive.tar.zip",
        ] {
            files.add(&budget, name, 1, MAX_FILES).unwrap();
        }
        let got: Vec<(&str, &str)> = (0..files.len())
            .map(|at| files.get(at).unwrap())
            .map(|f| (f.name(), f.media()))
            .collect();
        let cut = "é".repeat(MAX_NAME / 2);
        assert_eq!(
            got,
            [
                ("notes.TXT", "text/plain"),
                ("abc.png", "image/png"),
                (cut.as_str(), OCTET_STREAM),
                ("plain", OCTET_STREAM),
                ("archive.tar.zip", "application/zip"),
            ]
        );
        assert_eq!((files.len(), files.total()), (5, 5));
    }

    /// A file is refused past `MAX_FILE`, past the room the choice is
    /// given or `MAX_FILES`, past `MAX_CHOSEN` files and past the budget,
    /// and a refusal adds nothing.
    #[test]
    fn a_file_past_its_bounds_is_refused_and_nothing_added() {
        let budget = Budget::new(64 << 20).unwrap();
        let add = |files: &mut Files, size, room| files.add(&budget, "f", size, room).map(|_| ());
        let mut files = Files::new(&budget).unwrap();
        assert_eq!(
            add(&mut files, MAX_FILE + 1, MAX_FILES),
            Err(Refusal::TooLarge)
        );
        add(&mut files, MAX_FILE, MAX_FILES).unwrap();
        assert_eq!(
            add(&mut files, MAX_FILES - MAX_FILE + 1, MAX_FILES),
            Err(Refusal::TooLarge),
            "the choice's files together"
        );
        assert_eq!(
            add(&mut files, 10, MAX_FILE + 9),
            Err(Refusal::TooLarge),
            "its room"
        );
        assert_eq!(
            add(&mut files, 10, usize::MAX),
            Ok(()),
            "MAX_FILES bounds any room"
        );
        assert_eq!((files.len(), files.total()), (2, MAX_FILE + 10));
        let mut many = Files::new(&budget).unwrap();
        for _ in 0..MAX_CHOSEN {
            add(&mut many, 0, MAX_FILES).unwrap();
        }
        assert_eq!(add(&mut many, 0, MAX_FILES), Err(Refusal::TooMany));
        assert_eq!(many.len(), MAX_CHOSEN);
        let tight = Budget::new(4096).unwrap();
        let mut poor = Files::new(&tight).unwrap();
        assert_eq!(
            poor.add(&tight, "f", 1 << 20, MAX_FILES).map(|_| ()),
            Err(Refusal::Memory)
        );
        assert!(poor.is_empty());
        assert_eq!(poor.total(), 0);
    }
}
