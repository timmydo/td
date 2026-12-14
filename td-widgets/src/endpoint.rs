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

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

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
