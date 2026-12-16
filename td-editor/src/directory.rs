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

use td_editor_model::directory::{compare, row_bound, Key, Row};
pub(crate) use td_editor_model::menu::Sort;
impl Entry {
    fn key(&self) -> Key<'_> {
        Key {
            name: self.name.as_bytes(),
            kind: self.kind,
            size: self.size,
            modified: self.modified,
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
    pub(crate) fn decode(
        r: &mut Reader<'_>,
        admission: &td_alloc::Alloc,
    ) -> Result<Result<Self, String>, td_remote::Error> {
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
        // The listing can be stale even though its accompanying edit succeeded.
        Ok(snapshot
            .arrange_in(admission, Sort::Name, false)
            .map(|()| snapshot)
            .map_err(|_| String::new()))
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
        let previous = entry.delete;
        entry.delete = delete;
        if let Err(e) = self.arrange(self.sort, self.reverse) {
            if let Some(entry) = self.entries.get_mut(row) {
                entry.delete = previous;
            }
            return Err(e);
        }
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

    pub(crate) fn arrange(&mut self, sort: Sort, reverse: bool) -> Result<(), String> {
        let a = td_alloc::Alloc::UNLIMITED;
        self.arrange_in(&a, sort, reverse)
            .map_err(|_| String::new())
    }

    fn arrange_in(
        &mut self,
        admission: &td_alloc::Alloc,
        sort: Sort,
        reverse: bool,
    ) -> Result<(), td_alloc::Error> {
        // Reserve before changing the order that actions index by row.
        let capacity = self.entries.iter().fold(0usize, |n, e| {
            n.saturating_add(row_bound(e.name.as_bytes()))
        });
        let extra = capacity.saturating_sub(self.text.len());
        td_alloc::reserve_string_in(admission, &mut self.text, extra)?;
        self.sort = sort;
        self.reverse = reverse;
        self.entries
            .sort_by(|a, b| compare(a.key(), b.key(), sort, reverse));
        self.text.clear();
        for entry in &self.entries {
            let row = Row {
                key: entry.key(),
                timestamp: timestamp(entry.modified.0),
                marked: entry.delete,
                mode: entry.mode,
                links: entry.links,
                uid: entry.uid,
                gid: entry.gid,
            };
            let sep = if self.text.is_empty() { "" } else { "\n" };
            td_alloc::write_fmt_in(admission, &mut self.text, format_args!("{sep}{row}"))
                .map_err(|_| td_alloc::Error)?;
        }
        Ok(())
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

/// A modification time to the minute in UTC, or question marks for a year
/// a four-digit field cannot show.
fn timestamp(seconds: i64) -> impl std::fmt::Display {
    std::fmt::from_fn(
        move |f| match td_civil::unix_to_civil_utc_checked(seconds) {
            Some(c) if (0..=9999).contains(&c.year) => write!(
                f,
                "{:04}-{:02}-{:02} {:02}:{:02}Z",
                c.year, c.month, c.day, c.hour, c.minute
            ),
            _ => f.write_str("????-??-?? ??:??Z"),
        },
    )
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
    snapshot.arrange(Sort::Name, false)?;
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
    use td_editor_model::directory::permissions;

    #[test]
    fn permission_special_bits_and_signed_utc_dates_are_exact() {
        assert_eq!(permissions('-', 0o4755).to_string(), "-rwsr-xr-x");
        assert_eq!(permissions('d', 0o3770).to_string(), "drwxrws--T");
        assert_eq!(permissions('-', 0o7000).to_string(), "---S--S--T");
        assert_eq!(permissions('l', 0o777).to_string(), "lrwxrwxrwx");
        assert_eq!(timestamp(0).to_string(), "1970-01-01 00:00Z");
        assert_eq!(timestamp(-1).to_string(), "1969-12-31 23:59Z");
        assert_eq!(timestamp(951_782_400).to_string(), "2000-02-29 00:00Z");
        assert_eq!(timestamp(4_107_542_400).to_string(), "2100-03-01 00:00Z");
        assert_eq!(timestamp(i64::MIN).to_string(), "????-??-?? ??:??Z");
        assert_eq!(timestamp(i64::MAX).to_string(), "????-??-?? ??:??Z");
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
        let mut refused = snapshot.clone();
        assert_eq!(
            refused.arrange_in(&td_alloc::Alloc::new(0), Sort::Size, true),
            Err(td_alloc::Error)
        );
        assert!(refused.text.is_empty());
        assert_eq!(refused.entry(0), snapshot.entry(0));
        refused
            .arrange_in(&td_alloc::Alloc::new(1), Sort::Name, false)
            .unwrap();
        snapshot.arrange(Sort::Name, false).unwrap();
        assert_eq!(refused.text, snapshot.text);
        assert_eq!(snapshot.entry(0), Some(PathBuf::from("/browse/folder")));
        assert_eq!(snapshot.entry(1), Some(PathBuf::from("/browse/a")));
        assert!(snapshot
            .text
            .lines()
            .nth(1)
            .unwrap()
            .contains("-rw-r-----   2    12    34          1 1970-01-01 00:00Z a"));
        assert!(snapshot.text.ends_with(" z\\xff\\n"));
        snapshot.arrange(Sort::Size, false).unwrap();
        assert_eq!(snapshot.entry(1), Some(PathBuf::from("/browse/same")));
        assert_eq!(snapshot.entry(3), Some(PathBuf::from("/browse/a")));
        snapshot.arrange(Sort::Modified, false).unwrap();
        assert_eq!(snapshot.entry(1), Some(PathBuf::from("/browse/a")));
        snapshot.arrange(Sort::Modified, true).unwrap();
        assert_eq!(snapshot.entry(0), Some(PathBuf::from("/browse/folder")));
        assert_eq!(snapshot.entry(3), Some(PathBuf::from("/browse/a")));
        let offset = snapshot.offset(Path::new("/browse/a"));
        assert!(snapshot.text.get(offset..).unwrap().ends_with(" a"));
        assert_eq!(snapshot.text.lines().count(), 4);
    }
}
