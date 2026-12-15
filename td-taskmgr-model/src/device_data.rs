//! Bounded records retained across Linux device metadata lookups.
use crate::parsers;
pub const INTERFACES: usize = 256;
pub const DISKS: usize = 1024;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Name {
    bytes: [u8; 128],
    length: usize,
}
impl Name {
    pub fn new(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty()
            || bytes.len() > 128
            || bytes == b"."
            || bytes == b".."
            || bytes.iter().any(|b| matches!(b, b'/' | 0))
        {
            return None;
        }
        let mut name = Self {
            bytes: [0; 128],
            length: bytes.len(),
        };
        name.bytes.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(name)
    }
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or_default()
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Object {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct NetRaw {
    pub name: Name,
    pub received: u64,
    pub sent: u64,
}

impl NetRaw {
    pub fn parse(line: &[u8]) -> Option<Self> {
        let net = parsers::network(line).ok()?;
        Some(NetRaw {
            name: Name::new(net.name)?,
            received: net.received,
            sent: net.sent,
        })
    }
}
#[derive(Clone, Copy, Debug)]
pub struct DiskRaw {
    pub name: Name,
    pub major: u32,
    pub minor: u32,
    pub reads: u64,
    pub read_sectors: u64,
    pub writes: u64,
    pub written_sectors: u64,
    pub busy_ms: u64,
}

impl DiskRaw {
    pub fn parse(line: &[u8]) -> Option<Self> {
        let disk = parsers::disk(line).ok()?;
        Some(DiskRaw {
            name: Name::new(disk.name)?,
            major: disk.major,
            minor: disk.minor,
            reads: disk.reads,
            read_sectors: disk.read_sectors,
            writes: disk.writes,
            written_sectors: disk.written_sectors,
            busy_ms: disk.busy_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_are_single_bounded_components() {
        for invalid in [b"".as_slice(), b".", b"..", b"a/b", b"x\0y", &[1; 129]] {
            assert!(Name::new(invalid).is_none());
        }
        assert_eq!(
            Name::new(&[0xff; 128]).map(|name| name.bytes().len()),
            Some(128)
        );
    }
}
