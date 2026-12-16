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

#[cfg(test)]
mod tests {
    use super::*;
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
