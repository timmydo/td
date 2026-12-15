//! Aggregate network and block activity with explicit continuity and topology.
use crate::budget::{Budget, Charge, MemoryString, MemoryVec};
use crate::linux_read::Reader;
use crate::parsers::{self, AGGREGATE_BYTES};
use std::fmt::Write as _;
use std::io;
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
pub use td_taskmgr_model::device_data::{
    default_disk, default_network, Disk, Network, Object, Sample,
};
use td_taskmgr_model::device_data::{disk_previous, network_rates, DiskOld, NetOld};
use td_taskmgr_model::device_data::{DiskRaw, Name, NetRaw, DISKS, INTERFACES};

fn network_path(name: Name, path: &mut PathBuf, base: &Path) {
    path.clear();
    path.push(base);
    path.push(std::ffi::OsStr::from_bytes(name.bytes()));
}
fn object(path: &Path) -> Option<Object> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Object {
        device: meta.dev(),
        inode: meta.ino(),
    })
}
#[derive(Debug)]
pub struct Devices {
    budget: Arc<Budget>,
    old_net: MemoryVec<NetOld>,
    next_net: MemoryVec<NetOld>,
    old_disk: MemoryVec<DiskOld>,
    next_disk: MemoryVec<DiskOld>,
    net_raw: MemoryVec<NetRaw>,
    disk_raw: MemoryVec<DiskRaw>,
    text: String,
    path: PathBuf,
    field: PathBuf,
    _charge: Charge,
}
fn field_path<'a>(scratch: &'a mut PathBuf, base: &Path, field: &str) -> &'a Path {
    scratch.clear();
    scratch.push(base);
    scratch.push(field);
    scratch.as_path()
}
fn read_number(reader: &mut Reader, path: &Path) -> Option<u32> {
    reader
        .path(path, 64)
        .ok()
        .and_then(|bytes| parsers::unsigned(bytes.trim_ascii()))
        .and_then(|n| u32::try_from(n).ok())
}
impl Devices {
    pub fn new(budget: &Arc<Budget>) -> io::Result<Self> {
        let mut charge = budget
            .charge(std::mem::size_of::<Self>() + 3 * 512)
            .map_err(io::Error::other)?;
        let mut text = String::new();
        text.try_reserve_exact(512).map_err(io::Error::other)?;
        let mut path = PathBuf::new();
        let mut field = PathBuf::new();
        path.try_reserve_exact(512).map_err(io::Error::other)?;
        field.try_reserve_exact(512).map_err(io::Error::other)?;
        charge
            .additional(
                (text.capacity() + path.capacity() + field.capacity()).saturating_sub(3 * 512),
            )
            .map_err(io::Error::other)?;
        Ok(Self {
            budget: Arc::clone(budget),
            old_net: MemoryVec::new(budget, INTERFACES).map_err(io::Error::other)?,
            next_net: MemoryVec::new(budget, INTERFACES).map_err(io::Error::other)?,
            old_disk: MemoryVec::new(budget, DISKS).map_err(io::Error::other)?,
            next_disk: MemoryVec::new(budget, DISKS).map_err(io::Error::other)?,
            net_raw: MemoryVec::new(budget, INTERFACES).map_err(io::Error::other)?,
            disk_raw: MemoryVec::new(budget, DISKS).map_err(io::Error::other)?,
            text,
            path,
            field,
            _charge: charge,
        })
    }
    pub fn sample(
        &mut self,
        reader: &mut Reader,
        mut now: impl FnMut() -> io::Result<u64>,
        mut check_cancel: impl FnMut() -> io::Result<()>,
    ) -> io::Result<Sample> {
        self.net_raw.clear();
        self.disk_raw.clear();
        self.next_net.clear();
        self.next_disk.clear();
        let mut sample = Sample {
            networks: MemoryVec::new(&self.budget, 0).map_err(io::Error::other)?,
            disks: MemoryVec::new(&self.budget, 0).map_err(io::Error::other)?,
            omitted_networks: 0,
            omitted_disks: 0,
            network_unavailable: false,
            disk_unavailable: false,
            network_namespace: object(Path::new("/proc/self/ns/net")),
        };
        let net_time = now()?;
        match reader.path(Path::new("/proc/net/dev"), AGGREGATE_BYTES) {
            Ok(bytes) => {
                for line in bytes
                    .split(|b| *b == b'\n')
                    .skip(2)
                    .filter(|line| !line.trim_ascii().is_empty())
                {
                    let value = NetRaw::parse(line);
                    if value.is_none_or(|raw| self.net_raw.push(raw).is_err()) {
                        sample.omitted_networks += 1;
                    }
                }
            }
            Err(_) => sample.network_unavailable = true,
        }
        sample
            .networks
            .reserve(self.net_raw.len())
            .map_err(io::Error::other)?;
        for raw in self.net_raw.iter().copied() {
            check_cancel()?;
            network_path(raw.name, &mut self.path, Path::new("/sys/class/net"));
            let path = &self.path;
            let ifindex = read_number(reader, field_path(&mut self.field, path, "ifindex"))
                .filter(|n| *n > 0);
            let identity = object(path);
            let up = reader
                .path(field_path(&mut self.field, path, "operstate"), 64)
                .is_ok_and(|bytes| bytes.trim_ascii() == b"up");
            let device_link =
                std::fs::symlink_metadata(field_path(&mut self.field, path, "device")).is_ok();
            let loopback = reader
                .path(field_path(&mut self.field, path, "flags"), 64)
                .ok()
                .and_then(|bytes| std::str::from_utf8(bytes.trim_ascii()).ok())
                .and_then(|text| u32::from_str_radix(text.strip_prefix("0x")?, 16).ok())
                .map(|flags| flags & 8 != 0)
                .unwrap_or(raw.name.bytes() == b"lo");
            let mut receive_rate = None;
            let mut send_rate = None;
            if let Some(((ifindex, identity), namespace)) =
                ifindex.zip(identity).zip(sample.network_namespace)
            {
                let next = NetOld {
                    ifindex,
                    object: identity,
                    namespace,
                    received: raw.received,
                    sent: raw.sent,
                    time: net_time,
                };
                (receive_rate, send_rate) =
                    network_rates(next, self.old_net.iter().find(|old| old.ifindex == ifindex));
                let _ = self.next_net.push(next);
            }
            parsers::escaped_text(raw.name.bytes(), &mut self.text, 512)
                .map_err(io::Error::other)?;
            sample
                .networks
                .push(Network {
                    name: MemoryString::new(&self.budget, &self.text).map_err(io::Error::other)?,
                    ifindex,
                    up,
                    device_link,
                    received: raw.received,
                    sent: raw.sent,
                    receive_rate,
                    send_rate,
                    loopback,
                })
                .map_err(|_| io::Error::other("network sample limit"))?;
        }
        let disk_time = now()?;
        match reader.path(Path::new("/proc/diskstats"), AGGREGATE_BYTES) {
            Ok(bytes) => {
                for line in bytes
                    .split(|b| *b == b'\n')
                    .filter(|line| !line.trim_ascii().is_empty())
                {
                    let value = DiskRaw::parse(line);
                    if value.is_none_or(|raw| self.disk_raw.push(raw).is_err()) {
                        sample.omitted_disks += 1;
                    }
                }
            }
            Err(_) => sample.disk_unavailable = true,
        }
        sample
            .disks
            .reserve(self.disk_raw.len())
            .map_err(io::Error::other)?;
        for raw in self.disk_raw.iter().copied() {
            check_cancel()?;
            self.text.clear();
            write!(&mut self.text, "/sys/dev/block/{}:{}", raw.major, raw.minor)
                .map_err(io::Error::other)?;
            self.path.clear();
            self.path.push(&self.text);
            let path = &self.path;
            let identity = object(path);
            let whole = if identity.is_some() {
                match std::fs::metadata(field_path(&mut self.field, path, "partition")) {
                    Ok(_) => Some(false),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Some(true),
                    Err(_) => None,
                }
            } else {
                None
            };
            let device_link =
                std::fs::symlink_metadata(field_path(&mut self.field, path, "device")).is_ok();
            let previous = identity.and_then(|object| {
                disk_previous(
                    DiskOld {
                        raw,
                        object,
                        time: disk_time,
                    },
                    self.old_disk
                        .iter()
                        .find(|old| old.raw.major == raw.major && old.raw.minor == raw.minor),
                )
            });
            if let Some(identity) = identity {
                let _ = self.next_disk.push(DiskOld {
                    raw,
                    object: identity,
                    time: disk_time,
                });
            }
            parsers::escaped_text(raw.name.bytes(), &mut self.text, 512)
                .map_err(io::Error::other)?;
            sample
                .disks
                .push(Disk::from_sample(
                    MemoryString::new(&self.budget, &self.text).map_err(io::Error::other)?,
                    raw,
                    whole,
                    device_link,
                    previous,
                ))
                .map_err(|_| io::Error::other("disk sample limit"))?;
        }
        std::mem::swap(&mut self.old_net, &mut self.next_net);
        self.next_net.clear();
        std::mem::swap(&mut self.old_disk, &mut self.next_disk);
        self.next_disk.clear();
        Ok(sample)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    #[test]
    fn component_names_cannot_traverse_sysfs_and_actual_device_samples_are_bounded() {
        assert!(Name::new(b"../other").is_none());
        assert!(Name::new(b".").is_none());
        assert!(Name::new(b"x\0y").is_none());
        let budget = Budget::new(crate::budget::LIMIT).unwrap();
        let mut devices = Devices::new(&budget).unwrap();
        let mut reader = Reader::new(&budget, AGGREGATE_BYTES).unwrap();
        let origin = std::time::Instant::now();
        let sample = devices
            .sample(
                &mut reader,
                || Ok(origin.elapsed().as_nanos() as u64),
                || Ok(()),
            )
            .unwrap();
        assert!(sample.networks.len() <= INTERFACES);
        assert!(sample.disks.len() <= DISKS);
        assert_eq!(sample.networks.capacity(), sample.networks.len());
        assert_eq!(sample.disks.capacity(), sample.disks.len());
        assert!(!sample.network_unavailable);
        assert!(sample
            .networks
            .iter()
            .all(|net| net.receive_rate.is_none() && net.send_rate.is_none()));
        assert!(sample
            .disks
            .iter()
            .all(|disk| disk.read_rate.is_none() && disk.write_rate.is_none()));
        assert!(budget.peak() <= budget.maximum());
    }
}
