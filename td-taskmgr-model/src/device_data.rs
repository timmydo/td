//! Bounded records retained across Linux device metadata lookups.
use crate::budget::{MemoryString, MemoryVec};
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

#[derive(Debug)]
pub struct Network {
    pub name: MemoryString,
    pub ifindex: Option<u32>,
    pub up: bool,
    pub device_link: bool,
    pub received: u64,
    pub sent: u64,
    pub receive_rate: Option<u64>,
    pub send_rate: Option<u64>,
    pub loopback: bool,
}
impl Network {
    fn preference(&self) -> u8 {
        if self.loopback {
            3
        } else if self.up && self.device_link {
            0
        } else if self.up {
            1
        } else {
            2
        }
    }
}
#[derive(Debug)]
pub struct Disk {
    pub name: MemoryString,
    pub major: u32,
    pub minor: u32,
    pub whole: Option<bool>,
    pub device_link: bool,
    pub read_bytes: Option<u64>,
    pub written_bytes: Option<u64>,
    pub read_rate: Option<u64>,
    pub write_rate: Option<u64>,
    pub read_iops: Option<u64>,
    pub write_iops: Option<u64>,
    pub busy: Option<u64>,
    excluded_default: bool,
    logical: bool,
}
impl Disk {
    fn preference(&self) -> u8 {
        if self.excluded_default {
            3
        } else if self.whole != Some(true) {
            2
        } else if self.device_link && !self.logical {
            0
        } else {
            1
        }
    }
}
pub fn default_network(networks: &[Network]) -> Option<usize> {
    networks
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (a.preference(), a.name.as_str()).cmp(&(b.preference(), b.name.as_str()))
        })
        .map(|(index, _)| index)
}
pub fn default_disk(disks: &[Disk]) -> Option<usize> {
    disks
        .iter()
        .enumerate()
        .min_by_key(|(_, disk)| (disk.preference(), disk.major, disk.minor))
        .map(|(index, _)| index)
}
#[derive(Clone, Copy, Debug)]
pub struct NetOld {
    pub ifindex: u32,
    pub object: Object,
    pub namespace: Object,
    pub received: u64,
    pub sent: u64,
    pub time: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct DiskOld {
    pub raw: DiskRaw,
    pub object: Object,
    pub time: u64,
}
pub fn network_rates(next: NetOld, old: Option<&NetOld>) -> (Option<u64>, Option<u64>) {
    let old = old.filter(|old| {
        old.ifindex == next.ifindex && old.object == next.object && old.namespace == next.namespace
    });
    let receive = old.and_then(|old| {
        parsers::rate(
            next.received,
            old.received,
            1,
            next.time.checked_sub(old.time)?,
        )
    });
    let send =
        old.and_then(|old| parsers::rate(next.sent, old.sent, 1, next.time.checked_sub(old.time)?));
    (receive, send)
}
pub fn disk_previous(next: DiskOld, old: Option<&DiskOld>) -> Option<(DiskRaw, u64)> {
    let old = old.filter(|old| {
        old.raw.major == next.raw.major
            && old.raw.minor == next.raw.minor
            && old.raw.name == next.raw.name
            && old.object == next.object
    })?;
    Some((
        old.raw,
        next.time
            .checked_sub(old.time)
            .filter(|elapsed| *elapsed > 0)?,
    ))
}

#[derive(Debug)]
pub struct Sample {
    pub networks: MemoryVec<Network>,
    pub disks: MemoryVec<Disk>,
    pub omitted_networks: usize,
    pub omitted_disks: usize,
    pub network_unavailable: bool,
    pub disk_unavailable: bool,
    pub network_namespace: Option<Object>,
}

impl Disk {
    /// The previous observation must be for the same block device.
    pub fn from_sample(
        name: MemoryString,
        raw: DiskRaw,
        whole: Option<bool>,
        device_link: bool,
        previous: Option<(DiskRaw, u64)>,
    ) -> Self {
        let delta = |next, select: fn(DiskRaw) -> u64, multiplier| {
            previous
                .and_then(|(old, elapsed)| parsers::rate(next, select(old), multiplier, elapsed))
        };
        let read_rate = delta(raw.read_sectors, |old| old.read_sectors, 512);
        let write_rate = delta(raw.written_sectors, |old| old.written_sectors, 512);
        let read_iops = delta(raw.reads, |old| old.reads, 1);
        let write_iops = delta(raw.writes, |old| old.writes, 1);
        let busy = delta(raw.busy_ms, |old| old.busy_ms, 10).map(|n| n.min(10000));

        Disk {
            name,
            major: raw.major,
            minor: raw.minor,
            whole,
            device_link,
            read_bytes: raw.read_sectors.checked_mul(512),
            written_bytes: raw.written_sectors.checked_mul(512),
            read_rate,
            write_rate,
            read_iops,
            write_iops,
            busy,
            logical: raw.name.bytes().starts_with(b"dm-") || raw.name.bytes().starts_with(b"md"),
            excluded_default: [b"loop".as_slice(), b"ram", b"zram"]
                .iter()
                .any(|prefix| raw.name.bytes().starts_with(prefix)),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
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

    use crate::budget::Budget;
    use td_std::sync::Arc;

    fn network(
        budget: &Arc<Budget>,
        name: &str,
        up: bool,
        device_link: bool,
        loopback: bool,
    ) -> Network {
        Network {
            name: MemoryString::new(budget, name).unwrap(),
            ifindex: Some(1),
            up,
            device_link,
            received: 0,
            sent: 0,
            receive_rate: None,
            send_rate: None,
            loopback,
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn disk(
        budget: &Arc<Budget>,
        name: &str,
        major: u32,
        minor: u32,
        whole: Option<bool>,
        device_link: bool,
        logical: bool,
        excluded_default: bool,
    ) -> Disk {
        Disk {
            name: MemoryString::new(budget, name).unwrap(),
            major,
            minor,
            whole,
            device_link,
            read_bytes: Some(0),
            written_bytes: Some(0),
            read_rate: None,
            write_rate: None,
            read_iops: None,
            write_iops: None,
            busy: None,
            logical,
            excluded_default,
        }
    }
    #[test]
    fn defaults_prefer_up_physical_network_and_whole_physical_disk() {
        let budget = Budget::new(crate::budget::LIMIT).unwrap();
        let networks = [
            network(&budget, "lo", true, false, true),
            network(&budget, "veth", true, false, false),
            network(&budget, "eth1", true, true, false),
            network(&budget, "eth0", true, true, false),
        ];
        assert_eq!(default_network(&networks), Some(3));
        assert_eq!(default_network(&networks[..2]), Some(1));
        let disks = [
            disk(&budget, "loop0", 7, 0, Some(true), true, false, true),
            disk(&budget, "dm-0", 8, 0, Some(true), true, true, false),
            disk(&budget, "sda1", 8, 1, Some(false), true, false, false),
            disk(&budget, "nvme0n1", 259, 0, Some(true), true, false, false),
        ];
        assert_eq!(default_disk(&disks), Some(3));
        assert_eq!(default_disk(&disks[..3]), Some(1));
        assert_eq!(default_disk(&[]), None);
    }
    #[test]
    fn measured_disks_classify_raw_names_and_convert_each_counter() {
        let budget = Budget::new(crate::budget::LIMIT).unwrap();
        for (name, preference) in [
            ("sda", 0),
            ("dm-0", 1),
            ("md0", 1),
            ("loop1", 3),
            ("zram0", 3),
        ] {
            let old = DiskRaw {
                name: Name::new(name.as_bytes()).unwrap(),
                major: 8,
                minor: 1,
                reads: 1,
                writes: 2,
                read_sectors: 3,
                written_sectors: 4,
                busy_ms: 5,
            };
            let next = DiskRaw {
                reads: 11,
                writes: 9,
                read_sectors: 7,
                written_sectors: 12,
                busy_ms: 2005,
                ..old
            };
            let disk = Disk::from_sample(
                MemoryString::new(&budget, name).unwrap(),
                next,
                Some(true),
                true,
                Some((old, 1_000_000_000)),
            );
            assert_eq!(disk.preference(), preference);
            assert_eq!((disk.read_rate, disk.write_rate), (Some(2048), Some(4096)));
            assert_eq!((disk.read_iops, disk.write_iops), (Some(10), Some(7)));
            assert_eq!(disk.busy, Some(10000));
        }
    }

    #[test]
    fn unknown_topology_still_prefers_non_memory_devices() {
        let budget = Budget::new(crate::budget::LIMIT).unwrap();
        let disks = [
            disk(&budget, "ram0", 1, 0, None, false, false, true),
            disk(&budget, "loop0", 7, 0, None, false, false, true),
            disk(&budget, "nvme0n1", 259, 0, None, false, false, false),
        ];
        assert_eq!(default_disk(&disks), Some(2));
        assert_eq!(default_disk(&disks[..2]), Some(0));
    }

    #[test]
    fn counter_reset_replacement_namespace_change_and_reappearance_are_gaps() {
        let object = Object {
            device: 1,
            inode: 2,
        };
        let old = NetOld {
            ifindex: 2,
            object,
            namespace: object,
            received: 100,
            sent: 200,
            time: 0,
        };
        let next = NetOld {
            received: 200,
            sent: 400,
            time: 1_000_000_000,
            ..old
        };
        assert_eq!(network_rates(next, Some(&old)), (Some(100), Some(200)));
        assert_eq!(network_rates(next, None), (None, None));
        for replacement in [
            NetOld { ifindex: 3, ..next },
            NetOld {
                object: Object { inode: 3, ..object },
                ..next
            },
            NetOld {
                namespace: Object { inode: 4, ..object },
                ..next
            },
            NetOld { time: 0, ..next },
        ] {
            assert_eq!(network_rates(replacement, Some(&old)), (None, None));
        }
        assert_eq!(
            network_rates(
                NetOld {
                    received: 1,
                    ..next
                },
                Some(&old)
            )
            .0,
            None
        );
        let raw = DiskRaw {
            name: Name::new(b"sda").unwrap(),
            major: 8,
            minor: 0,
            reads: 1,
            read_sectors: 2,
            writes: 3,
            written_sectors: 4,
            busy_ms: 5,
        };
        let old = DiskOld {
            raw,
            object,
            time: 0,
        };
        let next = DiskOld {
            time: 1_000_000_000,
            ..old
        };
        let (_, elapsed) = disk_previous(next, Some(&old)).unwrap();
        assert_eq!(elapsed, 1_000_000_000);
        assert!(disk_previous(next, None).is_none());
        assert!(disk_previous(
            DiskOld {
                object: Object { inode: 9, ..object },
                ..next
            },
            Some(&old)
        )
        .is_none());
        assert!(disk_previous(
            DiskOld {
                raw: DiskRaw {
                    name: Name::new(b"sdb").unwrap(),
                    ..raw
                },
                ..next
            },
            Some(&old)
        )
        .is_none());
    }
}
