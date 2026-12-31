//! The digests of the messages that were read, so that a comparison that was
//! interrupted goes on where it was. A message's id never names other bytes
//! (RFC 8621 section 4.1.1), so a digest once taken stays right.

use super::ALLOC;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use td_primitives::sha::{Digest, Sha256};

pub(super) type Sum = [u8; 32];

/// A digest as text.
pub(super) struct Hex<'a>(pub &'a [u8]);

impl std::fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

fn sum(hex: &str) -> Option<Sum> {
    let mut sum = [0; 32];
    if hex.len() != 2 * sum.len() {
        return None;
    }
    for (at, byte) in sum.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(sum)
}

pub(super) fn directory() -> Result<PathBuf, String> {
    let state = td_ui::xdg::Base::State;
    let home = td_ui::xdg::from_env(state).ok_or_else(|| state.missing())?;
    under(&home, format_args!("td-mail/compare")).ok_or_else(|| {
        let odd = "XDG_STATE_HOME is not UTF-8";
        td_alloc::string_in(&ALLOC, odd).unwrap_or_default()
    })
}

fn under(directory: &Path, name: std::fmt::Arguments<'_>) -> Option<PathBuf> {
    let path = format_args!("{}/{name}", directory.to_str()?);
    td_alloc::format_in(&ALLOC, path).ok().map(PathBuf::from)
}

pub(super) fn full<E>(_: E) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

pub(super) struct Notes {
    path: PathBuf,
    file: File,
    /// By id.
    known: Vec<(String, Sum)>,
}

impl Notes {
    /// The notes of one account at one server.
    pub fn open(directory: &Path, url: &str, account: &str) -> io::Result<Self> {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700).create(directory)?;
        let mut name = Sha256::new();
        name.update(url.as_bytes());
        name.update(&[0]);
        name.update(account.as_bytes());
        let path = under(directory, format_args!("{}", Hex(&name.finalize())));
        let path = path.ok_or(io::ErrorKind::InvalidFilename)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        // Another comparison would write over what this one notes.
        file.try_lock().map_err(io::Error::from)?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        // The last line may have been cut off.
        if !text.is_empty() && !text.ends_with('\n') {
            file.write_all(b"\n")?;
        }
        let mut known = Vec::new();
        for (id, sum) in text
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter_map(|(id, hex)| Some((id, sum(hex)?)))
        {
            let id = td_alloc::string_in(&ALLOC, id).map_err(full)?;
            td_alloc::push_in(&ALLOC, &mut known, (id, sum)).map_err(full)?;
        }
        known.sort_unstable();
        Ok(Self { path, file, known })
    }

    pub fn get(&self, id: &str) -> Option<Sum> {
        let at = self
            .known
            .binary_search_by(|(known, _)| known.as_str().cmp(id));
        self.known.get(at.ok()?).map(|(_, sum)| *sum)
    }

    /// An id that is not one word would change what the file says of others:
    /// such a message is read again each time.
    pub fn add(&mut self, id: &str, sum: &Sum) -> io::Result<()> {
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Ok(());
        }
        let line =
            td_alloc::format_in(&ALLOC, format_args!("{id} {}\n", Hex(sum))).map_err(full)?;
        self.file.write_all(line.as_bytes())
    }

    pub fn remove(self) {
        let _ = std::fs::remove_file(self.path);
    }
}
