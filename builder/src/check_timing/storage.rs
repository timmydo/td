//! Best-effort counters for the whole invocation, independent of PSI.
use std::fmt;
use std::io::Read;

#[derive(Default)]
pub(super) struct Snapshot {
    disks: Option<Disks>,
    btrfs: Option<Space>,
}

impl Snapshot {
    pub(super) fn read() -> Self {
        Self {
            disks: Disks::read(),
            btrfs: crate::sys::worktree_spaces().and_then(|s| Space::parse(s.rows()?)),
        }
    }

    pub(super) fn finish(self) -> Storage {
        let end = Self::read();
        Storage {
            disk: self.disks.and_then(|start| end.disks?.since(&start)),
            start: self.btrfs,
            end: end.btrfs,
        }
    }
}

#[derive(Default)]
pub(super) struct Storage {
    disk: Option<Counters>,
    start: Option<Space>,
    end: Option<Space>,
}

impl fmt::Display for Storage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"disk\":")?;
        if let Some(d) = self.disk {
            write!(f, "{{\"reads\":{},\"read_bytes\":{},\"read_ms\":{},\"writes\":{},\"write_bytes\":{},\"write_ms\":{}}}",
                d.reads, d.read_bytes, d.read_ms, d.writes, d.write_bytes, d.write_ms)?;
        } else {
            f.write_str("null")?;
        }
        for (name, value) in [("btrfs_start", self.start), ("btrfs_end", self.end)] {
            write!(f, ",\"{name}\":")?;
            if let Some(s) = value {
                write!(f, "{{\"data_bytes\":{},\"data_used_bytes\":{},\"metadata_bytes\":{},\"metadata_used_bytes\":{},\"reserve_bytes\":{},\"metadata_headroom_bytes\":{}}}",
                    s.data, s.data_used, s.metadata, s.metadata_used, s.reserve, s.headroom())?;
            } else {
                f.write_str("null")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Space {
    data: u64,
    data_used: u64,
    metadata: u64,
    metadata_used: u64,
    reserve: u64,
}

impl Space {
    fn parse(rows: &[[u64; 3]]) -> Option<Self> {
        let mut s = Self::default();
        let mut reserve = None;
        for &[flags, total, used] in rows {
            if used > total {
                return None;
            }
            // The global reserve lives inside metadata. Strip RAID profile
            // bits from ordinary rows and sum logical space across profiles.
            if flags == 1 << 49 {
                if reserve.is_some() {
                    return None;
                }
                reserve = Some(total);
                continue;
            }
            let (size, usage) = match flags & 7 {
                1 => (&mut s.data, &mut s.data_used),
                2 => continue, // system
                4 => (&mut s.metadata, &mut s.metadata_used),
                _ => return None, // includes mixed data/metadata groups
            };
            *size = size.checked_add(total)?;
            *usage = usage.checked_add(used)?;
        }
        s.reserve = reserve?;
        (s.data > 0 && s.metadata > 0).then_some(s)
    }

    fn headroom(self) -> u64 {
        self.metadata
            .saturating_sub(self.metadata_used)
            .saturating_sub(self.reserve)
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
struct Counters {
    reads: u64,
    read_bytes: u64,
    read_ms: u64,
    writes: u64,
    write_bytes: u64,
    write_ms: u64,
}

#[derive(Default)]
struct Device {
    major: u32,
    minor: u32,
    name: [u8; 32],
    counters: Counters,
}

#[derive(Default)]
struct Disks {
    devices: [Device; 16],
    len: usize,
}

// /sys is absent inside a workload. Count only recognized whole disks,
// excluding partitions, loop devices, zram and device-mapper layers.
fn whole_disk(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if let Some((ctrl, ns)) = name.strip_prefix("nvme").and_then(|s| s.split_once('n')) {
        return digits(ctrl) && digits(ns);
    }
    ["sd", "vd", "xvd"].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase()))
    })
}

impl Disks {
    fn read() -> Option<Self> {
        let mut file = std::fs::File::open("/proc/diskstats").ok()?;
        let mut buf = [0; 16384];
        let mut n = 0;
        loop {
            let rest = buf.get_mut(n..)?;
            if rest.is_empty() {
                return None;
            }
            let count = file.read(rest).ok()?;
            if count == 0 {
                break;
            }
            n += count;
        }
        Self::parse(std::str::from_utf8(buf.get(..n)?).ok()?)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut disks = Self::default();
        for line in text.strip_suffix('\n')?.lines() {
            let mut fields = line.split_ascii_whitespace();
            let major = fields.next()?.parse().ok()?;
            let minor = fields.next()?.parse().ok()?;
            let name = fields.next()?;
            if !whole_disk(name) {
                continue;
            }
            if disks
                .devices
                .get(..disks.len)?
                .iter()
                .any(|d| (d.major, d.minor) == (major, minor))
            {
                return None;
            }
            let dev = disks.devices.get_mut(disks.len)?;
            dev.major = major;
            dev.minor = minor;
            dev.name
                .get_mut(..name.len())?
                .copy_from_slice(name.as_bytes());
            let mut number = || fields.next()?.parse::<u64>().ok();
            let reads = number()?;
            number()?; // merged reads
            let read_bytes = number()?.checked_mul(512)?;
            let read_ms = number()?;
            let writes = number()?;
            number()?; // merged writes
            let write_bytes = number()?.checked_mul(512)?;
            let write_ms = number()?;
            for _ in 0..3 {
                number()?;
            } // in flight, busy and weighted time
            dev.counters = Counters {
                reads,
                read_bytes,
                read_ms,
                writes,
                write_bytes,
                write_ms,
            };
            disks.len += 1;
        }
        (disks.len > 0).then_some(disks)
    }

    fn since(&self, before: &Self) -> Option<Counters> {
        if self.len != before.len {
            return None;
        }
        let mut sum = Counters::default();
        for (dev, old) in self.devices.get(..self.len)?.iter().zip(&before.devices) {
            if (dev.major, dev.minor, dev.name) != (old.major, old.minor, old.name) {
                return None;
            }
            let (a, b) = (dev.counters, old.counters);
            sum.reads = sum.reads.checked_add(a.reads.checked_sub(b.reads)?)?;
            sum.read_bytes = sum
                .read_bytes
                .checked_add(a.read_bytes.checked_sub(b.read_bytes)?)?;
            sum.read_ms = sum.read_ms.checked_add(a.read_ms.checked_sub(b.read_ms)?)?;
            sum.writes = sum.writes.checked_add(a.writes.checked_sub(b.writes)?)?;
            sum.write_bytes = sum
                .write_bytes
                .checked_add(a.write_bytes.checked_sub(b.write_bytes)?)?;
            sum.write_ms = sum
                .write_ms
                .checked_add(a.write_ms.checked_sub(b.write_ms)?)?;
        }
        Some(sum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_whole_devices_once_and_check_each_delta() {
        let initial = "259 0 nvme0n1 10 2 3 4 50 6 7 8 9 10 11\n8 0 sda 1 0 2 3 4 5 6 7 8 9 10\n";
        let before = Disks::parse(initial).unwrap();
        let after = Disks::parse(
            "259 0 nvme0n1 11 2 6 8 55 6 14 16 0 10 11 0 0 0 0 1 2\n\
            259 1 nvme0n1p1 11 2 6 8 55 6 14 16 0 10 11\n\
            8 0 sda 2 0 4 6 8 5 12 14 8 9 10\n\
            8 1 sda1 2 0 4 6 8 5 12 14 8 9 10\n\
            252 0 dm-0 11 2 6 8 55 6 14 16 0 10 11\n",
        )
        .unwrap();
        let totals = after.since(&before).unwrap();
        assert_eq!(
            totals,
            Counters {
                reads: 2,
                read_bytes: 2560,
                read_ms: 7,
                writes: 9,
                write_bytes: 6656,
                write_ms: 15
            }
        );
        assert_eq!(before.since(&after), None);
        for changed in ["sdb", "vda", "xvda", "loop0"] {
            assert_eq!(
                Disks::parse(&initial.replace("sda", changed))
                    .unwrap()
                    .since(&before),
                None
            );
        }
        assert_eq!(
            Disks::parse(&initial.replace("10 2", "9 2").replace("1 0 2", "4 0 2"))
                .unwrap()
                .since(&before),
            None
        );
        assert!(Disks::parse(&initial.repeat(2)).is_none());
        assert!(Disks::parse(initial.trim_end()).is_none());
        assert!(Disks::parse("8 0 sda 1 0 18446744073709551615 0 0 0 0 0 0 0 0\n").is_none());
        assert!(Disks::parse("8 0 sda 1 0 2\n").is_none());
        assert!(Disks::parse("7 0 loop0 0 0 0 0 0 0 0 0 0 0 0\n").is_none());
    }

    #[test]
    fn separate_logical_profiles_and_exclude_global_reserve() {
        let rows = [
            [1, 100, 80],
            [0x22, 8, 1],
            [0x24, 30, 16],
            [4, 5, 3],
            [1 << 49, 10, 0],
        ];
        let s = Space::parse(&rows).unwrap();
        assert_eq!(
            s,
            Space {
                data: 100,
                data_used: 80,
                metadata: 35,
                metadata_used: 19,
                reserve: 10
            }
        );
        assert_eq!(s.headroom(), 6);
        let stats = Storage {
            disk: Some(Counters {
                writes: 7,
                write_bytes: 512,
                write_ms: 11,
                ..Default::default()
            }),
            start: Some(s),
            end: None,
        };
        assert_eq!(
            stats.to_string(),
            concat!(
                r#""disk":{"reads":0,"read_bytes":0,"read_ms":0,"writes":7,"write_bytes":512,"write_ms":11},"#,
                r#""btrfs_start":{"data_bytes":100,"data_used_bytes":80,"metadata_bytes":35,"metadata_used_bytes":19,"#,
                r#""reserve_bytes":10,"metadata_headroom_bytes":6},"btrfs_end":null"#
            )
        );
        assert_eq!(Space { reserve: 20, ..s }.headroom(), 0);
        assert!(Space::parse(&rows[..4]).is_none());
        for bad in [[5, 1, 1], [1, 2, 3], [4, u64::MAX, 1], [1 << 49, 2, 0]] {
            let mut extra = rows.to_vec();
            extra.push(bad);
            assert!(Space::parse(&extra).is_none());
        }
    }
}
