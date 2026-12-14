//! The file a program keeps its theme in: `theme::path` from this
//! process's environment, the bounded read of the theme it names, its
//! whole replacement when the chord moves the theme on, and `Kept`, a
//! window's theme with the file it is kept in, which the widget window
//! and the programs with windows of their own hold alike.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::theme::{self, Theme, MAX_FILE_BYTES};

/// Linux's `O_NONBLOCK` on x86-64 and aarch64: opening a FIFO for reading
/// returns at once rather than waiting for a writer.
const O_NONBLOCK: i32 = 0o4000;

static STORAGE: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

fn message(args: std::fmt::Arguments<'_>) -> String {
    td_alloc::format_in(&STORAGE, args).unwrap_or_default()
}

fn notice_in(admission: &dyn td_alloc::Reservations, context: &str, why: String) -> String {
    if why.is_empty() {
        return why;
    }
    td_alloc::format_in(admission, format_args!("{context}: {why}")).unwrap_or_default()
}

/// A window's theme and the file it is kept in. `default` is `SAND`
/// with no file, which keeps nothing.
#[derive(Clone, Debug, Default)]
pub struct Kept {
    theme: Option<&'static Theme>,
    path: Option<PathBuf>,
}

impl Kept {
    /// The theme the file at `path` names, kept there from now on. No
    /// file is `SAND`; a file that cannot be read or names no theme is
    /// `SAND` too, with the reason to report, and the next choice
    /// replaces it.
    pub fn load(path: PathBuf) -> (Self, Option<String>) {
        let (theme, notice) = match read(&path) {
            Ok(theme) => (theme, None),
            Err(why) => (None, Some(notice_in(&STORAGE, "theme", why))),
        };
        (
            Self {
                theme,
                path: Some(path),
            },
            notice,
        )
    }

    /// `load` from program `app_id`'s file under this process's
    /// configuration home, or nothing kept when there is no such path.
    pub fn host(app_id: &str) -> (Self, Option<String>) {
        match host_path(app_id) {
            Some(path) => Self::load(path),
            None => (Self::default(), None),
        }
    }

    /// The theme to paint in: `SAND` until a file or a press names another.
    pub fn theme(&self) -> &'static Theme {
        self.theme.unwrap_or(&theme::SAND)
    }

    /// Moves to the next theme and writes it to the file, if any. The
    /// theme moves even when the write fails, whose reason is returned
    /// to report.
    pub fn advance(&mut self) -> Result<(), String> {
        let next = self.theme().next();
        self.theme = Some(next);
        match &self.path {
            Some(path) => {
                write(path, next).map_err(|why| notice_in(&STORAGE, "theme not kept", why))
            }
            None => Ok(()),
        }
    }
}

/// `theme::path` for `app_id` from this process's environment.
pub fn host_path(app_id: &str) -> Option<PathBuf> {
    theme::path(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        app_id,
    )
}

/// The theme the file at `path` names, or none when there is no file. A
/// regular file of at most `MAX_FILE_BYTES`, checked before it is opened
/// and again once open, as `face_file::read` checks a face; the open does
/// not wait, so a pipe named there cannot hold a program's start. A file
/// that names no theme is an error, and errors name the path.
pub fn read(path: &Path) -> Result<Option<&'static Theme>, String> {
    let named = |why: &dyn std::fmt::Display| message(format_args!("{}: {why}", path.display()));
    let io = |why| crate::io_error_in(&STORAGE, path.display(), why);
    let check = |metadata: fs::Metadata| {
        if !metadata.is_file() {
            return Err(named(&"not a regular file"));
        }
        if metadata.len() > MAX_FILE_BYTES as u64 {
            return Err(named(&format_args!("larger than {MAX_FILE_BYTES} bytes")));
        }
        Ok(())
    };
    // A file removed between the two looks is no file either.
    let absent = |why: std::io::Error| match why.kind() {
        ErrorKind::NotFound => Ok(None),
        _ => Err(io(why)),
    };
    match fs::metadata(path) {
        Err(why) => return absent(why),
        Ok(metadata) => check(metadata)?,
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
    {
        Err(why) => return absent(why),
        Ok(file) => file,
    };
    check(file.metadata().map_err(io)?)?;
    read_name(file)
        .map_err(io)?
        .map(Some)
        .ok_or_else(|| named(&"names no theme"))
}

fn read_name(file: impl Read) -> std::io::Result<Option<&'static Theme>> {
    // A file that grew after the metadata check must fail even when
    // its first MAX_FILE_BYTES are a valid name.
    let mut bytes = [0; MAX_FILE_BYTES + 1];
    let count = std::io::copy(
        &mut file.take(MAX_FILE_BYTES as u64 + 1),
        &mut bytes.as_mut_slice(),
    )?;
    Ok(bytes.get(..count as usize).and_then(theme::parse))
}

fn sibling_in(
    admission: &dyn td_alloc::Reservations,
    dir: &Path,
    name: &std::ffi::OsStr,
) -> Result<PathBuf, td_alloc::Error> {
    let root = dir.as_os_str().as_bytes();
    let separator = if root.is_empty() || root.ends_with(b"/") {
        b"".as_slice()
    } else {
        b"/".as_slice()
    };
    let parts = [root, separator, name.as_bytes(), b".new"];
    let size = parts
        .iter()
        .fold(0usize, |len, part| len.saturating_add(part.len()));
    let mut bytes = td_alloc::with_capacity_in(admission, size)?;
    for part in parts {
        td_alloc::extend_from_slice_in(admission, &mut bytes, part)?;
    }
    Ok(crate::xdg::path_buf(bytes))
}

/// Replaces the file at `path` with `theme`'s name: its directory made
/// first (mode 0700) when missing, then a sibling, the file's name and
/// `.new`, written (mode 0600), flushed and renamed over it, so a crash
/// leaves the old choice or the new one; a link at `path` is replaced,
/// not followed. The directory is locked from the sibling's removal to
/// the rename, so two instances of one program never share the one
/// sibling: a lock held elsewhere is an error at once, not a wait that
/// would hold the window. The sibling's name is fixed, so one a crash
/// left is removed next time.
pub fn write(path: &Path, theme: &Theme) -> Result<(), String> {
    let named = |why: &dyn std::fmt::Display| message(format_args!("{}: {why}", path.display()));
    let io = |why| crate::io_error_in(&STORAGE, path.display(), why);
    let dir = path.parent().ok_or_else(|| named(&"no directory"))?;
    let name = path.file_name().ok_or_else(|| named(&"no file name"))?;
    let sibling = sibling_in(&STORAGE, dir, name).map_err(|_| String::new())?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(io)?;
    // Released when the handle drops, after the rename or the cleanup.
    let lock = OpenOptions::new().read(true).open(dir).map_err(io)?;
    lock.try_lock().map_err(|why| io(why.into()))?;
    match fs::remove_file(&sibling) {
        Err(why) if why.kind() != ErrorKind::NotFound => return Err(io(why)),
        _ => {}
    }
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&sibling)?;
        theme::write_text(theme, |part| file.write_all(part.as_bytes()))?;
        file.sync_all()?;
        fs::rename(&sibling, path)
    })();
    if let Err(why) = written {
        let _ = fs::remove_file(&sibling);
        return Err(io(why));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use td_alloc::Alloc;

    #[test]
    fn refused_storage_does_not_fund_another_diagnostic() -> Result<(), td_alloc::Error> {
        let one = Alloc::new(1);
        assert!(notice_in(&one, "theme not kept", String::new()).is_empty());
        td_alloc::Reservations::admit_allocation(&one)
    }

    #[test]
    #[allow(clippy::indexing_slicing)]
    fn growth_past_a_valid_prefix_is_detected_in_fixed_storage() -> std::io::Result<()> {
        let mut bytes = [b' '; MAX_FILE_BYTES + 2];
        bytes[..4].copy_from_slice(b"moss");
        assert_eq!(read_name(&bytes[..MAX_FILE_BYTES])?, Some(&theme::MOSS));
        let mut longer = bytes.as_slice();
        assert_eq!(read_name(&mut longer)?, None);
        assert_eq!(longer.len(), 1);
        Ok(())
    }

    #[test]
    fn sibling_storage_is_admitted_before_replacement() -> Result<(), td_alloc::Error> {
        let name = OsStr::from_bytes(b"\xff.new");
        for dir in ["", "/", "/cfg", "/cfg/"] {
            let dir = Path::new(dir);
            assert!(sibling_in(&Alloc::new(0), dir, name).is_err());
            assert_eq!(
                sibling_in(&Alloc::new(1), dir, name)?,
                dir.join(OsStr::from_bytes(b"\xff.new.new"))
            );
        }
        Ok(())
    }
}
