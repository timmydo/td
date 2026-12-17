//! Sort raw names independently of escaped display text.
use crate::menu::Sort;
use core::fmt::{self, Write};

pub const ENTRIES: usize = 4096;
pub const NAME_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub struct Listing {
    count: usize,
    bytes: usize,
}

impl Listing {
    pub fn admit(&mut self, name: &[u8]) -> Result<(), &'static str> {
        let total = self.bytes.saturating_add(name.len());
        if self.count >= ENTRIES || total > NAME_BYTES {
            return Err("names are past the bound");
        }
        if name.is_empty()
            || matches!(name, b"." | b"..")
            || name.contains(&b'/')
            || name.contains(&0)
        {
            return Err("entry is no directory entry's name");
        }
        self.count += 1;
        self.bytes = total;
        Ok(())
    }
}

pub fn entry_kind(value: u32) -> Option<char> {
    char::from_u32(value).filter(|kind| "d-lbcps?".contains(*kind))
}

pub fn directory_path(raw: &[u8]) -> Result<&[u8], &'static str> {
    if raw.is_empty() || raw.len() > 4096 || raw.contains(&0) {
        return Err("Path must contain 1..=4096 non-NUL bytes");
    }
    let trimmed = raw.strip_suffix(b"/").map_or(raw, |_| {
        let end = raw
            .iter()
            .rposition(|byte| *byte != b'/')
            .map_or(1, |i| i + 1);
        raw.get(..end).unwrap_or(raw)
    });

    Ok(trimmed)
}

pub struct Key<'a> {
    pub name: &'a [u8],
    pub kind: char,
    pub size: u64,
    pub modified: (i64, i64),
}

pub fn compare(a: Key<'_>, b: Key<'_>, sort: Sort, reverse: bool) -> core::cmp::Ordering {
    let primary = match sort {
        Sort::Name => core::cmp::Ordering::Equal,
        Sort::Size => b.size.cmp(&a.size),
        Sort::Modified => b.modified.cmp(&a.modified),
    }
    .then_with(|| a.name.cmp(b.name));
    (a.kind != 'd')
        .cmp(&(b.kind != 'd'))
        .then(if reverse { primary.reverse() } else { primary })
}

pub fn permissions(kind: char, mode: u32) -> impl fmt::Display {
    fmt::from_fn(move |text| {
        text.write_char(kind)?;
        for (shift, special, lower, upper) in [
            (6, 0o4000, 's', 'S'),
            (3, 0o2000, 's', 'S'),
            (0, 0o1000, 't', 'T'),
        ] {
            let bits = mode >> shift;
            text.write_char(if bits & 4 != 0 { 'r' } else { '-' })?;
            text.write_char(if bits & 2 != 0 { 'w' } else { '-' })?;
            text.write_char(match (bits & 1 != 0, mode & special != 0) {
                (true, true) => lower,
                (false, true) => upper,
                (true, false) => 'x',
                (false, false) => '-',
            })?;
        }
        Ok(())
    })
}

/// Directory listing text. File operations use the original name bytes.
pub struct Row<'a, T> {
    pub key: Key<'a>,
    pub timestamp: T,
    pub marked: bool,
    pub mode: u32,
    pub links: u64,
    pub uid: u32,
    pub gid: u32,
}

impl<T: fmt::Display> fmt::Display for Row<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}{} {:>3} {:>5} {:>5} {:>10} {} ",
            if self.marked { "D " } else { "  " },
            permissions(self.key.kind, self.mode),
            self.links,
            self.uid,
            self.gid,
            self.key.size,
            self.timestamp
        )?;
        for byte in self.key.name {
            for escaped in core::ascii::escape_default(*byte) {
                f.write_char(char::from(escaped))?;
            }
        }
        if self.key.kind == 'd' {
            f.write_char('/')?;
        }
        Ok(())
    }
}

pub trait DirectoryEntry {
    fn key(&self) -> Key<'_>;
    /// Render one allocation-free line within the name's row_bound, allowing for a separator.
    fn row(&self) -> impl fmt::Display + '_;
    fn ordinal(&self) -> usize;
    fn set_ordinal(&mut self, position: usize);
}

pub fn arrange_in(
    admission: &dyn td_alloc::Reservations,
    entries: &mut [impl DirectoryEntry],
    text: &mut td_std::string::String,
    sort: Sort,
    reverse: bool,
) -> Result<(), td_alloc::Error> {
    let capacity = entries
        .iter()
        .fold(0usize, |n, e| n.saturating_add(row_bound(e.key().name)));
    td_alloc::reserve_string_in(admission, text, capacity.saturating_sub(text.len()))?;
    // Keep equal rows in their current order without stable sort's scratch allocation.
    for (i, entry) in entries.iter_mut().enumerate() {
        entry.set_ordinal(i);
    }
    entries.sort_unstable_by(|a, b| {
        compare(a.key(), b.key(), sort, reverse).then_with(|| a.ordinal().cmp(&b.ordinal()))
    });
    text.clear();
    for entry in entries {
        let sep = if text.is_empty() { "" } else { "\n" };
        td_alloc::write_fmt_in(admission, text, format_args!("{sep}{}", entry.row()))
            .map_err(|_| td_alloc::Error)?;
    }
    Ok(())
}

/// Upper bound including the newline. The fixed part covers two mark
/// bytes, permissions, four decimal fields (20+10+10+20), six spaces,
/// a 17-byte UTC date, a directory slash and the line separator.
pub fn row_bound(name: &[u8]) -> usize {
    97usize.saturating_add(name.len().saturating_mul(4))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listings_enforce_both_limits_without_charging_rejections() {
        let mut listing = Listing::default();
        for name in [b"".as_slice(), b".", b"..", b"a/b", b"\0"] {
            assert!(listing.admit(name).is_err());
        }
        for _ in 0..ENTRIES {
            assert!(listing.admit(b"\xff").is_ok());
        }
        assert!(listing.admit(b"x").is_err());
        let mut listing = Listing::default();
        assert!(listing.admit(&vec![1; NAME_BYTES]).is_ok());
        assert!(listing.admit(b"x").is_err());
        assert_eq!(entry_kind(0xD800), None);
        assert_eq!(entry_kind(u32::from('d')), Some('d'));
        assert_eq!(directory_path(b"///"), Ok(b"/".as_slice()));
        assert_eq!(directory_path(b"dir///"), Ok(b"dir".as_slice()));
        assert!(directory_path(b"a\0").is_err());
    }

    #[test]
    fn directory_rows_escape_names_and_fit_the_bound() {
        let name = b"\xff\n";
        let row = Row {
            key: Key {
                name,
                kind: 'd',
                size: u64::MAX,
                modified: (0, 0),
            },
            timestamp: "1970-01-01 00:00Z",
            marked: true,
            mode: 0o755,
            links: u64::MAX,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let text = row.to_string();
        assert!(text.starts_with("D drwxr-xr-x "));
        assert!(text.ends_with("Z \\xff\\n/"));
        assert!(text.len() < row_bound(name));
    }
    #[test]
    fn reverse_keeps_directories_first_and_uses_unescaped_name_ties() {
        let key = |kind, name| Key {
            name,
            kind,
            size: 4,
            modified: (0, 0),
        };
        for by in [Sort::Name, Sort::Size, Sort::Modified] {
            assert!(compare(key('d', b"a"), key('-', b"b"), by, true).is_lt());
            assert!(compare(key('-', b"a"), key('-', b"\xff"), by, true).is_gt());
        }
    }
}
