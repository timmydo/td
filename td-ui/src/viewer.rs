//! td's PDF viewer for a program that shows or saves documents
//! (td-pdf/DESIGN.md §8.5): which documents are PDFs, where the viewer is,
//! and starting it as the opener starts a browser, never through a shell,
//! without the program's `WAYLAND_SOCKET`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The viewer's program name, beside the program that runs it.
pub const PROGRAM: &str = "td-pdf-view";

/// How much of a document the PDF test reads: its first 1024 bytes.
pub const HEAD: usize = 1024;

/// The exit status td-pdf-view ends with when it refuses a document before
/// any window (one that does not open, is encrypted, or is too large): the
/// one ending for which `open_file` hands the file back to the program.
pub const REFUSED: u8 = 2;

/// Whether a document is a PDF: declared one (`declared`, the media type
/// `application/pdf`, its type and subtype compared without case and its
/// parameters ignored, or `application/octet-stream` with a `name`
/// ending `.pdf`, without case), and holding `%PDF-` in its first
/// `HEAD` bytes of `head`. Neither alone is enough: a signature in an
/// HTML page or a text file never makes it one.
pub fn is_pdf(declared: &str, name: Option<&str>, head: &[u8]) -> bool {
    let essence = declared.split(';').next().unwrap_or("").trim();
    let named_pdf = name.is_some_and(|name| {
        name.len() >= 4
            && name
                .get(name.len() - 4..)
                .is_some_and(|end| end.eq_ignore_ascii_case(".pdf"))
    });
    let typed = essence.eq_ignore_ascii_case("application/pdf")
        || (essence.eq_ignore_ascii_case("application/octet-stream") && named_pdf);
    let head = head.get(..head.len().min(HEAD)).unwrap_or(head);
    typed && head.windows(5).any(|w| w == b"%PDF-")
}

/// The viewer beside this program's own file (`beside`), when the
/// program is not on a `WAYLAND_SOCKET` descriptor: that is its own
/// connection, which the viewer cannot share, and a `WAYLAND_DISPLAY`
/// left beside it may name no socket, or another compositor's. Without
/// one, the viewer reaches the display as td-ui does, by
/// `WAYLAND_DISPLAY` or its default. None otherwise, for the program to
/// open documents as it did before.
pub fn find() -> Option<PathBuf> {
    if std::env::var_os("WAYLAND_SOCKET").is_some() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    beside(&exe)
}

/// `PROGRAM` in the directory of the program file `exe`, when it is a
/// regular file its owner may run, owned by the program file's owner and
/// writable by no one else: so no other user who can make files there
/// (a shared or sticky directory) can plant one.
pub fn beside(exe: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let owner = std::fs::metadata(exe).ok()?.uid();
    let viewer = exe.with_file_name(PROGRAM);
    // Its own entry, not a link's target: a link planted there could
    // name any file the owner may run.
    let meta = std::fs::symlink_metadata(&viewer).ok()?;
    let mode = meta.permissions().mode();
    let trusted = meta.uid() == owner && mode & 0o022 == 0;
    (meta.is_file() && mode & 0o100 != 0 && trusted).then_some(viewer)
}

/// Why the viewer was not started.
#[derive(Debug)]
pub enum Error {
    /// The file to open was not named by an absolute path.
    NotAbsolute,
    /// Starting it failed.
    Start(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAbsolute => f.write_str("not an absolute path"),
            Self::Start(e) => write!(f, "{PROGRAM}: {e}"),
        }
    }
}

/// The viewer's process for `argument`: no shell, standard output and
/// error on `/dev/null`, without the program's `WAYLAND_SOCKET`.
fn command(viewer: &Path, argument: &Path) -> Command {
    let mut process = Command::new(viewer);
    process
        .arg(argument)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // The program's own display connection is not the viewer's.
        .env_remove("WAYLAND_SOCKET");
    process
}

/// Starts `viewer` on the file at `path`, which must be absolute, and
/// reaps it on a thread of its own, so a viewer left open never holds the
/// program's loop. Should the viewer end unsuccessfully (a document it
/// refuses: encrypted, or one that does not open), `refused` runs on that
/// thread, for the program to open the file as it did before.
pub fn open_file(
    viewer: &Path,
    path: &Path,
    refused: impl FnOnce() + Send + 'static,
) -> Result<(), Error> {
    if !path.is_absolute() {
        return Err(Error::NotAbsolute);
    }
    let mut child = command(viewer, path)
        .stdin(Stdio::null())
        .spawn()
        .map_err(Error::Start)?;
    // A thread that cannot be made leaves the viewer unreaped until this
    // process exits, and its refusal unanswered; the document is open
    // either way.
    let _ = std::thread::Builder::new().spawn(move || {
        if child
            .wait()
            .is_ok_and(|status| status.code() == Some(i32::from(REFUSED)))
        {
            refused();
        }
    });
    Ok(())
}

/// Starts `viewer` reading the document from its standard input (`-`),
/// which is piped: the caller writes the document, closes it, and reaps
/// the child, from a thread of its own.
pub fn open_stdin(viewer: &Path) -> Result<Child, Error> {
    command(viewer, Path::new("-"))
        .stdin(Stdio::piped())
        .spawn()
        .map_err(Error::Start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pdf_is_declared_one_and_signed_so() {
        let pdf = b"%PDF-1.7\n";
        assert!(is_pdf("application/pdf", None, pdf));
        assert!(is_pdf("Application/PDF; name=a.pdf", None, pdf));
        assert!(is_pdf(" application/pdf ", None, pdf));
        assert!(is_pdf("application/octet-stream", Some("A.PDF"), pdf));
        // The signature anywhere in the first 1024 bytes, after junk.
        let mut late = vec![b' '; 1000];
        late.extend_from_slice(pdf);
        assert!(is_pdf("application/pdf", None, &late));
        // Not past them.
        let mut later = vec![b' '; 1024];
        later.extend_from_slice(pdf);
        assert!(!is_pdf("application/pdf", None, &later));
        // A signature alone is never enough, nor a type alone.
        assert!(!is_pdf("text/html", None, pdf));
        assert!(!is_pdf("text/plain", Some("a.pdf"), pdf));
        assert!(!is_pdf("application/octet-stream", Some("a.txt"), pdf));
        assert!(!is_pdf("application/octet-stream", None, pdf));
        assert!(!is_pdf("application/pdf", None, b"<html>"));
        assert!(!is_pdf("application/pdfx", None, pdf));
    }

    #[test]
    fn the_viewer_is_started_without_the_programs_display_connection() {
        let process = command(Path::new("/v/td-pdf-view"), Path::new("/d/a.pdf"));
        let envs: Vec<_> = process.get_envs().collect();
        assert_eq!(envs, [(std::ffi::OsStr::new("WAYLAND_SOCKET"), None)]);
        let args: Vec<_> = process.get_args().collect();
        assert_eq!(args, [std::ffi::OsStr::new("/d/a.pdf")]);
        assert!(open_file(Path::new("/v/td-pdf-view"), Path::new("a.pdf"), || ()).is_err());
    }
}
