//! Bounded read-only snapshots. Display strings are never parsed as paths.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use td_remote::codec::{Reader, Writer};

const ENTRIES: usize = 4096;
const NAME_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub(crate) path: PathBuf,
    pub(crate) title: String,
    pub(crate) text: String,
    entries: Vec<Entry>,
    pub(crate) sort: Sort,
    pub(crate) reverse: bool,
    parent_identity: (u64, u64),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Sort {
    #[default]
    Name,
    Size,
    Modified,
}
impl Sort {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Modified => "modified",
        }
    }
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Name => Self::Size,
            Self::Size => Self::Modified,
            Self::Modified => Self::Name,
        }
    }
}

#[derive(Clone)]
struct Entry {
    delete: bool,
    name: OsString,
    kind: char,
    mode: u32,
    links: u64,
    uid: u32,
    gid: u32,
    size: u64,
    modified: (i64, i64),
    stamp: crate::files::Stamp,
}

impl Snapshot {
    /// What crosses from the machine that listed it. The text and title are
    /// made again on arrival, from these, so a far side supplies no display
    /// string; marks and sort order are the window's own.
    pub(crate) fn encode(&self, w: &mut Writer) {
        crate::remote::put_path(w, &self.path);
        w.u64(self.parent_identity.0);
        w.u64(self.parent_identity.1);
        w.count(self.entries.len());
        for entry in &self.entries {
            w.bytes(entry.name.as_bytes());
            w.u32(u32::from(entry.kind));
            w.u32(entry.mode);
            w.u64(entry.links);
            w.u32(entry.uid);
            w.u32(entry.gid);
            w.u64(entry.size);
            w.i64(entry.modified.0);
            w.i64(entry.modified.1);
            entry.stamp.encode(w);
        }
    }

    /// Holds a far side's listing to the bounds a local one meets, and each
    /// name to what a directory can hold: a name is joined to the path and
    /// sent back as one, so it may not climb out or carry a separator.
    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self, td_remote::Error> {
        let refuse = |detail: &str| td_remote::Error::Protocol(format!("a listing's {detail}"));
        let path = crate::remote::get_path(r)?;
        let parent_identity = (r.u64()?, r.u64()?);
        let count = r.count(ENTRIES)?;
        let mut entries = Vec::with_capacity(count);
        let mut names = 0usize;
        for _ in 0..count {
            let name = r.bytes(NAME_BYTES)?;
            names = names.saturating_add(name.len());
            if names > NAME_BYTES {
                return Err(refuse("names are past the bound"));
            }
            if name.is_empty()
                || matches!(name, b"." | b"..")
                || name.contains(&b'/')
                || name.contains(&0)
            {
                return Err(refuse("entry is no directory entry's name"));
            }
            let kind = char::from_u32(r.u32()?)
                .filter(|kind| "d-lbcps?".contains(*kind))
                .ok_or_else(|| refuse("entry has an unknown kind"))?;
            entries.push(Entry {
                delete: false,
                name: std::ffi::OsStr::from_bytes(name).to_os_string(),
                kind,
                mode: r.u32()?,
                links: r.u64()?,
                uid: r.u32()?,
                gid: r.u32()?,
                size: r.u64()?,
                modified: (r.i64()?, r.i64()?),
                stamp: crate::files::Stamp::decode(r)?,
            });
        }
        let title = title(&path);
        let mut snapshot = Self {
            path,
            title,
            text: String::new(),
            entries,
            sort: Sort::Name,
            reverse: false,
            parent_identity,
        };
        snapshot.arrange(Sort::Name, false);
        Ok(snapshot)
    }

    pub(crate) fn creation_source(&self) -> crate::files::DirectorySource {
        crate::files::DirectorySource::observed(self.path.clone(), self.parent_identity)
    }

    pub(crate) fn marked(&self) -> usize {
        self.entries.iter().filter(|entry| entry.delete).count()
    }

    pub(crate) fn mark(&mut self, row: usize, delete: bool) -> Result<(), String> {
        if delete && self.marked() >= 64 && !self.entries.get(row).is_some_and(|entry| entry.delete)
        {
            return Err("At most 64 deletion marks are allowed".into());
        }
        let entry = self
            .entries
            .get_mut(row)
            .ok_or("No directory entry selected")?;
        entry.delete = delete;
        self.arrange(self.sort, self.reverse);
        Ok(())
    }

    pub(crate) fn delete_plan(&self) -> Result<crate::files::DeletePlan, String> {
        let sources = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.delete)
            .filter_map(|(row, _)| self.rename_source(row))
            .collect();
        crate::files::DeletePlan::new(sources).map_err(|e| e.to_string())
    }

    pub(crate) fn copy_source(&self, row: usize) -> Option<crate::files::RenameSource> {
        if self.entries.get(row)?.kind != '-' {
            return None;
        }
        self.rename_source(row)
    }

    pub(crate) fn rename_source(&self, row: usize) -> Option<crate::files::RenameSource> {
        let entry = self.entries.get(row)?;
        Some(crate::files::RenameSource::observed(
            self.path.join(&entry.name),
            self.parent_identity,
            entry.stamp.clone(),
        ))
    }

    pub(crate) fn relocate(&mut self, path: PathBuf) {
        self.title = title(&path);
        self.path = path;
    }

    pub(crate) fn entry(&self, row: usize) -> Option<PathBuf> {
        self.entry_name(row).map(|name| self.path.join(name))
    }

    pub(crate) fn entry_name(&self, row: usize) -> Option<&std::ffi::OsStr> {
        self.entries.get(row).map(|entry| entry.name.as_os_str())
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn arrange(&mut self, sort: Sort, reverse: bool) {
        self.sort = sort;
        self.reverse = reverse;
        self.entries.sort_by(|a, b| {
            let primary = match sort {
                Sort::Name => std::cmp::Ordering::Equal,
                Sort::Size => b.size.cmp(&a.size),
                Sort::Modified => b.modified.cmp(&a.modified),
            }
            .then_with(|| a.name.as_bytes().cmp(b.name.as_bytes()));
            (a.kind != 'd').cmp(&(b.kind != 'd')).then(if reverse {
                primary.reverse()
            } else {
                primary
            })
        });
        self.text.clear();
        for entry in &self.entries {
            if !self.text.is_empty() {
                self.text.push('\n');
            }
            self.text.push_str(&format!(
                "{}{} {:>3} {:>5} {:>5} {:>10} {} ",
                if entry.delete { "D " } else { "  " },
                permissions(entry.kind, entry.mode),
                entry.links,
                entry.uid,
                entry.gid,
                entry.size,
                timestamp(entry.modified.0)
            ));
            // Display is escaped ASCII; actions retain literal OS bytes.
            for byte in entry.name.as_bytes() {
                for escaped in std::ascii::escape_default(*byte) {
                    self.text.push(char::from(escaped));
                }
            }
            if entry.kind == 'd' {
                self.text.push('/');
            }
        }
    }

    pub(crate) fn offset(&self, path: &Path) -> usize {
        if path.parent() != Some(self.path.as_path()) {
            return 0;
        }
        let Some(row) = self
            .entries
            .iter()
            .position(|entry| Some(entry.name.as_os_str()) == path.file_name())
        else {
            return 0;
        };
        self.text.lines().take(row).map(|line| line.len() + 1).sum()
    }
}

fn permissions(kind: char, mode: u32) -> String {
    let mut text = String::with_capacity(10);
    text.push(kind);
    for (shift, special, lower, upper) in [
        (6, 0o4000, 's', 'S'),
        (3, 0o2000, 's', 'S'),
        (0, 0o1000, 't', 'T'),
    ] {
        let bits = mode >> shift;
        text.push(if bits & 4 != 0 { 'r' } else { '-' });
        text.push(if bits & 2 != 0 { 'w' } else { '-' });
        text.push(match (bits & 1 != 0, mode & special != 0) {
            (true, true) => lower,
            (false, true) => upper,
            (true, false) => 'x',
            (false, false) => '-',
        });
    }
    text
}

/// A modification time to the minute in UTC, or question marks for a year
/// a four-digit field cannot show.
fn timestamp(seconds: i64) -> String {
    match td_civil::unix_to_civil_utc_checked(seconds) {
        Some(c) if (0..=9999).contains(&c.year) => {
            format!(
                "{} {:02}:{:02}Z",
                td_civil::format_ymd(&c),
                c.hour,
                c.minute
            )
        }
        _ => "????-??-?? ??:??Z".into(),
    }
}

/// None delegates to the existing regular/missing-file adapter. Final symlinks
/// are not followed, including when the caller supplied a trailing slash.
pub(crate) fn read(path: &Path) -> Result<Option<Snapshot>, String> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() || raw.len() > 4096 || raw.contains(&0) {
        return Err("Path must contain 1..=4096 non-NUL bytes".into());
    }
    let trimmed = raw.strip_suffix(b"/").map_or(raw, |_| {
        let end = raw
            .iter()
            .rposition(|byte| *byte != b'/')
            .map_or(1, |i| i + 1);
        raw.get(..end).unwrap_or(raw)
    });
    let path = Path::new(std::ffi::OsStr::from_bytes(trimmed));
    let before = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => meta,
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Cannot inspect directory: {e}")),
    };
    let path = std::fs::canonicalize(path).map_err(|e| format!("Cannot resolve directory: {e}"))?;
    if path.as_os_str().as_bytes().len() > 4096 {
        return Err("Resolved directory path exceeds 4096 bytes".into());
    }
    let mut entries = Vec::new();
    let mut names = 0usize;
    for entry in std::fs::read_dir(&path).map_err(|e| format!("Cannot list directory: {e}"))? {
        let entry = entry.map_err(|e| format!("Cannot read directory entry: {e}"))?;
        let name = entry.file_name();
        names = names
            .checked_add(name.as_bytes().len())
            .ok_or("Directory name budget exhausted")?;
        if entries.len() == ENTRIES || names > NAME_BYTES {
            return Err(
                "Directory exceeds 4096 entries or 1 MiB of names; no partial listing admitted"
                    .into(),
            );
        }
        let metadata = std::fs::symlink_metadata(entry.path())
            .map_err(|e| format!("Cannot inspect directory entry: {e}"))?;
        let kind = metadata.file_type();
        entries.push(Entry {
            delete: false,
            name,
            kind: if kind.is_dir() {
                'd'
            } else if kind.is_file() {
                '-'
            } else if kind.is_symlink() {
                'l'
            } else if kind.is_block_device() {
                'b'
            } else if kind.is_char_device() {
                'c'
            } else if kind.is_fifo() {
                'p'
            } else if kind.is_socket() {
                's'
            } else {
                '?'
            },
            mode: metadata.mode(),
            links: metadata.nlink(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            stamp: crate::files::Stamp::read(&metadata),
        });
    }
    let after = std::fs::symlink_metadata(&path).map_err(|e| format!("Directory changed: {e}"))?;
    if !after.is_dir() || (before.dev(), before.ino()) != (after.dev(), after.ino()) {
        return Err("Directory replaced during listing; retry Open".into());
    }
    let title = title(&path);
    let mut snapshot = Snapshot {
        path,
        title,
        text: String::new(),
        entries,
        sort: Sort::Name,
        reverse: false,
        parent_identity: (before.dev(), before.ino()),
    };
    snapshot.arrange(Sort::Name, false);
    Ok(Some(snapshot))
}

fn title(path: &Path) -> String {
    format!("[dir] {:?}", path.file_name().unwrap_or(path.as_os_str()))
        .chars()
        .take(80)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_special_bits_and_signed_utc_dates_are_exact() {
        assert_eq!(permissions('-', 0o4755), "-rwsr-xr-x");
        assert_eq!(permissions('d', 0o3770), "drwxrws--T");
        assert_eq!(permissions('-', 0o7000), "---S--S--T");
        assert_eq!(permissions('l', 0o777), "lrwxrwxrwx");
        assert_eq!(timestamp(0), "1970-01-01 00:00Z");
        assert_eq!(timestamp(-1), "1969-12-31 23:59Z");
        assert_eq!(timestamp(951_782_400), "2000-02-29 00:00Z");
        assert_eq!(timestamp(4_107_542_400), "2100-03-01 00:00Z");
        assert_eq!(timestamp(i64::MIN), "????-??-?? ??:??Z");
        assert_eq!(timestamp(i64::MAX), "????-??-?? ??:??Z");
    }

    #[test]
    fn metadata_rows_sort_without_parsing_names_and_keep_directories_first() {
        let stamp = crate::files::Stamp::read(&std::fs::metadata(file!()).unwrap());
        let entry = |name: &[u8], kind, size, modified| Entry {
            delete: false,
            name: std::ffi::OsStr::from_bytes(name).to_owned(),
            kind,
            mode: 0o640,
            links: 2,
            uid: 12,
            gid: 34,
            size,
            modified,
            stamp: stamp.clone(),
        };
        let mut snapshot = Snapshot {
            path: PathBuf::from("/browse"),
            title: String::new(),
            text: String::new(),
            sort: Sort::Name,
            reverse: false,
            parent_identity: (0, 0),
            entries: vec![
                entry(b"z\xff\n", '-', 99, (0, 1)),
                entry(b"a", '-', 1, (0, 2)),
                entry(b"folder", 'd', 0, (-1, 0)),
                entry(b"same", '-', 99, (0, 1)),
            ],
        };
        snapshot.arrange(Sort::Name, false);
        assert_eq!(snapshot.entry(0), Some(PathBuf::from("/browse/folder")));
        assert_eq!(snapshot.entry(1), Some(PathBuf::from("/browse/a")));
        assert!(snapshot
            .text
            .lines()
            .nth(1)
            .unwrap()
            .contains("-rw-r-----   2    12    34          1 1970-01-01 00:00Z a"));
        assert!(snapshot.text.ends_with(" z\\xff\\n"));
        snapshot.arrange(Sort::Size, false);
        assert_eq!(snapshot.entry(1), Some(PathBuf::from("/browse/same")));
        assert_eq!(snapshot.entry(3), Some(PathBuf::from("/browse/a")));
        snapshot.arrange(Sort::Modified, false);
        assert_eq!(snapshot.entry(1), Some(PathBuf::from("/browse/a")));
        snapshot.arrange(Sort::Modified, true);
        assert_eq!(snapshot.entry(0), Some(PathBuf::from("/browse/folder")));
        assert_eq!(snapshot.entry(3), Some(PathBuf::from("/browse/a")));
        let offset = snapshot.offset(Path::new("/browse/a"));
        assert!(snapshot.text.get(offset..).unwrap().ends_with(" a"));
        assert_eq!(snapshot.text.lines().count(), 4);
    }
}
