//! The files a person chose for a page's file inputs (DESIGN.md, "Form
//! controls"): each one's name, type and length, and the open descriptor
//! td-portal's file chooser handed td-web, from which a form that sends the
//! file reads it a step at a time. No file's bytes are held, so neither a
//! file's size nor a form's is bounded here. A chosen file is the person's
//! private data: its name is zeroed when dropped, best effort as a typed
//! field's text is, and never logged.

use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::sync::atomic::{AtomicUsize, Ordering};
use td_alloc::{Budget, BudgetError, BudgetVec};

/// The most files one choice holds: td-portal's file chooser's
/// selections, each a descriptor the session bus queues, 64 at most.
pub const MAX_CHOSEN: usize = 32;
/// The chosen files' descriptors open in the process, a form's being sent
/// counted again: half of the 1024 the process may open, sockets and the
/// window's own beside them. Sixteen full choices.
pub const MAX_OPEN: usize = 512;
/// The most bytes of a file's name kept: a file name's on Linux.
pub const MAX_NAME: usize = 255;
/// A file's type when td-web knows none for its name.
pub const OCTET_STREAM: &str = "application/octet-stream";
/// A file read for a form is not the one that was chosen any more.
pub const CHANGED: &str =
    "a chosen file changed or went away while it was being sent; choose it again";

static OPEN: AtomicUsize = AtomicUsize::new(0);

/// Why a file is not held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The choice holds `MAX_CHOSEN` already.
    TooMany,
    /// `MAX_OPEN` are open, or the process can open no more.
    Open,
    /// It is no regular file.
    Kind,
    /// It could not be read whole, or changed while it was.
    Unread,
    /// No memory for it.
    Memory,
}

impl Refusal {
    pub fn says(self) -> &'static str {
        match self {
            Refusal::TooMany => "no file chosen: more than 32 files at once",
            Refusal::Open => {
                "no file chosen: 512 chosen files are open; send a form or close a tab that holds some"
            }
            Refusal::Kind => "no file chosen: not a regular file",
            Refusal::Unread => {
                "the chosen file could not be read, or changed meanwhile; choose it again"
            }
            Refusal::Memory => "no file chosen: no memory",
        }
    }
}

impl From<BudgetError> for Refusal {
    fn from(_: BudgetError) -> Self {
        Refusal::Memory
    }
}

/// A chosen file's descriptor, and how the file stood when it was chosen:
/// one that stands otherwise is not sent, since its length has been told.
#[derive(Debug)]
pub struct Source {
    file: std::fs::File,
    len: u64,
    changed: (i64, i64),
}

impl Source {
    pub fn new(file: std::fs::File) -> Result<Self, Refusal> {
        let metadata = file.metadata().map_err(|_| Refusal::Kind)?;
        if !metadata.is_file() {
            return Err(Refusal::Kind);
        }
        Self::counted(
            file,
            metadata.len(),
            (metadata.mtime(), metadata.mtime_nsec()),
        )
    }

    fn counted(file: std::fs::File, len: u64, changed: (i64, i64)) -> Result<Self, Refusal> {
        OPEN.try_update(Ordering::SeqCst, Ordering::SeqCst, |open| {
            (open < MAX_OPEN).then_some(open + 1)
        })
        .map_err(|_| Refusal::Open)?;
        Ok(Self { file, len, changed })
    }

    /// The same file for a form's body, which outlives its page.
    pub fn try_clone(&self) -> Result<Self, Refusal> {
        let file = self.file.try_clone().map_err(|_| Refusal::Open)?;
        Self::counted(file, self.len, self.changed)
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    fn stands(&self) -> bool {
        self.file.metadata().is_ok_and(|now| {
            now.len() == self.len && (now.mtime(), now.mtime_nsec()) == self.changed
        })
    }

    /// Bytes from `at` on into `out`, at least one while any is left. The
    /// file is looked at before its first and with its last ones, so one
    /// written meanwhile never arrives whole.
    pub fn read_at(&self, out: &mut [u8], at: u64) -> Result<usize, &'static str> {
        let left = self.len.saturating_sub(at);
        let most = usize::try_from(left).unwrap_or(usize::MAX).min(out.len());
        let out = out.get_mut(..most).unwrap_or_default();
        if out.is_empty() {
            return Ok(0);
        }
        if at == 0 && !self.stands() {
            return Err(CHANGED);
        }
        let read = loop {
            match self.file.read_at(out, at) {
                Ok(0) => return Err(CHANGED),
                Ok(read) => break read,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Err("a chosen file could not be read"),
            }
        };
        if read as u64 == left && !self.stands() {
            return Err(CHANGED);
        }
        Ok(read)
    }

    /// The file whole, for a reader that needs all of it: none past `most`.
    pub fn whole(&self, budget: &Budget, most: usize) -> Result<Option<BudgetVec<u8>>, Refusal> {
        let Some(len) = usize::try_from(self.len).ok().filter(|len| *len <= most) else {
            return Ok(None);
        };
        let mut bytes = BudgetVec::filled(budget, len, 0)?;
        let mut at = 0;
        while let Some(rest) = bytes.get_mut(at..).filter(|rest| !rest.is_empty()) {
            at += self.read_at(rest, at as u64).map_err(|_| Refusal::Unread)?;
        }
        Ok(Some(bytes))
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One file chosen: its name, its type and where its bytes are.
pub struct File {
    name: BudgetVec<u8>,
    media: &'static str,
    source: Source,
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

    pub fn source(&self) -> &Source {
        &self.source
    }
}

impl Drop for File {
    fn drop(&mut self) {
        self.name.fill(0);
        core::hint::black_box(self.name.as_slice());
    }
}

/// One choice's files, in the order chosen.
pub struct Files {
    list: BudgetVec<File>,
}

impl Files {
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            list: BudgetVec::new(budget)?,
        })
    }

    /// `file` added under `name`: refused past `MAX_CHOSEN` files, past
    /// `MAX_OPEN` or past the budget, nothing added.
    pub fn add(&mut self, budget: &Budget, name: &str, file: std::fs::File) -> Result<(), Refusal> {
        if self.list.len() >= MAX_CHOSEN {
            return Err(Refusal::TooMany);
        }
        let source = Source::new(file)?;
        let kept = kept_name(budget, name)?;
        self.list.try_push(File {
            name: kept,
            media: media_of(name),
            source,
        })?;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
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
pub(crate) mod tests {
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
            files.add(&budget, name, holding(b"x")).unwrap();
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
        assert_eq!(files.len(), 5);
    }

    /// A file is refused past `MAX_CHOSEN` files, when no regular one and
    /// past the budget, and a refusal adds nothing; its size refuses none.
    #[test]
    fn a_file_past_its_bounds_is_refused_and_nothing_added() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut many = Files::new(&budget).unwrap();
        for _ in 0..MAX_CHOSEN {
            many.add(&budget, "f", holding(b"")).unwrap();
        }
        assert_eq!(many.add(&budget, "f", holding(b"")), Err(Refusal::TooMany));
        assert_eq!(many.len(), MAX_CHOSEN);
        let sparse = holding(b"");
        sparse.set_len(1 << 40).unwrap();
        let mut one = Files::new(&budget).unwrap();
        one.add(&budget, "disk.img", sparse).unwrap();
        assert_eq!(one.get(0).unwrap().source().len(), 1 << 40);
        let directory = std::fs::File::open("/").unwrap();
        assert_eq!(one.add(&budget, "/", directory), Err(Refusal::Kind));
        let tight = Budget::new(Budget::metadata_bytes()).unwrap();
        let mut poor = Files::new(&tight).unwrap();
        assert_eq!(poor.add(&tight, "f", holding(b"x")), Err(Refusal::Memory));
        assert!(poor.is_empty());
    }

    /// A file is read from where it is asked, and one written since it was
    /// chosen is refused: before its first byte, or with its last.
    #[test]
    fn a_file_that_changed_since_it_was_chosen_is_not_read_whole() {
        let file = holding(b"0123456789");
        let writer = file.try_clone().unwrap();
        let source = Source::new(file).unwrap();
        let mut out = [0; 4];
        assert_eq!(source.read_at(&mut out, 8), Ok(2));
        assert_eq!(&out[..2], b"89");
        assert_eq!(source.read_at(&mut out, 10), Ok(0));
        let budget = Budget::new(1 << 20).unwrap();
        assert_eq!(
            source.whole(&budget, 10).unwrap().unwrap().as_slice(),
            b"0123456789"
        );
        assert!(source.whole(&budget, 9).unwrap().is_none());
        assert_eq!(source.read_at(&mut out, 0), Ok(4));
        writer.set_len(11).unwrap();
        assert_eq!(source.read_at(&mut out, 4), Ok(4), "not its last bytes");
        assert_eq!(source.read_at(&mut out, 8), Err(CHANGED));
        assert_eq!(source.read_at(&mut out, 0), Err(CHANGED));
        assert_eq!(source.whole(&budget, 10).err(), Some(Refusal::Unread));
        writer.set_len(6).unwrap();
        assert_eq!(source.read_at(&mut out, 6), Err(CHANGED), "cut short");
    }

    /// An open file of `bytes`, its name gone already.
    pub(crate) fn holding(bytes: &[u8]) -> std::fs::File {
        use std::io::Write as _;
        let dir = td_fs::TempDir::new("td-web-chosen").unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.join("file"))
            .unwrap();
        file.write_all(bytes).unwrap();
        file
    }
}
