//! Byte-level admission for the private control listener.
pub const PATH_BYTES: usize = 107;
pub const NAME_BYTES: usize = 80;
pub const STATUS_BYTES: usize = 64 * 1024;
pub const UID_BYTES: usize = 11;

/// Check the requested address and borrow its final component. The host
/// separately walks and validates the parent directories.
pub fn socket_name(raw: &[u8]) -> Option<&[u8]> {
    if !raw.starts_with(b"/") || raw.len() > PATH_BYTES || raw.contains(&0) {
        return None;
    }
    let leaf = raw.rsplit(|b| *b == b'/').next()?;
    (leaf.len() <= NAME_BYTES && component(leaf)).then_some(leaf)
}

fn component(bytes: &[u8]) -> bool {
    !matches!(bytes, b"" | b"." | b"..") && !bytes.contains(&0) && !bytes.contains(&b'/')
}

// Walking a parent can require a longer component than the socket name.
const CAPACITY: usize = b"/proc/self/fd/".len() + 10 + 1 + PATH_BYTES;

#[derive(Debug)]
pub struct DescriptorPath {
    bytes: [u8; CAPACITY],
    len: usize,
}

impl DescriptorPath {
    /// A procfs descriptor link, optionally followed by one literal component.
    pub fn new(fd: i32, child: Option<&[u8]>) -> Option<Self> {
        let fd = u32::try_from(fd).ok()?;
        let mut bytes = [0; CAPACITY];
        let mut len = td_alloc::format_into(&mut bytes, format_args!("/proc/self/fd/{fd}"))
            .ok()?
            .len();
        if let Some(name) = child {
            if name.len() > PATH_BYTES || !component(name) {
                return None;
            }
            *bytes.get_mut(len)? = b'/';
            len += 1;
            bytes.get_mut(len..len + name.len())?.copy_from_slice(name);
            len += name.len();
        }
        Some(Self { bytes, len })
    }

    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordError {
    Invalid(&'static str),
    Denied(&'static str),
}

use RecordError::{Denied, Invalid};

pub fn overflow_uid(bytes: &[u8]) -> Result<u32, RecordError> {
    if bytes.len() > UID_BYTES {
        return Err(Invalid("overflow UID record exceeds 11 bytes"));
    }
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let value = core::str::from_utf8(bytes).map_err(|_| Invalid("invalid overflow UID"))?;
    u32::try_from(crate::control::decimal(value).map_err(|_| Invalid("invalid overflow UID"))?)
        .map_err(|_| Invalid("overflow UID is out of range"))
}

pub fn unambiguous_uid(uid: u32, overflow: u32) -> Result<u32, RecordError> {
    if overflow == uid || overflow == 0 {
        return Err(Denied(
            "overflow UID aliases a trusted owner; control socket ownership is ambiguous",
        ));
    }
    Ok(uid)
}

pub fn status_uid(bytes: &[u8]) -> Result<u32, RecordError> {
    if bytes.len() > STATUS_BYTES {
        return Err(Invalid("process status exceeds 64 KiB"));
    }
    let mut found = None;
    for line in bytes.split(|b| *b == b'\n') {
        let Some(fields) = line.strip_prefix(b"Uid:") else {
            continue;
        };
        if found.is_some() {
            return Err(Invalid("duplicate process UID record"));
        }
        let fields =
            core::str::from_utf8(fields).map_err(|_| Invalid("invalid process UID record"))?;
        let mut ids = fields.split_ascii_whitespace();
        let first = ids.next().ok_or(Invalid("missing process UID"))?;
        let uid = u32::try_from(
            crate::control::decimal(first).map_err(|_| Invalid("invalid process UID"))?,
        )
        .map_err(|_| Invalid("process UID overflow"))?;
        for _ in 0..3 {
            let id = ids.next().ok_or(Invalid("short process UID record"))?;
            if crate::control::decimal(id).map_err(|_| Invalid("invalid process UID"))?
                != u64::from(uid)
            {
                return Err(Denied("mixed process credentials refuse a control socket"));
            }
        }
        if ids.next().is_some() {
            return Err(Invalid("extra process UID fields"));
        }
        found = Some(uid);
    }
    found.ok_or(Invalid("process UID record missing"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn addresses_preserve_raw_names_and_limit_each_part() {
        assert_eq!(socket_name(b"//a/./b//\xff"), Some(b"\xff".as_slice()));
        for path in [
            b"file".as_slice(),
            b"/",
            b"/a/.",
            b"/a/..",
            b"/a/",
            b"/a\0/x",
        ] {
            assert_eq!(socket_name(path), None);
        }
        let mut raw = vec![b'/'; PATH_BYTES - NAME_BYTES];
        raw.extend([b'x'; NAME_BYTES]);
        assert_eq!(socket_name(&raw), Some([b'x'; NAME_BYTES].as_slice()));
        raw.insert(0, b'/');
        assert_eq!(socket_name(&raw), None);
        assert_eq!(
            socket_name(format!("/{}", "x".repeat(NAME_BYTES + 1)).as_bytes()),
            None
        );
    }

    #[test]
    fn descriptor_links_hold_the_longest_address_and_one_literal_component() {
        let path = DescriptorPath::new(i32::MAX, Some(&[0xff; NAME_BYTES])).unwrap();
        let name = path
            .bytes()
            .strip_prefix(b"/proc/self/fd/2147483647/")
            .unwrap();
        assert_eq!(name, [0xff; NAME_BYTES]);
        assert!(path.bytes().len() <= PATH_BYTES);
        assert!(DescriptorPath::new(i32::MAX, Some(&[b'x'; PATH_BYTES])).is_some());
        assert!(DescriptorPath::new(1, Some(&[b'x'; PATH_BYTES + 1])).is_none());
        assert_eq!(
            DescriptorPath::new(0, None).unwrap().bytes(),
            b"/proc/self/fd/0"
        );
        assert!(DescriptorPath::new(-1, None).is_none());
        for part in [b"".as_slice(), b".", b"..", b"a/b", b"/abs", b"a\0"] {
            assert!(DescriptorPath::new(3, Some(part)).is_none());
        }
    }

    #[test]
    fn overflow_uid_parsing_and_trusted_owner_collisions_refuse() {
        assert_eq!(overflow_uid(b"65534\n").unwrap(), 65534);
        assert_eq!(overflow_uid(b"4294967295\n").unwrap(), u32::MAX);
        assert_eq!(overflow_uid(b"0").unwrap(), 0);
        for value in [
            b"".as_slice(),
            b"\n",
            b"-1\n",
            b"+1\n",
            b" 1\n",
            b"1 \n",
            b"1\n\n",
            b"1\t2\n",
            b"4294967296\n",
            b"000000000000",
            b"\xff\n",
        ] {
            assert!(overflow_uid(value).is_err(), "{value:?}");
        }
        assert_eq!(unambiguous_uid(0, 65534).unwrap(), 0);
        assert_eq!(unambiguous_uid(1001, 65534).unwrap(), 1001);
        for (uid, overflow) in [(1001, 1001), (65534, 65534), (1001, 0), (0, 0)] {
            assert!(matches!(unambiguous_uid(uid, overflow), Err(Denied(_))));
        }
    }

    #[test]
    fn process_uid_parsing_requires_one_complete_unmixed_identity() {
        assert_eq!(
            status_uid(b"Name:\t\xff\nUid:\t12\t12\t12\t12\n").unwrap(),
            12
        );
        assert_eq!(status_uid(b"Uid:\t0\t0\t0\t0\n").unwrap(), 0);
        for status in [
            b"".as_slice(),
            b"Uid: 1 1 1",
            b"Uid: 1 1 1 1 1",
            b"Uid: 1 1 1 1\nUid: 1 1 1 1",
            b"Uid: 1 0 1 1",
            b"Uid: +1 1 1 1",
            b"Uid: 4294967296 4294967296 4294967296 4294967296",
            b"Uid: \xff 1 1 1",
        ] {
            assert!(status_uid(status).is_err());
        }
    }

    #[test]
    fn status_limit_counts_every_byte_even_after_a_complete_record() {
        let mut bytes = b"Uid: 7 7 7 7\n".to_vec();
        bytes.resize(STATUS_BYTES, 0xff);
        assert_eq!(status_uid(&bytes), Ok(7));
        bytes.push(0);
        assert!(matches!(status_uid(&bytes), Err(Invalid(_))));
        assert!(matches!(status_uid(b"Uid: 7 7 7 8"), Err(Denied(_))));
    }
}
