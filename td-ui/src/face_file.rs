//! The pinned faces' files: the one directory both the image and a jailed
//! program's runtime give each family (td-ui/DESIGN.md, "Delivery and trust
//! position" and "Proportional faces"), the host directories a program run
//! outside the image looks in, its styles' names, and the bounded read of
//! one of them. `pinned_face` reads the monospace family through it.

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::allocation;
use crate::font_search::{load_in, path_in, path_into, FileInfo, ReadError, Roots, Search};
use crate::sfnt::MAX_FONT_BYTES;

pub const SEARCH_DEPTH: usize = crate::font_search::SEARCH_DEPTH;
pub const SEARCH_ENTRIES: usize = crate::font_search::SEARCH_ENTRIES;

static STORAGE: allocation::Alloc = allocation::Alloc::UNLIMITED;

pub const DIR: &str = "/etc/fonts/jetbrains-mono-nerd";
/// The same directory under a host user's XDG data home, where
/// `./install-fonts` puts it.
pub const INSTALLED: &str = "fonts/jetbrains-mono-nerd";
pub const REGULAR: &str = "JetBrainsMonoNerdFontMono-Regular.ttf";
pub const BOLD: &str = "JetBrainsMonoNerdFontMono-Bold.ttf";
pub const ITALIC: &str = "JetBrainsMonoNerdFontMono-Italic.ttf";
pub const BOLD_ITALIC: &str = "JetBrainsMonoNerdFontMono-BoldItalic.ttf";
/// The proportional families' directory, Noto Sans and Noto Serif side by
/// side.
pub const NOTO_DIR: &str = "/etc/fonts/noto";
/// The same directory under a host user's XDG data home.
pub const NOTO_INSTALLED: &str = "fonts/noto";

/// One family's files: the image's directory, the same under the XDG data
/// home, and its four styles' names. The search looks for its regular
/// style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Family {
    pub dir: &'static str,
    pub installed: &'static str,
    pub regular: &'static str,
    pub bold: &'static str,
    pub italic: &'static str,
    pub bold_italic: &'static str,
}

impl Family {
    /// The monospace face every cell consumer draws with.
    pub const MONO: Family = Family {
        dir: DIR,
        installed: INSTALLED,
        regular: REGULAR,
        bold: BOLD,
        italic: ITALIC,
        bold_italic: BOLD_ITALIC,
    };
    pub const SANS: Family = Family {
        dir: NOTO_DIR,
        installed: NOTO_INSTALLED,
        regular: "NotoSans-Regular.ttf",
        bold: "NotoSans-Bold.ttf",
        italic: "NotoSans-Italic.ttf",
        bold_italic: "NotoSans-BoldItalic.ttf",
    };
    pub const SERIF: Family = Family {
        dir: NOTO_DIR,
        installed: NOTO_INSTALLED,
        regular: "NotoSerif-Regular.ttf",
        bold: "NotoSerif-Bold.ttf",
        italic: "NotoSerif-Italic.ttf",
        bold_italic: "NotoSerif-BoldItalic.ttf",
    };

    /// Where this family is looked for: `places` with its directories.
    pub fn places(
        self,
        home: Option<&OsStr>,
        data_home: Option<&OsStr>,
        data_dirs: Option<&OsStr>,
    ) -> Vec<Place> {
        family_places(self, home, data_home, data_dirs)
    }

    /// `Family::places` from this process's environment.
    pub fn host_places(self) -> Vec<Place> {
        self.places(
            std::env::var_os("HOME").as_deref(),
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            std::env::var_os("XDG_DATA_DIRS").as_deref(),
        )
    }

    /// `find` for this family's regular style.
    pub fn find(self, places: &[Place]) -> Result<PathBuf, String> {
        family_find(self, places)
    }
}

/// The environment variable whose value a program passes to `wanted`;
/// `bitmap` is the one value that changes anything.
pub const SETTING: &str = "TD_UI_FACE";
/// What a program that draws with Unifont for want of the face says to do.
pub const INSTALL_HINT: &str = "run ./install-fonts from a td checkout to install it";
/// Linux's `O_NONBLOCK` on x86-64 and aarch64: opening a FIFO for reading
/// returns at once rather than waiting for a writer.
const O_NONBLOCK: i32 = 0o4000;

/// Whether a program whose `SETTING` value is `setting` reads the face:
/// all but `bitmap` do.
pub fn wanted(setting: Option<&OsStr>) -> bool {
    setting != Some(OsStr::new("bitmap"))
}

/// A directory the search looks in, and how many levels below it.
pub type Place = crate::font_search::Place<PathBuf>;

/// Where the monospace face is looked for: `Family::MONO.places`.
pub fn places(
    home: Option<&OsStr>,
    data_home: Option<&OsStr>,
    data_dirs: Option<&OsStr>,
) -> Vec<Place> {
    Family::MONO.places(home, data_home, data_dirs)
}

/// Where `family` is looked for, in order, given `HOME`, `XDG_DATA_HOME`
/// and `XDG_DATA_DIRS`: its `dir`; its `installed` under the data home
/// (`XDG_DATA_HOME`, else `HOME/.local/share`); then, `SEARCH_DEPTH` deep,
/// the font roots: the data home's `fonts`, `HOME/.fonts`, and `fonts`
/// under each data directory (`XDG_DATA_DIRS`, else `/usr/local/share`
/// and `/usr/share`). A relative or empty `HOME` or `XDG_DATA_HOME` is
/// ignored, as is a relative entry of `XDG_DATA_DIRS`, as the XDG base
/// directory specification says; its defaults stand only for an unset or
/// empty list. A repeated place is kept once.
fn family_places(
    family: Family,
    home: Option<&OsStr>,
    data_home: Option<&OsStr>,
    data_dirs: Option<&OsStr>,
) -> Vec<Place> {
    Roots {
        home: home.map(OsStrExt::as_bytes),
        data_home: data_home.map(OsStrExt::as_bytes),
        data_dirs: data_dirs.map(OsStrExt::as_bytes),
    }
    .places_in(&STORAGE, family.dir, family.installed, |bytes| {
        PathBuf::from(OsString::from_vec(bytes))
    })
    .unwrap_or_default()
}

/// `places` from this process's environment.
pub fn host_places() -> Vec<Place> {
    Family::MONO.host_places()
}

/// The monospace face's directory: `Family::MONO.find`.
pub fn find(places: &[Place]) -> Result<PathBuf, String> {
    Family::MONO.find(places)
}

/// The first directory that holds `family`'s regular style as a regular
/// file: the places in order, each walked a level at a time, so a
/// shallower directory wins, and each level in its parents' order and then
/// name order. The walk reads at most `SEARCH_ENTRIES` directory entries in
/// all and skips hidden names, and one entry past that bound ends every
/// walk; it follows a symbolic link to a directory, as a Guix or Nix
/// profile's font directories are, the depth bounding a cycle. The answer
/// names the face's directory and nothing is read from it here.
fn family_find(family: Family, places: &[Place]) -> Result<PathBuf, String> {
    if places.is_empty() {
        return Err(String::new());
    }
    let regular = family.regular;
    let mut search = Search::new(SEARCH_ENTRIES);
    let mut candidate = Vec::new();
    for place in places {
        let bytes = allocation::copy_vec(&STORAGE, place.dir.as_os_str().as_bytes())
            .map_err(|_| String::new())?;
        let root = PathBuf::from(OsString::from_vec(bytes));
        if let Some(dir) = search
            .find_in(
                &STORAGE,
                root,
                place.depth,
                |dir| {
                    path_into(
                        &STORAGE,
                        &mut candidate,
                        dir.as_os_str().as_bytes(),
                        &[regular],
                    )?;
                    Ok(fs::metadata(OsStr::from_bytes(&candidate)).is_ok_and(|m| m.is_file()))
                },
                |dir| fs::read_dir(dir).ok(),
                |entry| Ok(subdir(entry)),
            )
            .map_err(|_| String::new())?
        {
            return Ok(dir);
        }
    }
    let missing = std::fmt::from_fn(|f| {
        write!(f, "{regular} is in none of ")?;
        for (index, place) in places.iter().enumerate() {
            if index != 0 {
                f.write_str(", ")?;
            }
            write!(f, "{}", place.dir.display())?;
        }
        if search.stopped() {
            write!(f, " (stopped after {SEARCH_ENTRIES} entries)")?;
        }
        Ok(())
    });
    Err(allocation::format_in(&STORAGE, format_args!("{missing}")).unwrap_or_default())
}

fn subdir(entry: std::io::Result<fs::DirEntry>) -> Option<PathBuf> {
    let entry = entry.ok()?;
    if entry.file_name().as_encoded_bytes().starts_with(b".") {
        return None;
    }
    let kind = entry.file_type().ok()?;
    if kind.is_dir() {
        return Some(entry.path());
    }
    if kind.is_symlink() {
        let path = entry.path();
        return path.is_dir().then_some(path);
    }
    None
}

/// The bytes of `name` in `dir`: a regular file of at most the reader's
/// bound, checked before it is opened, so a device or pipe named there is
/// refused rather than opened and an oversized file is never read, and
/// checked again once open, so a file swapped for another between the two
/// is refused too. The open does not wait, so a pipe swapped in cannot
/// hold a program's start. Errors name the path unless storage is
/// refused, which returns an empty message.
pub fn read(dir: &Path, name: &str) -> Result<Vec<u8>, String> {
    let path = path_in(&STORAGE, dir.as_os_str().as_bytes(), &[name])
        .map(|bytes| PathBuf::from(OsString::from_vec(bytes)))
        .map_err(|_| String::new())?;
    let named = |why: &dyn std::fmt::Display| {
        allocation::format_in(&STORAGE, format_args!("{}: {why}", path.display()))
            .unwrap_or_default()
    };
    let io = |why: std::io::Error| match why.raw_os_error() {
        Some(code) => named(&format_args!("os error {code}")),
        None => named(&format_args!("{:?}", why.kind())),
    };
    let info = |metadata: fs::Metadata| FileInfo {
        regular: metadata.is_file(),
        length: metadata.len(),
    };
    let mut bytes = Vec::new();
    load_in(
        &STORAGE,
        &mut bytes,
        MAX_FONT_BYTES,
        info(fs::metadata(&path).map_err(io)?),
        || {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(&path)?;
            let opened = info(file.metadata()?);
            Ok((file.take(MAX_FONT_BYTES as u64 + 1), opened))
        },
        |source, out| loop {
            match source.read(out) {
                Err(why) if why.kind() == std::io::ErrorKind::Interrupted => continue,
                result => break result,
            }
        },
    )
    .map_err(|error| match error {
        ReadError::NotRegular => named(&"not a regular file"),
        ReadError::Input(why) => io(why),
        ReadError::Limit => named(&format_args!("larger than {MAX_FONT_BYTES} bytes")),
        ReadError::Storage => String::new(),
        ReadError::InvalidCount => named(&"invalid font read count"),
    })?;
    Ok(bytes)
}
