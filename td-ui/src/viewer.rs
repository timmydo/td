//! td's PDF viewer for a program that shows or saves documents
//! (td-pdf/DESIGN.md §8.5): which documents are PDFs, where the viewer is,
//! and starting it as the opener starts a browser, never through a shell,
//! without the program's `WAYLAND_SOCKET`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub use td_widgets::viewer::{is_pdf, HEAD, PROGRAM, REFUSED};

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
    td_widgets::viewer::suitable(owner, meta.uid(), meta.is_file(), mode).then_some(viewer)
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
            .is_ok_and(|status| td_widgets::viewer::refused(status.code()))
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
    fn the_viewer_is_started_without_the_programs_display_connection() {
        let process = command(Path::new("/v/td-pdf-view"), Path::new("/d/a.pdf"));
        let envs: Vec<_> = process.get_envs().collect();
        assert_eq!(envs, [(std::ffi::OsStr::new("WAYLAND_SOCKET"), None)]);
        let args: Vec<_> = process.get_args().collect();
        assert_eq!(args, [std::ffi::OsStr::new("/d/a.pdf")]);
        assert!(open_file(Path::new("/v/td-pdf-view"), Path::new("a.pdf"), || ()).is_err());
    }
}
