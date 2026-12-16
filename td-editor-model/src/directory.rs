//! Sort raw names independently of escaped display text.
use crate::menu::Sort;
use core::fmt::{self, Write};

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
