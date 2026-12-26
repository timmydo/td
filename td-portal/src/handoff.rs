//! The copies OpenURI.OpenFile hands Firefox (applications/portals.md, OpenURI).
//!
//! td-authd maps Firefox's private `Opened` directory writable at
//! `/var/td-portal-files/1000/Opened` for this portal alone; Firefox reads
//! the same directory through its read-only `~/Opened` grant. Each copy is
//! one file in a fresh subdirectory, so it keeps the caller's file name for
//! Firefox to pick a viewer by. Firefox owns the source on disk and could
//! plant links in it, so every name is resolved from a held directory
//! descriptor without following links, and every new entry is created
//! exclusively.

use super::*;
use std::collections::VecDeque;
use std::fs::{DirBuilder, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};

pub(super) const HOST: &str = "/var/td-portal-files/1000/Opened";
/// td-pdf-view's handoff directory, as root maps it for this portal
/// (td-authd/DESIGN.md, "Portal handoff"); the viewer reads it at the same
/// guest path in its jail.
pub(super) const PDF_HOST: &str = "/var/td-portal-files/1000/Opened-pdf";
const GUEST: &str = "/home/td/Opened";
/// The largest file copied, for the disk's sake: a copy takes its size
/// again. Long scans and most recordings are well under it.
pub(super) const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const TOO_LARGE: &str = "the file is over 4 GiB, the most copied for another program; \
     open it from that program instead";
const GREW: &str = "the file grew while it was copied; open it again";
/// The largest file copied on the portal's own loop, a fraction of a
/// second; a worker copies a larger one while the loop goes on.
pub(super) const LOOP_BYTES: u64 = 64 * 1024 * 1024;
/// Copies kept at once, and the bytes the older of them may take together;
/// the oldest are removed as new ones arrive, never the newest.
const KEPT: usize = 16;
const KEPT_BYTES: u64 = 1024 * 1024 * 1024;
/// Entries one removal visits, at most `MAX_DEPTH` deep, so a planted tree
/// cannot stall startup or a copy's retention; anything past them is left.
const MAX_CLEARED: usize = 4096;
const MAX_DEPTH: usize = 4;
const MAX_NAME_BYTES: usize = 128;
const CHUNK: usize = 64 * 1024;
const O_DIRECTORY: i32 = 0x10000;
const O_NOFOLLOW: i32 = 0x20000;

pub(super) struct Handoff {
    host: PathBuf,
    /// Subdirectories this run created and their bytes, oldest first.
    kept: VecDeque<(String, u64)>,
    sequence: u64,
}

impl Default for Handoff {
    fn default() -> Self {
        Self::at(PathBuf::from(HOST))
    }
}

/// td-pdf-view's handoff, beside Firefox's: its own view, so a copy for
/// one is never in the other's directory.
pub(super) struct PdfHandoff(pub Handoff);

impl Default for PdfHandoff {
    fn default() -> Self {
        Self(Handoff::at(PathBuf::from(PDF_HOST)))
    }
}

/// One copy: its subdirectory in the handoff directory, beside its name.
#[derive(Debug)]
pub(super) struct Copied {
    pub directory: String,
    bytes: u64,
}

/// A copy a worker makes: where it goes, held apart from the `Handoff`,
/// which the loop keeps and which takes the result with `keep`.
pub(super) struct Target {
    host: PathBuf,
    directory: String,
}

impl Target {
    /// Copies `source`, which must be a readable regular file of at most
    /// `MAX_FILE_BYTES`, as `name` into the target's subdirectory, unless
    /// `stop` is set first. One that turns out longer than `most` is
    /// refused. The copy must begin with `head`, the bytes read
    /// when the request came: a file changed since, while the person chose
    /// its handler, is refused. A failed copy leaves nothing behind.
    pub(super) fn fill(
        self,
        source: &File,
        name: &str,
        head: &[u8],
        most: u64,
        stop: &AtomicBool,
    ) -> Result<Copied, &'static str> {
        // Checked again at the copy: the caller may have changed its file
        // while the person chose.
        admissible(source)?;
        let root = private_directory(&self.host)?;
        let directory = self.directory;
        DirBuilder::new()
            .mode(0o700)
            .create(pinned(&root, &directory))
            .map_err(|_| "the copy's directory cannot be created")?;
        let made = create(&root, &directory, name)
            .and_then(|mut target| copy_from_start(source, &mut target, head, most, stop));
        match made {
            Ok(bytes) => Ok(Copied { directory, bytes }),
            Err(why) => {
                remove(&root, &directory);
                Err(why)
            }
        }
    }
}

impl Copied {
    /// The URL Firefox opens the copy named `name` by.
    pub fn url(&self, name: &str) -> String {
        format!("file://{GUEST}/{}/{name}", self.directory)
    }
}

fn pinned(directory: &File, name: impl AsRef<Path>) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(name)
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW)
        .open(path)
}

/// The directory at `path` when it is a directory this process owns that
/// no one else may enter.
fn private_directory(path: &Path) -> Result<File, &'static str> {
    let directory = open_directory(path).map_err(|_| "the handoff directory is unavailable")?;
    let metadata = directory
        .metadata()
        .map_err(|_| "the handoff directory is unavailable")?;
    let owner = current_uid().map_err(|_| "the portal cannot identify itself")?;
    if !metadata.is_dir() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return Err("the handoff directory is not the portal's private view");
    }
    Ok(directory)
}

/// `name`'s last component reduced to letters, digits and `.`, `_`, `+`,
/// `-`, with no leading dot and at most `MAX_NAME_BYTES` bytes keeping its
/// extension, or `file` when nothing is left. It is one path element and
/// one URL path segment that needs no escaping.
pub(super) fn file_name(name: &str) -> String {
    let base = name
        .strip_suffix(" (deleted)")
        .unwrap_or(name)
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let mut clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.starts_with('.') {
        clean.replace_range(..1, "_");
    }
    if clean.len() > MAX_NAME_BYTES {
        let extension = clean
            .rfind('.')
            .and_then(|at| clean.get(at..))
            .filter(|extension| extension.len() <= 16)
            .unwrap_or_default()
            .to_string();
        clean.truncate(MAX_NAME_BYTES - extension.len());
        clean.push_str(&extension);
    }
    if clean.is_empty() || clean.chars().all(|c| c == '_') {
        "file".into()
    } else {
        clean
    }
}

/// Whether `source` is a file the portal copies: a readable regular file
/// of at most `MAX_FILE_BYTES`, checked before a handler is found or a
/// card is shown, and again at the copy.
pub(super) fn admissible(source: &File) -> Result<(), &'static str> {
    let metadata = source
        .metadata()
        .map_err(|_| "the descriptor cannot be inspected")?;
    if !metadata.is_file() {
        return Err("OpenFile opens only a regular file");
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(TOO_LARGE);
    }
    Ok(())
}

/// Whether `source` is copied on the portal's loop, or by a worker.
pub(super) fn on_the_loop(source: &File) -> bool {
    source
        .metadata()
        .is_ok_and(|metadata| metadata.len() <= LOOP_BYTES)
}

/// The name a received descriptor was opened by, as the kernel spells it.
pub(super) fn descriptor_name(file: &File) -> String {
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .ok()
        .and_then(|path| path.to_str().map(file_name))
        .unwrap_or_else(|| "file".into())
}

impl Handoff {
    pub(super) fn at(host: PathBuf) -> Self {
        Self {
            host,
            kept: VecDeque::new(),
            sequence: 0,
        }
    }

    /// Removes what an earlier run left: Firefox has nothing open from it
    /// that a reload needs more than a fresh start does.
    pub(super) fn clear(&mut self) -> Result<(), &'static str> {
        let root = private_directory(&self.host)?;
        let entries = fs::read_dir(pinned(&root, ""))
            .map_err(|_| "the handoff directory cannot be listed")?;
        let mut budget = MAX_CLEARED;
        for entry in entries {
            if budget == 0 {
                break;
            }
            let entry = entry.map_err(|_| "the handoff directory cannot be listed")?;
            remove_within(&root, entry.file_name(), &mut budget, MAX_DEPTH);
        }
        self.kept.clear();
        Ok(())
    }

    /// Whether the handoff view is there to copy into.
    pub(super) fn available(&self) -> bool {
        private_directory(&self.host).is_ok()
    }

    /// A fresh subdirectory for the next copy, not made yet.
    pub(super) fn target(&mut self) -> Target {
        self.sequence = self.sequence.wrapping_add(1);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        Target {
            host: PathBuf::from(self.host.as_os_str()),
            directory: format!("{stamp:x}-{:x}", self.sequence),
        }
    }

    /// Copies `source` on the portal's loop as `Target::fill` does, and
    /// keeps it. A failed copy evicts nothing. The caller may still write
    /// its file, so the loop's bound holds for the bytes read, whatever the
    /// size was when `on_the_loop` looked.
    pub(super) fn copy(
        &mut self,
        source: &File,
        name: &str,
        head: &[u8],
    ) -> Result<Copied, &'static str> {
        let copied = self
            .target()
            .fill(source, name, head, LOOP_BYTES, &AtomicBool::new(false))?;
        self.keep(&copied);
        Ok(copied)
    }

    /// Takes a finished copy, and removes the oldest past `KEPT` of them, or
    /// while those older than `copied` take more than `KEPT_BYTES`.
    pub(super) fn keep(&mut self, copied: &Copied) {
        self.keep_within(copied, KEPT_BYTES);
    }

    fn keep_within(&mut self, copied: &Copied, most: u64) {
        let mut older = self
            .kept
            .iter()
            .fold(0u64, |total, (_, bytes)| total.saturating_add(*bytes));
        if let Ok(root) = private_directory(&self.host) {
            while self.kept.len() >= KEPT || older > most {
                let Some((old, size)) = self.kept.pop_front() else {
                    break;
                };
                remove(&root, &old);
                older = older.saturating_sub(size);
            }
        }
        self.kept
            .push_back((copied.directory.as_str().into(), copied.bytes));
    }

    /// Removes a finished copy nobody waits for any more.
    pub(super) fn discard(&self, copied: &Copied) {
        if let Ok(root) = private_directory(&self.host) {
            remove(&root, &copied.directory);
        }
    }
}

/// Creates `name` in the new private `directory`.
fn create(root: &File, directory: &str, name: &str) -> Result<File, &'static str> {
    let parent = private_directory(&pinned(root, directory))?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(pinned(&parent, name))
        .map_err(|_| "the copy cannot be created")
}

/// Copies `source` from its first byte whatever its offset, refusing one
/// that holds more than `most` bytes when it is read, or that no longer
/// begins with `head`.
fn copy_from_start(
    source: &File,
    target: &mut File,
    head: &[u8],
    most: u64,
    stop: &AtomicBool,
) -> Result<u64, &'static str> {
    const CHANGED: &str = "the file changed while its handler was chosen";
    let mut buffer = vec![0u8; CHUNK];
    let mut at = 0u64;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("nobody waits for the copy any more");
        }
        let read = match source.read_at(&mut buffer, at) {
            Ok(0) if usize::try_from(at).is_ok_and(|at| at >= head.len()) => return Ok(at),
            Ok(0) => return Err(CHANGED),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("the file cannot be read"),
        };
        let part = buffer.get(..read).unwrap_or_default();
        // The part of `head` this read covers, compared byte for byte.
        let start = usize::try_from(at).unwrap_or(usize::MAX);
        if let Some(expected) = head.get(start..) {
            let compared = expected.len().min(part.len());
            if expected.get(..compared) != part.get(..compared) {
                return Err(CHANGED);
            }
        }
        at = at
            .checked_add(read as u64)
            .filter(|at| *at <= most)
            .ok_or(GREW)?;
        target.write_all(part).map_err(|error| {
            if error.kind() == io::ErrorKind::StorageFull {
                "the disk has no room for the copy"
            } else {
                "the copy cannot be written"
            }
        })?;
    }
}

/// Reads `source`'s first bytes into `head` from its start whatever its
/// offset: how many it holds, fewer for a short file or none for one that
/// cannot be read, which then matches no type.
pub(super) fn head(source: &File, head: &mut [u8]) -> usize {
    let mut filled = 0;
    while let Some(room) = head.get_mut(filled..).filter(|room| !room.is_empty()) {
        match source.read_at(room, filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return 0,
        }
    }
    filled
}

/// Removes `name` under `root`, without following a link it may be.
fn remove(root: &File, name: impl AsRef<Path>) {
    let mut budget = MAX_CLEARED;
    remove_within(root, name, &mut budget, MAX_DEPTH);
}

/// Removes `name` in `root` without following links, visiting at most
/// `budget` entries and `depth` levels; whatever is left over stays.
fn remove_within(root: &File, name: impl AsRef<Path>, budget: &mut usize, depth: usize) {
    let Some(left) = budget.checked_sub(1) else {
        return;
    };
    *budget = left;
    let path = pinned(root, name);
    let Ok(metadata) = fs::symlink_metadata(&path) else {
        return;
    };
    if !metadata.is_dir() {
        let _ = fs::remove_file(&path);
        return;
    }
    if let (Some(below), Ok(directory)) = (depth.checked_sub(1), open_directory(&path)) {
        if let Ok(entries) = fs::read_dir(pinned(&directory, "")) {
            for entry in entries.map_while(Result::ok) {
                if *budget == 0 {
                    break;
                }
                remove_within(&directory, entry.file_name(), budget, below);
            }
        }
    }
    let _ = fs::remove_dir(&path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    fn private_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("td-portal-handoff-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        root
    }

    #[test]
    fn a_name_is_one_safe_element_that_keeps_its_extension() {
        assert_eq!(file_name("/home/td/Downloads/report.pdf"), "report.pdf");
        assert_eq!(
            file_name("/tmp/td-news-digest.html (deleted)"),
            "td-news-digest.html"
        );
        assert_eq!(file_name("/x/Résumé final.pdf"), "R_sum__final.pdf");
        assert_eq!(file_name("/x/.hidden"), "_hidden");
        assert_eq!(file_name("/x/..."), "_..");
        assert_eq!(file_name(""), "file");
        assert_eq!(file_name("/"), "file");
        assert_eq!(file_name("/x/日本"), "file");
        let long = format!("/x/{}.pdf", "a".repeat(300));
        let kept = file_name(&long);
        assert_eq!(kept.len(), MAX_NAME_BYTES);
        assert!(kept.ends_with(".pdf"));
    }

    #[test]
    fn a_copy_is_the_whole_file_in_a_fresh_private_directory() {
        let root = private_root("copy");
        let source_path = root.join("source");
        fs::write(&source_path, b"attachment bytes").unwrap();
        let mut source = File::open(&source_path).unwrap();
        // The caller's offset is not the copy's start.
        let mut skip = [0u8; 4];
        source.read_exact(&mut skip).unwrap();
        let host = root.join("view");
        DirBuilder::new().mode(0o700).create(&host).unwrap();
        let mut handoff = Handoff::at(host.clone());
        let copied = handoff.copy(&source, "report.pdf", b"attachment").unwrap();
        let url = copied.url("report.pdf");
        let tail = url.strip_prefix("file:///home/td/Opened/").unwrap();
        let (directory, name) = tail.split_once('/').unwrap();
        assert_eq!(name, "report.pdf");
        let copy = host.join(directory).join(name);
        assert_eq!(fs::read(&copy).unwrap(), b"attachment bytes");
        assert_eq!(fs::metadata(&copy).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(host.join(directory)).unwrap().mode() & 0o777,
            0o700
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A file that no longer begins as it did when the request came, or
    /// that is shorter than that beginning, is refused at the copy and
    /// leaves nothing behind.
    #[test]
    fn a_copy_must_begin_with_the_head_read_at_the_request() {
        let dir = crate::temp_dir::TempDir::new("td-portal-handoff-head").unwrap();
        let root = dir.path();
        let host = root.join("view");
        DirBuilder::new().mode(0o700).create(&host).unwrap();
        let mut handoff = Handoff::at(host.clone());
        fs::write(root.join("f"), b"%PDF-1.7 body").unwrap();
        let file = File::open(root.join("f")).unwrap();
        let mut head = [0u8; 8];
        assert_eq!(super::head(&file, &mut head), 8);
        assert_eq!(&head, b"%PDF-1.7");
        assert!(handoff.copy(&file, "a.pdf", &head).is_ok());
        assert!(handoff.copy(&file, "b.pdf", b"<html>").is_err());
        assert!(handoff
            .copy(&file, "c.pdf", b"%PDF-1.7 body and more")
            .is_err());
        assert_eq!(
            fs::read_dir(&host).unwrap().count(),
            1,
            "a refused copy left a trace"
        );
    }

    #[test]
    fn only_a_regular_file_is_copied_and_the_view_must_be_private() {
        let root = private_root("refuse");
        let host = root.join("view");
        DirBuilder::new().mode(0o700).create(&host).unwrap();
        let mut handoff = Handoff::at(host.clone());
        let directory = File::open(&root).unwrap();
        assert!(handoff.copy(&directory, "x", b"").is_err());
        fs::write(root.join("f"), b"x").unwrap();
        let file = File::open(root.join("f")).unwrap();
        fs::set_permissions(&host, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(handoff.copy(&file, "x", b"x").is_err());
        fs::set_permissions(&host, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(handoff.copy(&file, "x", b"x").is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_planted_link_is_neither_followed_nor_written_through() {
        let root = private_root("link");
        let host = root.join("view");
        DirBuilder::new().mode(0o700).create(&host).unwrap();
        let elsewhere = root.join("elsewhere");
        DirBuilder::new().mode(0o700).create(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, host.join("planted")).unwrap();
        fs::write(root.join("f"), b"x").unwrap();
        let file = File::open(root.join("f")).unwrap();
        // A view that is itself a link is refused.
        let linked = root.join("linked-view");
        std::os::unix::fs::symlink(&host, &linked).unwrap();
        assert!(Handoff::at(linked).copy(&file, "x", b"x").is_err());
        let mut handoff = Handoff::at(host.clone());
        handoff.clear().unwrap();
        assert!(!host.join("planted").exists());
        assert!(fs::symlink_metadata(host.join("planted")).is_err());
        assert!(elsewhere.exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// At the size bound a file is admitted, one byte past it refused by
    /// name; the loop copies up to its own bound.
    #[test]
    fn the_size_bounds_admit_at_and_refuse_past() {
        let dir = crate::temp_dir::TempDir::new("td-portal-handoff-size").unwrap();
        let path = dir.path().join("f");
        let file = File::create_new(&path).unwrap();
        file.set_len(64 << 20).unwrap();
        assert!(on_the_loop(&file));
        file.set_len((64 << 20) + 1).unwrap();
        assert!(!on_the_loop(&file));
        file.set_len(4 << 30).unwrap();
        assert_eq!(admissible(&file), Ok(()));
        file.set_len((4 << 30) + 1).unwrap();
        assert!(admissible(&file).unwrap_err().contains("over 4 GiB"));
    }

    /// The older copies share a byte bound, and the newest stays whatever
    /// its size. A stopped copy leaves nothing.
    #[test]
    fn kept_copies_are_bounded_in_bytes_but_for_the_newest() {
        let dir = crate::temp_dir::TempDir::new("td-portal-handoff-bytes").unwrap();
        let host = dir.path().join("view");
        DirBuilder::new().mode(0o700).create(&host).unwrap();
        let mut handoff = Handoff::at(host.clone());
        let copy = |handoff: &mut Handoff, bytes: usize| {
            let path = dir.path().join("f");
            fs::write(&path, vec![7u8; bytes]).unwrap();
            let stop = AtomicBool::new(false);
            let copied = handoff
                .target()
                .fill(&File::open(&path).unwrap(), "f", b"\x07", 500, &stop)
                .unwrap();
            handoff.keep_within(&copied, 100);
            fs::read_dir(&host).unwrap().count()
        };
        assert_eq!(copy(&mut handoff, 40), 1);
        // The newest is not counted against the older ones' room.
        assert_eq!(copy(&mut handoff, 500), 2);
        // Now it is, and goes with the one before it.
        assert_eq!(copy(&mut handoff, 60), 1);
        assert_eq!(copy(&mut handoff, 40), 2);
        assert_eq!(copy(&mut handoff, 500), 3, "at the bound");
        assert_eq!(copy(&mut handoff, 1), 1);
        let source = File::open(dir.path().join("f")).unwrap();
        let stop = AtomicBool::new(true);
        let stopped = handoff.target().fill(&source, "f", b"", 500, &stop);
        assert!(stopped.is_err());
        assert_eq!(fs::read_dir(&host).unwrap().count(), 1);
    }

    /// A file its caller lengthens once the loop has begun on it is given
    /// up at the loop's bound, and leaves nothing.
    #[test]
    fn a_file_that_grows_is_not_copied_on_the_loop_past_its_bound() {
        let dir = crate::temp_dir::TempDir::new("td-portal-handoff-grown").unwrap();
        let host = dir.path().join("view");
        DirBuilder::new().mode(0o700).create(&host).unwrap();
        let mut handoff = Handoff::at(host.clone());
        let path = dir.path().join("f");
        let file = File::create_new(&path).unwrap();
        let source = File::open(&path).unwrap();
        file.set_len(LOOP_BYTES).unwrap();
        assert!(handoff.copy(&source, "f", b"").is_ok());
        file.set_len(LOOP_BYTES + 1).unwrap();
        assert_eq!(handoff.copy(&source, "f", b"").unwrap_err(), GREW);
        assert_eq!(fs::read_dir(&host).unwrap().count(), 1);
    }

    #[test]
    fn only_the_newest_copies_are_kept() {
        let root = private_root("kept");
        let host = root.join("view");
        DirBuilder::new().mode(0o700).create(&host).unwrap();
        fs::write(root.join("f"), b"x").unwrap();
        let file = File::open(root.join("f")).unwrap();
        let mut handoff = Handoff::at(host.clone());
        for _ in 0..KEPT + 3 {
            handoff.copy(&file, "x", b"x").unwrap();
        }
        assert_eq!(fs::read_dir(&host).unwrap().count(), KEPT);
        // A copy that fails leaves no directory and evicts no kept copy.
        let before: Vec<_> = handoff.kept.iter().cloned().collect();
        assert!(handoff.copy(&file, "absent/x", b"x").is_err());
        assert_eq!(handoff.kept.iter().cloned().collect::<Vec<_>>(), before);
        assert_eq!(fs::read_dir(&host).unwrap().count(), KEPT);
        // Clearing also removes a name that is not UTF-8, and stops at its
        // depth bound rather than walking a planted tree to its end.
        fs::create_dir(host.join(std::ffi::OsStr::from_bytes(b"\xff"))).unwrap();
        let deep = host.join("a/b/c/d/e/f");
        fs::create_dir_all(&deep).unwrap();
        handoff.clear().unwrap();
        assert!(deep.exists());
        assert!(!host.join(std::ffi::OsStr::from_bytes(b"\xff")).exists());
        fs::remove_dir_all(host.join("a")).unwrap();
        assert_eq!(fs::read_dir(&host).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }
}
