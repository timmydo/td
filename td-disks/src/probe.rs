//! Which block devices carry which Btrfs or ext4 filesystem.
//!
//! Read-only: each candidate is opened `O_NOFOLLOW`, checked against its
//! sysfs device number before and after, and its superblock read. Nothing
//! is written, scanned into the kernel or repaired.

use crate::setting::{Kind, Uuid};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

// x86-64 Linux O_NOFOLLOW | O_NONBLOCK.
const OPEN_FLAGS: i32 = 0o400000 | 0o4000;
const MAX_DEVICES: usize = 4096;
const MAX_SYSFS: u64 = 128;

use td_disks_model::probe::{self as model, BTRFS_OFFSET, BTRFS_SUPER, EXT4_BYTES, EXT4_OFFSET};
pub use td_disks_model::probe::{device_number, ext4, supported_name, Identity};
pub type Found = model::Found<PathBuf>;

pub fn btrfs(block: &[u8]) -> io::Result<Option<(Uuid, u64, u64)>> {
    model::btrfs(block).map_err(|error| match error {
        model::Error::ChecksumType(_) => invalid(format!("Btrfs {error}")),
        _ => io::Error::new(io::ErrorKind::InvalidData, error),
    })
}

fn invalid(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// What one opened device holds, if it is either filesystem.
pub fn identify(device: &File) -> io::Result<Option<Identity>> {
    // A device that ends before a header has none. One that fails to read
    // may have one.
    let read = |block: &mut [u8], at| match device.read_exact_at(block, at) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        done => done.map(|()| true),
    };
    let mut block = [0u8; BTRFS_SUPER];
    if read(&mut block, BTRFS_OFFSET)? {
        if let Some((uuid, devid, count)) = btrfs(&block)? {
            return Ok(Some((uuid, Kind::Btrfs, Some((devid, count)))));
        }
    }
    let mut block = [0u8; EXT4_BYTES];
    if !read(&mut block, EXT4_OFFSET)? {
        return Ok(None);
    }
    Ok(ext4(&block).map(|uuid| (uuid, Kind::Ext4, None)))
}

fn sysfs(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?
        .take(MAX_SYSFS + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_SYSFS {
        return Err(invalid(format!("oversized {}", path.display())));
    }
    Ok(text.trim_end().into())
}

fn numbers(meta: &fs::Metadata) -> (u64, u64) {
    td_fs::device_numbers(meta.rdev())
}

/// Whether `meta` is a block device numbered `expected`.
pub fn same(meta: &fs::Metadata, expected: (u64, u64)) -> bool {
    meta.file_type().is_block_device() && numbers(meta) == expected
}

/// Whether the sysfs device behind `entry` hangs off a USB bus: removable
/// media (media.rs), never an extra volume.
pub fn on_usb(entry: &Path) -> io::Result<bool> {
    let real = fs::canonicalize(entry)?;
    Ok(real.components().any(|part| {
        part.as_os_str()
            .to_str()
            .is_some_and(|text| text.starts_with("usb"))
    }))
}

/// Whether `entry`, a whole disk, has partitions. A whole disk that was
/// repartitioned keeps the old filesystem's superblock, which names a
/// filesystem that is no longer there.
pub fn partitioned(entry: &Path, name: &str) -> io::Result<bool> {
    if entry.join("partition").exists() {
        return Ok(false);
    }
    for child in fs::read_dir(entry)?.take(MAX_DEVICES) {
        let child = child?;
        let named = child
            .file_name()
            .to_str()
            .is_some_and(|text| text.len() > name.len() && text.starts_with(name));
        if named && child.path().join("partition").exists() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The device opened for reading, unless its data is not its own to show:
/// another block device holds it, or it is a whole disk with partitions.
pub fn open(sys: &Path, node: &Path, name: &str) -> io::Result<Option<File>> {
    if fs::read_dir(sys.join("holders"))?.next().is_some() {
        // Held by device-mapper or md: its filesystem is not on this node.
        return Ok(None);
    }
    if partitioned(sys, name)? {
        return Ok(None);
    }
    if on_usb(sys)? {
        return Err(invalid(
            "attached by USB; removable media are not extra volumes",
        ));
    }
    self::node(sys, node).map(Some)
}

/// The device of the sysfs entry `sys` opened for reading, whatever holds it.
pub fn node(sys: &Path, node: &Path) -> io::Result<File> {
    let expected = device_number(&sysfs(&sys.join("dev"))?)
        .ok_or_else(|| invalid("invalid sysfs device number"))?;
    let before = fs::symlink_metadata(node)?;
    if !same(&before, expected) {
        return Err(invalid("device node disagrees with sysfs"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_FLAGS)
        .open(node)?;
    let opened = file.metadata()?;
    if !same(&opened, expected) || opened.ino() != before.ino() {
        return Err(invalid("device node changed during open"));
    }
    Ok(file)
}

fn probe(sys: &Path, node: &Path, name: &str) -> io::Result<Option<Found>> {
    let Some(file) = open(sys, node, name)? else {
        return Ok(None);
    };
    Ok(identify(&file)?.map(|(uuid, kind, member)| Found {
        device: node.into(),
        uuid,
        kind,
        member,
    }))
}

/// The disks and partitions under `sys`, sorted.
pub fn names(sys: &Path) -> io::Result<Vec<String>> {
    let mut names: Vec<String> = fs::read_dir(sys)?
        .take(MAX_DEVICES)
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| supported_name(name))
        .collect();
    names.sort();
    Ok(names)
}

/// Every Btrfs or ext4 member under `sys` (`/sys/class/block`) with its
/// node in `dev` (`/dev`), and a note for each device that could not be
/// read. Sorted by device path.
pub fn scan(sys: &Path, dev: &Path) -> (Vec<Found>, Vec<String>) {
    scan_only(sys, dev, |_| true)
}

/// [`scan`] of the devices that `only` accepts by their sysfs entry.
pub fn scan_only(
    sys: &Path,
    dev: &Path,
    only: impl Fn(&Path) -> bool,
) -> (Vec<Found>, Vec<String>) {
    let mut found = Vec::new();
    let mut notes = Vec::new();
    let names = match names(sys) {
        Ok(names) => names,
        Err(error) => {
            notes.push(format!("{}: {error}", sys.display()));
            return (found, notes);
        }
    };
    for name in names {
        let entry = sys.join(&name);
        if !only(&entry) {
            continue;
        }
        match probe(&entry, &dev.join(&name), &name) {
            Ok(Some(member)) => found.push(member),
            Ok(None) => {}
            Err(error) => notes.push(format!("{name}: {error}")),
        }
    }
    (found, notes)
}

/// The matching devices and whether they form a complete filesystem.
pub fn members(found: &[Found], uuid: Uuid, kind: Kind) -> (Vec<&Found>, bool) {
    let selected: Vec<_> = model::matching(found, uuid, kind).collect();
    let complete = model::complete(&selected, kind, &mut [0; MAX_DEVICES]);
    (selected, complete)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_written_by_td_btrfs_is_identified_and_damage_refused() {
        let dir = td_fs::TempDir::new("td-disks-probe").unwrap();
        let path = dir.path().join("volume.img");
        File::create(&path).unwrap().set_len(256 << 20).unwrap();
        let uuid = [0x3f; 16];
        td_btrfs::mkfs::make(&td_btrfs::mkfs::Options {
            uuid: Some(uuid),
            target: path.clone(),
            ..Default::default()
        })
        .unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(
            identify(&file).unwrap(),
            Some((Uuid(uuid), Kind::Btrfs, Some((1, 1))))
        );
        let mut block = vec![0u8; BTRFS_SUPER];
        file.read_exact_at(&mut block, BTRFS_OFFSET).unwrap();
        block[196] = 2;
        let error = btrfs(&block).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "Btrfs checksum type 2 (sha256) is not supported"
        );
        block[196] = 0;
        block[200] ^= 1;
        assert!(btrfs(&block).is_err(), "a checksum failure is refused");
        let empty = dir.path().join("empty.img");
        File::create(&empty).unwrap().set_len(1 << 20).unwrap();
        assert_eq!(identify(&File::open(&empty).unwrap()).unwrap(), None);
        // A read that fails is not one that finds nothing.
        assert!(identify(&File::open(dir.path()).unwrap()).is_err());
    }

    #[test]
    fn usb_disks_and_partitioned_whole_disks_are_not_candidates() {
        let dir = td_fs::TempDir::new("td-disks-sysfs").unwrap();
        let root = dir.path();
        let sata = root.join("devices/pci0000:00/0000:00:17.0/ata1/host0/block/sda");
        let usb = root.join("devices/pci0000:00/0000:00:14.0/usb2/2-1/host6/block/sdc");
        for path in [&sata, &usb] {
            fs::create_dir_all(path).unwrap();
        }
        fs::create_dir_all(sata.join("sda1")).unwrap();
        fs::write(sata.join("sda1/partition"), "1\n").unwrap();
        let class = root.join("class-block");
        fs::create_dir(&class).unwrap();
        std::os::unix::fs::symlink(&sata, class.join("sda")).unwrap();
        std::os::unix::fs::symlink(&usb, class.join("sdc")).unwrap();
        std::os::unix::fs::symlink(sata.join("sda1"), class.join("sda1")).unwrap();
        assert!(!on_usb(&class.join("sda")).unwrap());
        assert!(on_usb(&class.join("sdc")).unwrap());
        assert!(partitioned(&class.join("sda"), "sda").unwrap());
        assert!(
            !partitioned(&class.join("sda1"), "sda1").unwrap(),
            "a partition"
        );
        assert!(!partitioned(&class.join("sdc"), "sdc").unwrap(), "no table");
    }

    fn member(uuid: u8, kind: Kind, member: Option<(u64, u64)>) -> Found {
        Found {
            device: PathBuf::from(format!("/dev/x{uuid}{member:?}")),
            uuid: Uuid([uuid; 16]),
            kind,
            member,
        }
    }

    #[test]
    fn a_volume_is_complete_only_with_every_member() {
        let two = [
            member(1, Kind::Btrfs, Some((1, 2))),
            member(1, Kind::Btrfs, Some((2, 2))),
            member(2, Kind::Ext4, None),
        ];
        assert!(members(&two, Uuid([1; 16]), Kind::Btrfs).1);
        assert!(members(&two, Uuid([2; 16]), Kind::Ext4).1);
        assert!(!members(&two, Uuid([2; 16]), Kind::Btrfs).1, "wrong kind");
        assert!(
            !members(&two[..1], Uuid([1; 16]), Kind::Btrfs).1,
            "missing devid 2"
        );
        let doubled = [
            member(1, Kind::Btrfs, Some((1, 2))),
            member(1, Kind::Btrfs, Some((1, 2))),
        ];
        assert!(
            !members(&doubled, Uuid([1; 16]), Kind::Btrfs).1,
            "devid twice"
        );
        let ext_twice = [member(2, Kind::Ext4, None), member(2, Kind::Ext4, None)];
        assert!(
            !members(&ext_twice, Uuid([2; 16]), Kind::Ext4).1,
            "ambiguous"
        );
        assert!(!members(&[], Uuid([1; 16]), Kind::Btrfs).1);
        // After `device remove 1` and `device add`, devids are {2, 3}.
        let gapped = [
            member(1, Kind::Btrfs, Some((2, 2))),
            member(1, Kind::Btrfs, Some((3, 2))),
        ];
        assert!(members(&gapped, Uuid([1; 16]), Kind::Btrfs).1);
        let disagree = [
            member(1, Kind::Btrfs, Some((1, 2))),
            member(1, Kind::Btrfs, Some((2, 3))),
        ];
        assert!(!members(&disagree, Uuid([1; 16]), Kind::Btrfs).1);
        let replace = [
            member(1, Kind::Btrfs, Some((1, 2))),
            member(1, Kind::Btrfs, Some((0, 2))),
        ];
        assert!(!members(&replace, Uuid([1; 16]), Kind::Btrfs).1);
    }
}
