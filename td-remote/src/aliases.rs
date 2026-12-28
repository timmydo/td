//! The literal `Host` names in a person's own ssh configuration. Only names
//! are taken: no include is followed, nothing is resolved and no ssh runs.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// td-ssh's own bound on a configuration file.
pub const MAX_CONFIG: u64 = 1024 * 1024;

/// Why a configuration was not read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unread {
    Missing,
    /// Not the caller's or root's, or writable by others.
    Unsafe,
    TooLong,
    /// Not a regular file, not UTF-8, or it changed or failed while read.
    Unreadable,
}

/// Whether ssh would take a file or directory as the caller's own.
pub fn owned(meta: &std::fs::Metadata) -> bool {
    let caller = std::fs::metadata("/proc/self").map(|own| own.uid());
    (meta.uid() == 0 || caller.is_ok_and(|uid| meta.uid() == uid)) && meta.mode() & 0o022 == 0
}

/// An open configuration, ready to be read into the caller's `size` bytes.
#[derive(Debug)]
pub struct Config {
    file: File,
    size: usize,
}

impl Config {
    /// Opens the regular file at `path`, which is not followed if it is a link.
    pub fn open(path: &Path) -> Result<Self, Unread> {
        let (file, meta) = td_fs::open_real_file(path, "SSH configuration").map_err(|error| {
            match error.kind() {
                ErrorKind::NotFound => Unread::Missing,
                _ => Unread::Unreadable,
            }
        })?;
        if !owned(&meta) {
            return Err(Unread::Unsafe);
        }
        if meta.len() > MAX_CONFIG {
            return Err(Unread::TooLong);
        }
        let size = usize::try_from(meta.len()).map_err(|_| Unread::TooLong)?;
        Ok(Self { file, size })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// The whole text, in `bytes`, which must be `size` long.
    pub fn read(mut self, bytes: &mut [u8]) -> Result<&str, Unread> {
        if bytes.len() != self.size {
            return Err(Unread::Unreadable);
        }
        let grew = self
            .file
            .read_exact(bytes)
            .and_then(|()| self.file.read(&mut [0]));
        if !matches!(grew, Ok(0)) {
            return Err(Unread::Unreadable);
        }
        std::str::from_utf8(bytes).map_err(|_| Unread::Unreadable)
    }
}

/// The names `config` writes out on its `Host` lines: patterns, negations and
/// names of other characters than letters, digits and `. - _` are none.
pub fn aliases(config: &str) -> impl Iterator<Item = &str> {
    config.lines().flat_map(on_line)
}

fn on_line(line: &str) -> impl Iterator<Item = &str> {
    let line = line.trim();
    let value = line
        .split_at_checked(4)
        .filter(|(key, rest)| {
            key.eq_ignore_ascii_case("Host") && rest.starts_with([' ', '\t', '='])
        })
        .map(|(_, rest)| rest.trim_start())
        .unwrap_or_default();
    let value = value.strip_prefix('=').unwrap_or(value);
    // Keep a quoted token together even if it contains spaces.
    let mut quoted = false;
    value
        .split(move |c: char| {
            if c == '"' {
                quoted = !quoted;
            }
            !quoted && c.is_ascii_whitespace()
        })
        .take_while(|word| !word.starts_with('#'))
        .filter_map(|word| {
            let name = word
                .strip_prefix('"')
                .and_then(|w| w.strip_suffix('"'))
                .unwrap_or(word);
            (name.len() <= 255
                && name
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
            .then_some(name)
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn only_names_written_out_on_a_host_line_are_aliases() {
        let config = "hOsT = td-forge \"td_forge\" *.test !private -option # comment\n HostName private.example\n User root\n IdentityFile /secret\n ProxyCommand echo Host secret\nHost=office\nHost \"has spaces\"\nHost *\n#Host gone\nHosts other\n";
        assert_eq!(
            aliases(config).collect::<Vec<_>>(),
            ["td-forge", "td_forge", "office"]
        );
    }

    #[test]
    fn a_configuration_is_the_caller_s_own_bounded_regular_file() {
        let root = td_fs::TempDir::new("td-remote-aliases").unwrap();
        let path = root.path().join("config");
        let read = |path: &Path| {
            let config = Config::open(path)?;
            let mut bytes = vec![0; config.size()];
            config.read(&mut bytes).map(str::to_string)
        };
        let mode = |bits| fs::set_permissions(&path, fs::Permissions::from_mode(bits)).unwrap();
        assert_eq!(read(&path), Err(Unread::Missing));
        fs::write(&path, "Host example\n").unwrap();
        mode(0o600);
        assert_eq!(read(&path).unwrap(), "Host example\n");
        // A buffer of another length is refused before anything is read.
        for other in [12, 14] {
            let mut bytes = vec![0; other];
            let config = Config::open(&path).unwrap();
            assert_eq!(config.read(&mut bytes), Err(Unread::Unreadable));
            assert!(bytes.iter().all(|byte| *byte == 0));
        }
        for shared in [0o620, 0o602] {
            mode(shared);
            assert_eq!(read(&path), Err(Unread::Unsafe));
        }
        mode(0o600);
        let link = root.path().join("link");
        symlink("config", &link).unwrap();
        assert_eq!(read(&link), Err(Unread::Unreadable));
        assert_eq!(read(root.path()), Err(Unread::Unreadable));
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_len(MAX_CONFIG).unwrap();
        assert_eq!(read(&path).unwrap().len() as u64, MAX_CONFIG);
        file.set_len(MAX_CONFIG + 1).unwrap();
        assert_eq!(read(&path), Err(Unread::TooLong));
        fs::write(&path, b"Host \xff\n").unwrap();
        assert_eq!(read(&path), Err(Unread::Unreadable));
        fs::write(&path, "Host example\n").unwrap();
        let config = Config::open(&path).unwrap();
        let mut bytes = vec![0; config.size()];
        fs::write(&path, "Host example\nHost more\n").unwrap();
        assert_eq!(config.read(&mut bytes), Err(Unread::Unreadable));
    }
}
