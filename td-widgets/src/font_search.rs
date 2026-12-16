//! Bounded breadth-first discovery over caller-supplied directories.
use crate::allocation::{self, Reservations};
use td_std::vec::Vec;

/// An exact directory or a root to walk to the supplied depth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place<P> {
    pub dir: P,
    pub depth: usize,
}

pub const SEARCH_DEPTH: usize = 4;
pub const SEARCH_ENTRIES: usize = 16_384;

/// A Unix path with the caller's components appended. An absolute
/// component replaces the preceding path, as in Path::join.
pub fn path_in(
    admission: &dyn Reservations,
    root: &[u8],
    parts: &[&str],
) -> Result<Vec<u8>, allocation::Error> {
    let mut path = Vec::new();
    path_into(admission, &mut path, root, parts)?;
    Ok(path)
}

/// Replace the scratch path only after admitting the entire new name.
pub fn path_into(
    admission: &dyn Reservations,
    path: &mut Vec<u8>,
    root: &[u8],
    parts: &[&str],
) -> Result<(), allocation::Error> {
    let (root, parts) = parts
        .iter()
        .rposition(|s| s.starts_with('/'))
        .and_then(|index| parts.get(index..)?.split_first())
        .map_or((root, parts), |(absolute, rest)| {
            (absolute.as_bytes(), rest)
        });
    let mut size = root.len();
    let mut slash = !root.is_empty() && !root.ends_with(b"/");
    for part in parts {
        size = size
            .saturating_add(usize::from(slash))
            .saturating_add(part.len());
        slash = size > 0 && !part.is_empty() && !part.ends_with('/');
    }
    allocation::reserve_vec(admission, path, size.saturating_sub(path.len()))?;
    path.clear();
    allocation::extend_from_slice_in(admission, path, root)?;
    for part in parts {
        if !path.is_empty() && !path.ends_with(b"/") {
            allocation::push_in(admission, path, b'/')?;
        }
        allocation::extend_from_slice_in(admission, path, part.as_bytes())?;
    }
    Ok(())
}

/// Unix environment values borrowed for one search.
pub struct Roots<'a> {
    pub home: Option<&'a [u8]>,
    pub data_home: Option<&'a [u8]>,
    pub data_dirs: Option<&'a [u8]>,
}

impl Roots<'_> {
    /// Convert before de-duplication so the host's path equality applies.
    /// Return the whole list or no list on storage refusal.
    pub fn places_in<P: Eq>(
        &self,
        admission: &dyn Reservations,
        image: &str,
        installed: &str,
        mut convert: impl FnMut(Vec<u8>) -> P,
    ) -> Result<Vec<Place<P>>, allocation::Error> {
        let mut places = Vec::<Place<P>>::new();
        let mut add = |root: &[u8], parts: &[&str], depth| {
            let dir = convert(path_in(admission, root, parts)?);
            if !places.iter().any(|p| p.dir == dir) {
                allocation::push_in(admission, &mut places, Place { dir, depth })?;
            }
            Ok::<_, allocation::Error>(())
        };
        add(image.as_bytes(), &[], 0)?;
        let home = self.home.filter(|path| path.starts_with(b"/"));
        if let Some(data) = self.data_home.filter(|path| path.starts_with(b"/")) {
            add(data, &[installed], 0)?;
            add(data, &["fonts"], SEARCH_DEPTH)?;
        } else if let Some(home) = home {
            add(home, &[".local/share", installed], 0)?;
            add(home, &[".local/share", "fonts"], SEARCH_DEPTH)?;
        }
        if let Some(home) = home {
            add(home, &[".fonts"], SEARCH_DEPTH)?;
        }
        let dirs = self
            .data_dirs
            .filter(|s| !s.is_empty())
            .unwrap_or(b"/usr/local/share:/usr/share");
        for dir in dirs.split(|&b| b == b':').filter(|p| p.starts_with(b"/")) {
            add(dir, &["fonts"], SEARCH_DEPTH)?;
        }
        Ok(places)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadError<E> {
    NotRegular,
    Limit,
    Storage,
    InvalidCount,
    Input(E),
}

#[derive(Clone, Copy)]
pub struct FileInfo {
    pub regular: bool,
    pub length: u64,
}

impl FileInfo {
    pub(crate) fn checked<E>(self, limit: usize) -> Result<usize, ReadError<E>> {
        if !self.regular {
            return Err(ReadError::NotRegular);
        }
        usize::try_from(self.length)
            .ok()
            .filter(|&n| n <= limit)
            .ok_or(ReadError::Limit)
    }
}

/// Check the path before opening and the descriptor before reading.
/// Append the complete file, preserving the original prefix on failure.
pub fn load_in<F, E>(
    admission: &dyn Reservations,
    bytes: &mut Vec<u8>,
    limit: usize,
    named: FileInfo,
    open: impl FnOnce() -> Result<(F, FileInfo), E>,
    mut read: impl FnMut(&mut F, &mut [u8]) -> Result<usize, E>,
) -> Result<(), ReadError<E>> {
    let start = bytes.len();
    let end = start.saturating_add(limit);
    named.checked(limit)?;
    let (mut file, opened) = open().map_err(ReadError::Input)?;
    let hint = opened.checked(limit)?;
    allocation::reserve_vec_exact(admission, bytes, hint).map_err(|_| ReadError::Storage)?;
    let result = fill(admission, bytes, end, |out| read(&mut file, out));
    if result.is_err() {
        bytes.truncate(start);
    }
    result
}

/// Read at most one byte past the limit even if the size changes.
fn fill<E>(
    admission: &dyn Reservations,
    bytes: &mut Vec<u8>,
    limit: usize,
    mut read: impl FnMut(&mut [u8]) -> Result<usize, E>,
) -> Result<(), ReadError<E>> {
    let mut chunk = [0; 8192];
    loop {
        let left = limit - bytes.len();
        let ask = chunk.len().min(left.saturating_add(1));
        let buf = chunk.get_mut(..ask).ok_or(ReadError::InvalidCount)?;
        let count = read(buf).map_err(ReadError::Input)?;
        if count == 0 {
            return Ok(());
        }
        let data = buf.get(..count).ok_or(ReadError::InvalidCount)?;
        if count > left {
            return Err(ReadError::Limit);
        }
        let end = bytes.len().checked_add(count).ok_or(ReadError::Storage)?;
        if end > bytes.capacity() {
            let size = bytes.capacity().saturating_mul(2).max(end).min(limit);
            let growth = size - bytes.len();
            allocation::reserve_vec_exact(admission, bytes, growth)
                .map_err(|_| ReadError::Storage)?;
        }
        allocation::extend_from_slice_in(admission, bytes, data).map_err(|_| ReadError::Storage)?;
    }
}

/// Entry accounting spans all places. The caller can still probe an
/// exact directory after the first entry past the limit stopped listing.
pub struct Search<P> {
    remaining: Option<usize>,
    level: Vec<P>,
    next: Vec<P>,
}

impl<P: Ord> Search<P> {
    pub fn new(entries: usize) -> Self {
        Self {
            remaining: Some(entries),
            level: Vec::new(),
            next: Vec::new(),
        }
    }

    pub fn stopped(&self) -> bool {
        self.remaining.is_none()
    }

    /// Finish a whole level before testing the directories it yielded.
    /// Sort each parent's children separately, preserving parent order.
    /// Even an unreadable or hidden entry consumes one unit.
    pub fn find_in<I: Iterator>(
        &mut self,
        admission: &dyn Reservations,
        root: P,
        depth: usize,
        mut contains: impl FnMut(&P) -> Result<bool, allocation::Error>,
        mut list: impl FnMut(&P) -> Option<I>,
        mut directory: impl FnMut(I::Item) -> Result<Option<P>, allocation::Error>,
    ) -> Result<Option<P>, allocation::Error> {
        if contains(&root)? {
            return Ok(Some(root));
        }
        if depth == 0 || self.stopped() {
            return Ok(None);
        }
        self.level.clear();
        allocation::push_in(admission, &mut self.level, root)?;
        for _ in 0..depth {
            self.next.clear();
            for parent in &self.level {
                let Some(entries) = list(parent) else {
                    continue;
                };
                let begin = self.next.len();
                for entry in entries {
                    self.remaining = self.remaining.and_then(|n| n.checked_sub(1));
                    if self.stopped() {
                        return Ok(None);
                    }
                    if let Some(child) = directory(entry)? {
                        allocation::push_in(admission, &mut self.next, child)?;
                    }
                }
                if let Some(children) = self.next.get_mut(begin..) {
                    children.sort_unstable();
                }
            }
            if self.next.is_empty() {
                break;
            }
            for (index, path) in self.next.iter().enumerate() {
                if contains(path)? {
                    return Ok(self.next.drain(index..).next());
                }
            }
            core::mem::swap(&mut self.level, &mut self.next);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use allocation::{Alloc, Error};
    fn read_in<E>(
        a: &dyn Reservations,
        hint: usize,
        limit: usize,
        mut read: impl FnMut(&mut [u8]) -> Result<usize, E>,
    ) -> Result<Vec<u8>, ReadError<E>> {
        let info = FileInfo {
            regular: true,
            length: hint as u64,
        };
        let mut bytes = Vec::new();
        load_in(
            a,
            &mut bytes,
            limit,
            info,
            || Ok(((), info)),
            |_, out| read(out),
        )?;
        Ok(bytes)
    }

    #[test]
    fn both_checks_precede_reading_and_failure_preserves_the_prefix() {
        let good = FileInfo {
            regular: true,
            length: 2,
        };
        let mut scratch = Vec::with_capacity(4);
        scratch.extend_from_slice(&[1, 2]);
        let a = Alloc::new(0);
        for (bad, error) in [
            (
                FileInfo {
                    regular: false,
                    ..good
                },
                ReadError::NotRegular,
            ),
            (
                FileInfo {
                    length: u64::MAX,
                    ..good
                },
                ReadError::Limit,
            ),
        ] {
            let mut opened = false;
            let result = load_in(
                &a,
                &mut scratch,
                2,
                bad,
                || {
                    opened = true;
                    Ok(((), good))
                },
                |_, _| Err(()),
            );
            assert_eq!(result.as_ref(), Err(&error));
            assert!(!opened);
            assert_eq!(
                load_in(&a, &mut scratch, 2, good, || Ok(((), bad)), |_, _| Err(())),
                Err(error)
            );
            assert_eq!(scratch, [1, 2]);
        }
        let mut first = true;
        let result = load_in(
            &a,
            &mut scratch,
            2,
            good,
            || Ok(((), good)),
            |_, _| {
                if core::mem::take(&mut first) {
                    Ok(2)
                } else {
                    Err(())
                }
            },
        );
        assert_eq!(result, Err(ReadError::Input(())));
        assert_eq!(scratch, [1, 2]);
    }

    #[test]
    fn read_limits_exclude_the_prefix() {
        let info = FileInfo {
            regular: true,
            length: 0,
        };
        let run = |a: &Alloc| {
            let mut out = vec![8];
            let mut part = 0;
            let result = load_in(
                a,
                &mut out,
                4,
                info,
                || Ok(((), info)),
                |_, buf| {
                    if part == 4 {
                        return Ok::<_, ()>(0);
                    }
                    part += 1;
                    if let Some(first) = buf.first_mut() {
                        *first = part;
                    }
                    Ok(1)
                },
            );
            if result.is_err() {
                assert_eq!(out, [8]);
            } else {
                assert_eq!(out, [8, 1, 2, 3, 4]);
            }
            result
        };
        let mut succeeded = false;
        for n in 0..16 {
            match run(&Alloc::new(n)) {
                Err(ReadError::Storage) => continue,
                result => {
                    assert_eq!(result, Ok(()));
                    succeeded = n > 0;
                    break;
                }
            }
        }
        assert!(succeeded);
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(run(&unlimited), Ok(()));
    }

    #[test]
    fn reads_enforce_the_limit_even_when_the_hint_is_stale() {
        let unlimited = Alloc::UNLIMITED;
        let mut consumed = 0;
        let grown = read_in(&unlimited, 1, 8, |out| {
            consumed += out.len();
            Ok::<_, ()>(out.len())
        });
        assert_eq!(grown, Err(ReadError::Limit));
        assert_eq!(consumed, 9);
        assert_eq!(
            read_in(&unlimited, 9, 8, |_| Err("read")),
            Err(ReadError::Limit)
        );
        assert_eq!(
            read_in(&Alloc::new(0), 8, 8, |_| Err("read")),
            Err(ReadError::Storage)
        );
        assert_eq!(
            read_in(&unlimited, 0, 8, |_| Ok::<_, ()>(10)),
            Err(ReadError::InvalidCount)
        );
        let mut first = true;
        assert_eq!(
            read_in(&unlimited, 4, 8, |_| {
                if core::mem::take(&mut first) {
                    Ok(1)
                } else {
                    Err("late")
                }
            }),
            Err(ReadError::Input("late"))
        );
    }

    #[test]
    fn multiple_chunks_require_eof_at_the_exact_limit() {
        const LIMIT: usize = 2 * 8192 + 11;
        for extra in [0, 1] {
            let mut available = LIMIT + extra;
            let mut calls = 0;
            let result = read_in(&Alloc::new(1), LIMIT, LIMIT, |out| {
                calls += 1;
                let count = out.len().min(available);
                available -= count;
                Ok::<_, ()>(count)
            });
            assert_eq!(available, 0);
            if extra == 0 {
                assert_eq!(calls, 4);
                assert_eq!(result.map(|v| v.len()), Ok(LIMIT));
            } else {
                assert_eq!(result, Err(ReadError::Limit));
            }
        }
    }

    #[test]
    fn reads_admit_growth_and_keep_only_the_complete_input() -> Result<(), Error> {
        let read = |policy: &Alloc, hint| {
            let mut source = b"test font bytes".iter();
            read_in(policy, hint, 16, |out| {
                let Some(next) = source.next() else {
                    return Ok::<_, Error>(0);
                };
                *out.first_mut().ok_or(Error)? = *next;
                Ok(1)
            })
        };
        assert_eq!(
            read(&Alloc::new(1), 16).as_deref(),
            Ok(b"test font bytes".as_slice())
        );
        for n in 0..=16 {
            match read(&Alloc::new(n), 1) {
                Err(ReadError::Storage) => continue,
                Err(_) => return Err(Error),
                Ok(data) => {
                    assert!(n > 1);
                    assert_eq!(data, b"test font bytes");
                    let unlimited = Alloc::UNLIMITED;
                    assert_eq!(read(&unlimited, 1), Ok(data));
                    return Ok(());
                }
            }
        }
        Err(Error)
    }

    #[test]
    fn candidate_reuses_exact_capacity_and_retains_its_name_on_refusal() -> Result<(), Error> {
        let none = Alloc::new(0);
        let mut name = b"/x/first".to_vec();
        let long = vec![b'x'; name.capacity() + 1];
        assert!(path_into(&none, &mut name, &long, &["file"]).is_err());
        assert_eq!(name, b"/x/first");
        path_into(&none, &mut name, b"/y/", &["other"])?;
        assert_eq!(name, b"/y/other");
        path_into(&none, &mut name, &long, &["/r", "", "x"])?;
        assert_eq!(name, b"/r/x");
        Ok(())
    }

    #[test]
    fn locations_preserve_bytes_and_the_first_depth_and_never_return_a_prefix() -> Result<(), Error>
    {
        let roots = Roots {
            home: Some(b"/h/\xff/"),
            data_home: Some(b"relative"),
            data_dirs: Some(b":relative:/image:/data/:/data"),
        };
        let places = |n| roots.places_in(&Alloc::new(n), "/image/fonts", "fonts/mono", |p| p);
        let all = places(usize::MAX)?;
        let names: Vec<_> = all.iter().map(|p| (p.dir.as_slice(), p.depth)).collect();
        assert_eq!(
            names,
            [
                (b"/image/fonts".as_slice(), 0),
                (b"/h/\xff/.local/share/fonts/mono", 0),
                (b"/h/\xff/.local/share/fonts", SEARCH_DEPTH),
                (b"/h/\xff/.fonts", SEARCH_DEPTH),
                (b"/data/fonts", SEARCH_DEPTH),
            ]
        );
        let mut attempts = 0;
        while attempts < 32 {
            match places(attempts) {
                Err(Error) => attempts += 1,
                Ok(actual) => {
                    assert_eq!(actual, all);
                    assert!(attempts >= all.len());
                    assert_eq!(places(usize::MAX)?, all);
                    return Ok(());
                }
            }
        }
        Err(Error)
    }

    #[test]
    fn a_nonempty_relative_list_never_installs_default_roots() -> Result<(), Error> {
        let roots = Roots {
            home: None,
            data_home: None,
            data_dirs: Some(b":rel:"),
        };
        let places = roots.places_in(&Alloc::new(2), "/image", "fonts/mono", |p| p)?;
        assert_eq!(places.len(), 1);
        Ok(())
    }

    #[test]
    fn a_whole_level_is_sorted_per_parent_before_matching() -> Result<(), Error> {
        for order in [[2, 1], [1, 2]] {
            let mut search = Search::new(6);
            let found = search.find_in(
                &Alloc::new(8),
                0,
                2,
                |p| Ok(*p >= 3),
                |p| match p {
                    0 => Some(order.into_iter()),
                    1 => Some([6, 5].into_iter()),
                    2 => Some([4, 3].into_iter()),
                    _ => None,
                },
                |entry| Ok(Some(entry)),
            )?;
            assert_eq!(found, Some(5));
            assert!(!search.stopped());
        }
        Ok(())
    }

    #[test]
    fn excess_entries_discard_the_level_but_leave_exact_probes() -> Result<(), Error> {
        let mut search = Search::new(2);
        let mut inspected = 0;
        let found = search.find_in(
            &Alloc::new(2),
            0,
            1,
            |p| Ok(*p != 0),
            |_| Some([Some(1), None, Some(2)].into_iter()),
            |entry| {
                inspected += 1;
                Ok(entry)
            },
        )?;
        assert_eq!((found, inspected, search.stopped()), (None, 2, true));
        let none = Alloc::new(0);
        for root in [3, 4] {
            assert_eq!(
                search.find_in(
                    &none,
                    root,
                    1,
                    |p| Ok(*p == 4),
                    |_| {
                        inspected += 1;
                        Some(core::iter::empty())
                    },
                    |p| Ok(Some(p))
                )?,
                (root == 4).then_some(4)
            );
        }
        assert_eq!(inspected, 2);
        Ok(())
    }

    #[test]
    fn a_refused_level_never_returns_a_partial_match() -> Result<(), Error> {
        let walk = |admission: &Alloc, seen: &mut usize| {
            Search::new(128).find_in(
                admission,
                0,
                1,
                |p| Ok(*p == 1),
                |_| Some(1..=128),
                |p| {
                    *seen += 1;
                    Ok(Some(p))
                },
            )
        };
        let mut refused_after_first = false;
        for attempts in 0..=130 {
            let mut seen = 0;
            match walk(&Alloc::new(attempts), &mut seen) {
                Err(Error) => refused_after_first |= seen > 1,
                Ok(found) => {
                    assert!(refused_after_first);
                    assert_eq!((found, seen), (Some(1), 128));
                    let unlimited = Alloc::UNLIMITED;
                    assert_eq!(walk(&unlimited, &mut 0)?, found);
                    return Ok(());
                }
            }
        }
        Err(Error)
    }
}
