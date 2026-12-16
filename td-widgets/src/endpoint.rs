//! Choose a Wayland endpoint from Unix environment bytes.
use td_alloc::Reservations;
use td_std::{string::String, vec::Vec};

#[derive(Debug, Eq, PartialEq)]
pub enum Endpoint {
    Inherited(i32),
    Path(Vec<u8>),
}

/// An explicit socket is authoritative. Reuse the display or runtime
/// buffer and keep non-UTF-8 path components intact.
pub fn select_in(
    admission: &dyn Reservations,
    socket: Option<&[u8]>,
    display: Option<Vec<u8>>,
    runtime: Option<Vec<u8>>,
) -> Result<Endpoint, String> {
    let error = |reason: &str| td_alloc::string_in(admission, reason).unwrap_or_default();
    if let Some(raw) = socket {
        let digits = core::str::from_utf8(raw)
            .ok()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| error("invalid WAYLAND_SOCKET"))?;
        let value = digits
            .parse::<i32>()
            .map_err(|e| td_alloc::format_in(admission, format_args!("{e}")).unwrap_or_default())?;
        if value < 3 {
            return Err(error("WAYLAND_SOCKET must name a descriptor >= 3"));
        }
        return Ok(Endpoint::Inherited(value));
    }
    let name = match display {
        Some(path) if path.is_empty() => return Err(error("empty WAYLAND_DISPLAY")),
        Some(path) if path.starts_with(b"/") => return Ok(Endpoint::Path(path)),
        relative => relative,
    };
    let mut base =
        runtime.ok_or_else(|| error("relative WAYLAND_DISPLAY requires XDG_RUNTIME_DIR"))?;
    if !base.starts_with(b"/") {
        return Err(error("XDG_RUNTIME_DIR must be absolute"));
    }
    let name = name.as_deref().unwrap_or(b"wayland-0");
    append_in(admission, &mut base, name).map_err(|_| String::new())?;
    Ok(Endpoint::Path(base))
}

pub(crate) fn append_in(
    admission: &dyn Reservations,
    base: &mut Vec<u8>,
    name: &[u8],
) -> Result<(), td_alloc::Error> {
    let separate = !base.is_empty() && !base.ends_with(b"/");
    td_alloc::reserve_vec(
        admission,
        base,
        name.len().saturating_add(usize::from(separate)),
    )?;
    if separate {
        td_alloc::push_in(admission, base, b'/')?;
    }
    td_alloc::extend_from_slice_in(admission, base, name)
}

/// Append a pool pathname. Reserve for the largest serial to reuse the
/// same pathname buffer even when the next serial grows another digit.
pub fn pool_path_in(
    admission: &dyn Reservations,
    path: &mut Vec<u8>,
    directory: &[u8],
    pid: u32,
    serial: u64,
) -> Result<(), td_alloc::Error> {
    const NAME_BYTES: usize = b".td-ui-shm-".len() + 10 + 1 + 20;
    let mut scratch = [0; NAME_BYTES];
    let name = td_alloc::format_into(&mut scratch, format_args!(".td-ui-shm-{pid}-{serial}"))
        .map_err(|_| td_alloc::Error)?;
    td_alloc::reserve_vec(
        admission,
        path,
        directory.len().saturating_add(NAME_BYTES + 1),
    )?;
    if directory.is_empty() {
        return td_alloc::extend_from_slice_in(admission, path, name.as_bytes());
    }
    td_alloc::extend_from_slice_in(admission, path, directory)?;
    append_in(admission, path, name.as_bytes())
}

#[derive(Debug, Eq, PartialEq)]
pub enum CreateError<E> {
    Open(E),
    Other(&'static str),
}

/// Each exclusive open consumes one serial. Only a name collision
/// (`Ok(None)`) permits another attempt.
pub fn create_pool_in<F, E>(
    admission: &dyn Reservations,
    directory: &[u8],
    pid: u32,
    mut serial: impl FnMut() -> Option<u64>,
    mut create: impl FnMut(&[u8]) -> Result<Option<F>, E>,
) -> Result<(Vec<u8>, F), CreateError<E>> {
    let mut path = Vec::new();
    for _ in 0..64 {
        let next = serial().ok_or(CreateError::Other("pool name counter exhausted"))?;
        path.clear();
        pool_path_in(admission, &mut path, directory, pid, next)
            .map_err(|_| CreateError::Other(""))?;
        if let Some(file) = create(&path).map_err(CreateError::Open)? {
            return Ok((path, file));
        }
    }
    Err(CreateError::Other("Wayland pool filename collision budget"))
}

/// A failed unlink leaves the empty file and its name together. The
/// name may no longer refer to that file by the next attempt.
pub struct Residual<P, F>(Option<(P, F)>);

#[derive(Debug, Eq, PartialEq)]
pub enum BackingError<P, F, E> {
    Create(CreateError<E>),
    Unlink(P, F, E),
    Size(E),
}

impl<P, F> Default for Residual<P, F> {
    fn default() -> Self {
        Self(None)
    }
}

impl<P, F> Residual<P, F> {
    pub fn retain(&mut self, path: P, file: F) {
        self.0 = Some((path, file));
    }

    /// Retry only a verified match. On an inspection error, transfer
    /// both owners to the caller's normal unlink failure path.
    pub fn take_matching<E>(
        &mut self,
        same: impl FnOnce(&P, &F) -> Result<bool, E>,
    ) -> Result<Option<(P, F)>, (P, F, E)> {
        let Some((path, file)) = self.0.take() else {
            return Ok(None);
        };
        match same(&path, &file) {
            Ok(true) => Ok(Some((path, file))),
            Ok(false) => Ok(None),
            Err(error) => Err((path, file, error)),
        }
    }

    /// Reuse a verified residual or open a fresh empty pool. Only the
    /// unlinked handle may be sized. An inspection or unlink failure
    /// preserves both owners for the caller's retry policy.
    pub fn backing<E>(
        &mut self,
        size: u64,
        same: impl FnOnce(&P, &F) -> Result<bool, E>,
        create: impl FnOnce() -> Result<(P, F), CreateError<E>>,
        unlink: impl FnOnce(&P) -> Result<(), E>,
        resize: impl FnOnce(&F, u64) -> Result<(), E>,
    ) -> Result<F, BackingError<P, F, E>> {
        let (path, file) = match self.take_matching(same) {
            Ok(Some(pair)) => pair,
            Ok(None) => create().map_err(BackingError::Create)?,
            Err((path, file, error)) => return Err(BackingError::Unlink(path, file, error)),
        };
        if let Err(error) = unlink(&path) {
            return Err(BackingError::Unlink(path, file, error));
        }
        resize(&file, size).map_err(BackingError::Size)?;
        Ok(file)
    }

    /// Best effort. Keep both owners for another try on either failure.
    pub fn cleanup<E>(
        &mut self,
        same: impl FnOnce(&P, &F) -> Result<bool, E>,
        remove: impl FnOnce(&P) -> Result<(), E>,
    ) {
        if let Some((path, file)) = &self.0 {
            match same(path, file) {
                Ok(false) => self.0 = None,
                Ok(true) if remove(path).is_ok() => self.0 = None,
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn pool_sizing_requires_a_successful_unlink_of_the_selected_file() {
        use core::cell::Cell;
        for (matched, expected) in [(true, 1), (false, 2)] {
            let mut pool = Residual::default();
            pool.retain(1, 1);
            let unlinked = Cell::new(false);
            let result = pool.backing(
                8192,
                |_, _| Ok::<_, ()>(matched),
                || Ok((2, 2)),
                |name| {
                    assert_eq!(*name, expected);
                    unlinked.set(true);
                    Ok(())
                },
                |file, size| {
                    assert!(unlinked.get());
                    assert_eq!((*file, size), (expected, 8192));
                    Ok(())
                },
            );
            assert_eq!(result, Ok(expected));
        }
    }

    #[test]
    fn failure_preserves_only_a_still_named_pool() {
        let mut pool = Residual::default();
        let mut sized = 0;
        let mut resize = |_: &u32, _| {
            sized += 1;
            Err(4)
        };
        let create = || Err(CreateError::Open(1));
        assert_eq!(
            pool.backing(1, |_, _| Ok(true), create, |_| Ok(()), &mut resize),
            Err(BackingError::Create(CreateError::Open(1)))
        );
        pool.retain(1, 1);
        assert_eq!(
            pool.backing(1, |_, _| Err(2), create, |_| Ok(()), &mut resize),
            Err(BackingError::Unlink(1, 1, 2))
        );
        pool.retain(1, 1);
        assert_eq!(
            pool.backing(1, |_, _| Ok(true), create, |_| Err(3), &mut resize),
            Err(BackingError::Unlink(1, 1, 3))
        );
        pool.retain(1, 1);
        assert_eq!(
            pool.backing(1, |_, _| Ok(true), create, |_| Ok(()), &mut resize),
            Err(BackingError::Size(4))
        );
        assert_eq!(sized, 1);
        assert!(pool.0.is_none());
    }

    #[test]
    fn residual_rechecks_identity_before_reuse_and_cleanup() {
        let mut pool = Residual::default();
        let same = |p: &u32, f: &u32| Ok::<_, u32>(p == f);
        let fail = |_: &u32, _: &u32| Err(9u32);
        let mut removed = Vec::new();
        let mut remove = |p: &u32| {
            removed.push(*p);
            Ok(())
        };
        pool.retain(1, 2);
        pool.cleanup(same, &mut remove);
        assert_eq!(pool.take_matching(fail), Ok(None));
        pool.retain(2, 3);
        assert_eq!(pool.take_matching(same), Ok(None));
        pool.retain(4, 4);
        pool.cleanup(fail, &mut remove);
        assert_eq!(pool.take_matching(fail), Err((4, 4, 9)));
        assert_eq!(pool.take_matching(same), Ok(None));
        pool.retain(5, 5);
        pool.cleanup(same, |_| Err(7));
        assert_eq!(pool.take_matching(same), Ok(Some((5, 5))));
        pool.retain(6, 6);
        pool.cleanup(same, &mut remove);
        assert_eq!(pool.take_matching(fail), Ok(None));
        assert_eq!(removed, [6]);
    }

    #[test]
    fn creation_retries_only_collisions_with_one_path_reservation() {
        let mut serials = 9..;
        let mut calls = 0;
        let result = create_pool_in(
            &Alloc::new(1),
            b"/x",
            4,
            || serials.next(),
            |path| {
                calls += 1;
                assert_eq!(path, format!("/x/.td-ui-shm-4-{}", calls + 8).as_bytes());
                Ok::<_, ()>((calls == 64).then_some(7))
            },
        );
        assert_eq!(result, Ok((b"/x/.td-ui-shm-4-72".to_vec(), 7)));
        let mut collisions = 0;
        assert_eq!(
            create_pool_in(
                &Alloc::new(1),
                b"",
                1,
                || serials.next(),
                |_| {
                    collisions += 1;
                    Ok::<Option<()>, ()>(None)
                }
            ),
            Err(CreateError::Other("Wayland pool filename collision budget"))
        );
        assert_eq!(collisions, 64);
        let unlimited = Alloc::UNLIMITED;
        let mut opens = 0;
        let mut fail = |_: &[u8]| {
            opens += 1;
            Err::<Option<()>, _>(5)
        };
        assert_eq!(
            create_pool_in(&Alloc::new(0), b"", 1, || serials.next(), &mut fail),
            Err(CreateError::Other(""))
        );
        assert_eq!(
            create_pool_in(&unlimited, b"", 1, || None, &mut fail),
            Err(CreateError::Other("pool name counter exhausted"))
        );
        assert_eq!(
            create_pool_in(&unlimited, b"", 1, || serials.next(), &mut fail),
            Err(CreateError::Open(5))
        );
        assert_eq!(opens, 1);
    }

    #[test]
    fn pool_collisions_reuse_space_across_serial_widths() {
        let mut path = Vec::new();
        let none = Alloc::new(0);
        assert!(pool_path_in(&none, &mut path, b"/x", 9, 9).is_err());
        assert!(pool_path_in(&Alloc::new(1), &mut path, b"/x", 9, 9).is_ok());
        assert_eq!(path, b"/x/.td-ui-shm-9-9");
        let longer = vec![b'a'; path.capacity() + 1];
        assert!(pool_path_in(&none, &mut path, &longer, 9, 9).is_err());
        assert_eq!(path, b"/x/.td-ui-shm-9-9");
        path.clear();
        assert!(pool_path_in(&none, &mut path, b"/x", u32::MAX, u64::MAX).is_ok());
        assert_eq!(path, b"/x/.td-ui-shm-4294967295-18446744073709551615");
        let unlimited = Alloc::UNLIMITED;
        for (dir, expected) in [
            (b"".as_slice(), b".td-ui-shm-1-2".as_slice()),
            (b"/\xff/", b"/\xff/.td-ui-shm-1-2"),
        ] {
            path.clear();
            assert!(pool_path_in(&unlimited, &mut path, dir, 1, 2).is_ok());
            assert_eq!(path, expected);
        }
    }

    #[test]
    fn explicit_socket_never_falls_through_to_a_path() {
        let none = Alloc::new(0);
        assert_eq!(
            select_in(&none, Some(b"003"), None, None),
            Ok(Endpoint::Inherited(3))
        );
        for bad in [b"2".as_slice(), b"+4", b"2147483648", b"3\xff", b""] {
            assert_eq!(
                select_in(&none, Some(bad), Some(b"/valid".to_vec()), None),
                Err(String::new())
            );
        }
    }

    #[test]
    fn paths_use_spare_capacity_and_keep_unix_bytes() {
        let none = Alloc::new(0);
        assert_eq!(
            select_in(&none, None, Some(b"/\xff".to_vec()), None),
            Ok(Endpoint::Path(b"/\xff".to_vec()))
        );
        assert_eq!(
            select_in(&none, None, None, Some(b"/".to_vec())),
            Err(String::new())
        );
        let default_path = |limit: &Alloc| select_in(limit, None, None, Some(b"/x".to_vec()));
        assert_eq!(default_path(&none), Err(String::new()));
        for limit in [Alloc::new(1), Alloc::UNLIMITED] {
            assert_eq!(
                default_path(&limit),
                Ok(Endpoint::Path(b"/x/wayland-0".to_vec()))
            );
        }
        for dir in [b"/run/x".as_slice(), b"/run/x/"] {
            let mut base = Vec::with_capacity(32);
            base.extend_from_slice(dir);
            assert_eq!(
                select_in(&none, None, Some(b"\xff/y".to_vec()), Some(base)),
                Ok(Endpoint::Path(b"/run/x/\xff/y".to_vec()))
            );
        }
    }
}
