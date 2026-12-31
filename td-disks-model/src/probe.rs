//! Identify filesystems from caller-supplied bytes and check membership.
use crate::setting::{Kind, Uuid};
pub use td_btrfs_format::format::{SUPER_OFFSET as BTRFS_OFFSET, SUPER_SIZE as BTRFS_SUPER};
use td_btrfs_format::identity::Header;
pub use td_btrfs_format::Error;
use td_btrfs_format::{format, xxhash64};

pub const EXT4_OFFSET: u64 = 1024;
pub const EXT4_BYTES: usize = 1024;
const EXT4_MAGIC: u16 = 0xef53;
/// s_feature_incompat's JOURNAL_DEV: an external journal, not a filesystem.
const EXT4_JOURNAL_DEV: u32 = 0x8;
/// incompat METADATA_UUID: device items carry `metadata_uuid`, not fsid.
const BTRFS_METADATA_UUID: u64 = 1 << 10;

/// One filesystem member device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Found<P> {
    pub device: P,
    pub uuid: Uuid,
    pub kind: Kind,
    /// Btrfs only: this member's devid and the filesystem's device count.
    pub member: Option<(u64, u64)>,
}

/// An ext4 superblock's UUID, from the 1 KiB at byte 1024.
pub fn ext4(block: &[u8]) -> Option<Uuid> {
    let magic = u16::from_le_bytes(block.get(56..58)?.try_into().ok()?);
    let incompat = u32::from_le_bytes(block.get(96..100)?.try_into().ok()?);
    if magic != EXT4_MAGIC || incompat & EXT4_JOURNAL_DEV != 0 {
        return None;
    }
    let uuid: [u8; 16] = block.get(104..120)?.try_into().ok()?;
    (uuid != [0; 16]).then_some(Uuid(uuid))
}

/// A Btrfs member's filesystem UUID, devid and device count, from the
/// primary superblock. Identity only: the magic, the recorded offset, the
/// crc32c or xxhash64 checksum and the device item's filesystem, never
/// td-btrfs's mkfs geometry or feature set, since whether it mounts is the
/// kernel's.
pub fn btrfs(block: &[u8]) -> Result<Option<(Uuid, u64, u64)>, Error> {
    let Some(header) = Header::read(block) else {
        return Ok(None);
    };
    if header.offset != BTRFS_OFFSET {
        return Err(Error::Invalid("Btrfs superblock records another offset"));
    }
    let valid = match header.checksum_type {
        0 => header.checksum_valid(),
        1 => {
            let payload = block.get(32..).unwrap_or_default();
            format::get64(block, 0)? == xxhash64::checksum(payload)
        }
        kind => return Err(Error::ChecksumType(kind)),
    };
    if !valid {
        return Err(Error::Invalid("Btrfs superblock fails its checksum"));
    }
    let fsid = header.fsid;
    let incompat = format::get64(block, 188)?;
    // With METADATA_UUID the device items carry the metadata UUID, while
    // fsid stays the UUID the filesystem is known and mounted by.
    let owner = if incompat & BTRFS_METADATA_UUID != 0 {
        format::bytes::<16>(block, 571)?
    } else {
        fsid
    };
    if fsid == [0; 16] || format::bytes::<16>(block, 283)? != owner {
        return Err(Error::Invalid("Btrfs device item names another filesystem"));
    }
    let count = header.devices;
    let devid = format::get64(block, 201)?;
    // devid 0 is a running replace's target, not a member.
    if count == 0 || devid == 0 {
        return Err(Error::Invalid("Btrfs member numbering is inconsistent"));
    }
    Ok(Some((Uuid(fsid), devid, count)))
}

/// A filesystem UUID, its kind and, for Btrfs, `(devid, device count)`.
pub type Identity = (Uuid, Kind, Option<(u64, u64)>);

pub use crate::disk_name::supported_name;

pub fn device_number(text: &str) -> Option<(u64, u64)> {
    crate::disk_name::device_number(text).ok()
}

pub fn matching<P>(found: &[Found<P>], uuid: Uuid, kind: Kind) -> impl Iterator<Item = &Found<P>> {
    found
        .iter()
        .filter(move |entry| entry.uuid == uuid && entry.kind == kind)
}

/// Check the selected members without changing their mount order. Only
/// the scratch IDs are sorted. Removed Btrfs devices may leave gaps.
pub fn complete<P>(members: &[&Found<P>], kind: Kind, scratch: &mut [u64]) -> bool {
    if kind == Kind::Ext4 {
        return members.len() == 1;
    }
    let Some(ids) = scratch.get_mut(..members.len()) else {
        return false;
    };
    let count = members.len() as u64;
    for (slot, found) in ids.iter_mut().zip(members) {
        let Some((id, expected)) = found.member else {
            return false;
        };
        if id == 0 || expected != count {
            return false;
        }
        *slot = id;
    }
    ids.sort_unstable();
    !ids.is_empty() && ids.windows(2).all(|pair| pair.first() != pair.last())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_preserves_order_and_refuses_short_scratch() {
        let uuid = Uuid([1; 16]);
        let device = |id| Found {
            device: id,
            uuid,
            kind: Kind::Btrfs,
            member: Some((id, 2)),
        };
        let found = [device(5), device(1)];
        let members: Vec<_> = matching(&found, uuid, Kind::Btrfs).collect();
        assert!(!complete(&members, Kind::Btrfs, &mut [0]));
        assert!(complete(&members, Kind::Btrfs, &mut [0; 2]));
        assert_eq!(members.first().map(|m| m.device), Some(5));
    }

    #[test]
    fn ext4_superblock_names_its_uuid() {
        let mut block = vec![0u8; EXT4_BYTES];
        block[56..58].copy_from_slice(&EXT4_MAGIC.to_le_bytes());
        block[104..120].copy_from_slice(&[7; 16]);
        assert_eq!(ext4(&block), Some(Uuid([7; 16])));
        block[96..100].copy_from_slice(&EXT4_JOURNAL_DEV.to_le_bytes());
        assert_eq!(ext4(&block), None, "an external journal is no volume");
        block[96..100].copy_from_slice(&[0; 4]);
        block[56] = 0;
        assert_eq!(ext4(&block), None);
        assert_eq!(ext4(&block[..60]), None);
    }

    #[test]
    fn names_are_disks_and_partitions_only() {
        for name in ["sda", "sdb1", "vda", "vdz12", "nvme0n1", "nvme0n1p3"] {
            assert!(supported_name(name), "{name}");
        }
        for name in [
            "dm-0", "loop0", "ram0", "sr0", "zram0", "md0", "sd", "nvme0", "nvme0n1p", "sda1x",
        ] {
            assert!(!supported_name(name), "{name}");
        }
    }

    /// A superblock as btrfs-progs and the kernel write it for a member of
    /// someone else's filesystem, with nothing td's own mkfs would make.
    fn foreign(
        fsid: [u8; 16],
        devid: u64,
        count: u64,
        incompat: u64,
        dev_fsid: [u8; 16],
    ) -> Vec<u8> {
        let mut block = vec![0u8; BTRFS_SUPER];
        block[32..48].copy_from_slice(&fsid);
        block[48..56].copy_from_slice(&BTRFS_OFFSET.to_le_bytes());
        block[64..72].copy_from_slice(b"_BHRfS_M");
        block[136..144].copy_from_slice(&count.to_le_bytes());
        block[144..148].copy_from_slice(&4096u32.to_le_bytes());
        block[148..152].copy_from_slice(&32768u32.to_le_bytes());
        block[188..196].copy_from_slice(&incompat.to_le_bytes());
        block[201..209].copy_from_slice(&devid.to_le_bytes());
        block[283..299].copy_from_slice(&dev_fsid);
        block[571..587].copy_from_slice(&[0x5a; 16]);
        let sum = td_btrfs_format::crc32c::checksum(&block[32..]);
        block[0..4].copy_from_slice(&sum.to_le_bytes());
        block
    }

    #[test]
    fn foreign_multi_device_btrfs_is_identified_by_identity_alone() {
        const ZSTD: u64 = 1 << 4;
        let fsid = [0x11; 16];
        let block = foreign(fsid, 2, 2, 0x161 | ZSTD, fsid);
        assert_eq!(btrfs(&block).unwrap(), Some((Uuid(fsid), 2, 2)));
        // METADATA_UUID: the device item carries metadata_uuid instead.
        let changed = foreign(fsid, 3, 2, BTRFS_METADATA_UUID, [0x5a; 16]);
        assert_eq!(btrfs(&changed).unwrap(), Some((Uuid(fsid), 3, 2)));
        assert!(
            btrfs(&foreign(fsid, 1, 1, 0, [0x22; 16])).is_err(),
            "device of another fs"
        );
        assert!(
            btrfs(&foreign(fsid, 0, 2, 0, fsid)).is_err(),
            "replace target"
        );
        assert!(
            btrfs(&foreign([0; 16], 1, 1, 0, [0; 16])).is_err(),
            "nil fsid"
        );
        let mut moved = foreign(fsid, 1, 1, 0, fsid);
        moved[48..56].copy_from_slice(&(1u64 << 26).to_le_bytes());
        let sum = td_btrfs_format::crc32c::checksum(&moved[32..]);
        moved[0..4].copy_from_slice(&sum.to_le_bytes());
        assert!(btrfs(&moved).is_err(), "a mirror copy is not the primary");
        assert_eq!(btrfs(&vec![0u8; BTRFS_SUPER]).unwrap(), None, "no magic");
    }

    #[test]
    fn a_superblock_is_verified_by_the_checksum_it_names() {
        let fsid = [0x11; 16];
        let crc32c = foreign(fsid, 2, 2, 0, fsid);
        let mut xxhash = crc32c.clone();
        xxhash[196] = 1;
        let failed = Err(Error::Invalid("Btrfs superblock fails its checksum"));
        assert_eq!(btrfs(&xxhash), failed, "sealed with crc32c");
        let sum = td_btrfs_format::xxhash64::checksum(&xxhash[32..]);
        xxhash[..8].copy_from_slice(&sum.to_le_bytes());
        assert_eq!(btrfs(&xxhash), Ok(Some((Uuid(fsid), 2, 2))));
        // The kernel compares no more of the field than the checksum has.
        xxhash[8..32].fill(0xff);
        assert_eq!(btrfs(&xxhash), Ok(Some((Uuid(fsid), 2, 2))));
        for at in [0, 7, 32, 700, BTRFS_SUPER - 1] {
            xxhash[at] ^= 1;
            assert_eq!(btrfs(&xxhash), failed, "{at}");
            xxhash[at] ^= 1;
        }
        xxhash[196] = 0;
        assert_eq!(btrfs(&xxhash), failed, "sealed with xxhash64");
        for kind in [2, 3, 0x101] {
            let mut other = crc32c.clone();
            other[196..198].copy_from_slice(&u16::to_le_bytes(kind));
            assert_eq!(btrfs(&other), Err(Error::ChecksumType(kind)));
        }
    }
}
