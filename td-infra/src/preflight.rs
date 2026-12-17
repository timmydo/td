//! Check the public inputs to build-server-image without opening provider connections.
use crate::profile::{Profile, Result};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use td_btrfs_format::{
    format::{SECTORSIZE, SUPER_OFFSET, SUPER_SIZE},
    superblock::Super,
};
use td_encoding as encoding;

#[path = "../../recipes/src/bin/td_recipe_eval/checks/native_boot/enrollment.rs"]
mod enrollment;
#[path = "../../engine/src/gpt.rs"]
#[allow(dead_code, reason = "the preflight reads, the fixtures write")]
#[cfg_attr(
    test,
    allow(
        clippy::indexing_slicing,
        clippy::type_complexity,
        clippy::unwrap_used,
        clippy::panic,
        clippy::expect_used
    )
)]
mod gpt;
#[path = "../../td-boot/src/protocol.rs"]
#[allow(
    dead_code,
    reason = "only the installed disk constants serve preflight"
)]
mod protocol;

const MAX_INPUT: u64 = 64 * 1024;
const SECTOR: u64 = 512;
const RAW: &str = "invalid td server disk";
const KEY: &str = "login, admin and forge operator need distinct Ed25519 public keys";

fn read(path: &str) -> Result<Vec<u8>> {
    td_fs::read_bounded_real_file(Path::new(path), "public input", MAX_INPUT)
        .map_err(|_| "expected regular public input of at most 64 KiB")
}

fn text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| "public input is not UTF-8")
}

fn one(bytes: &[u8]) -> Result<&str> {
    let mut lines = text(bytes)?.lines();
    let key = enrollment::key_blob(lines.next().ok_or(KEY)?)?;
    if lines.next().is_some() {
        return Err("expected one admin or operator key");
    }
    Ok(key)
}

fn identities(login: &str, admin: &str, operator: &str) -> Result<usize> {
    if admin == operator {
        return Err(KEY);
    }
    let mut seen = [None; enrollment::MAX_KEYS];
    let mut count = 0;
    for line in login
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let key = enrollment::key_blob(line)?;
        if key == operator || key == admin {
            return Err(KEY);
        }
        if !seen.contains(&Some(key)) {
            *seen.get_mut(count).ok_or("too many login keys")? = Some(key);
            count += 1;
        }
    }
    if count == 0 {
        return Err(KEY);
    }
    Ok(count)
}

pub(super) fn run(
    p: &Profile<'_>,
    dir: &str,
    login: &str,
    admin: &str,
    raw: Option<&str>,
    out: &mut impl Write,
) -> Result<()> {
    // Strip trailing slashes and dot components before lstat can follow a link.
    let dir = Path::new(dir)
        .components()
        .as_path()
        .to_str()
        .ok_or("invalid enrollment path")?;
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Err("expected a forge enrollment directory");
    }
    let setting = |name: &str| {
        let mut storage = [0; 4096];
        let path = td_alloc::format_into(&mut storage, format_args!("{dir}/{name}"))
            .map_err(|_| "enrollment path too long")?;
        read(path)
    };
    let logins = identities(
        text(&read(login)?)?,
        one(&read(admin)?)?,
        one(&setting("operator.pub")?)?,
    )?;
    if !matches!(text(&setting("listen")?)?, "direct" | "direct\n") {
        return Err("expected direct HTTPS listeners");
    }
    for (name, expected) in [("public", p.public()), ("review", p.review())] {
        if enrollment::web_host(text(&setting(name)?)?)? != expected {
            return Err("forge HTTPS names disagree with profile");
        }
    }
    let primary = setting("primary")?;
    let backup = setting("backup")?;
    let (primary, backup) = (text(&primary)?, text(&backup)?);
    enrollment::destinations(primary, backup, text(&setting("known_hosts")?)?)?;
    let local = |s: &str| matches!(s.trim_end(), "local sha1" | "local sha256");
    let receivers = usize::from(local(primary)) + usize::from(local(backup));
    if receivers == 2 && primary.trim_end() != backup.trim_end() {
        return Err("local receivers require the same object format");
    }
    if let Some(path) = raw {
        disk(Path::new(path), p.disk_gib())?;
    }
    writeln!(out,r#"{{"type":"preflight","machine":"{}","public":"{}","review":"{}","login_keys":{logins},"local_receivers":{receivers},"disk_gib":{},"disk_checked":{}}}"#,p.name(),p.public(),p.review(),p.disk_gib(),raw.is_some()).map_err(|_|"output failed")
}

fn disk(path: &Path, gib: u16) -> Result<()> {
    let (file, meta) = td_fs::open_real_file(path, "disk").map_err(|_| RAW)?;
    file.try_lock_shared().map_err(|_| "disk is busy")?;
    let bytes = u64::from(gib) << 30;
    if meta.len() != bytes {
        return Err("disk length differs from profile");
    }
    let mut primary = [0; 34 * 512];
    let mut backup = [0; 33 * 512];
    file.read_exact_at(&mut primary, 0).map_err(|_| RAW)?;
    let offset = bytes - backup.len() as u64;
    file.read_exact_at(&mut backup, offset).map_err(|_| RAW)?;
    let table =
        gpt::parse(&primary, &backup, SECTOR).map_err(|_| "invalid primary or backup GPT")?;
    let [esp, volume] = table.partitions.as_slice() else {
        return Err(RAW);
    };
    let start = protocol::PARTITION_ALIGN_BYTES / SECTOR;
    let end = start + protocol::ESP_BYTES / SECTOR;
    let last = gpt::last_usable_lba(SECTOR, bytes / SECTOR).map_err(|_| RAW)?;
    if table.disk_sectors != bytes / SECTOR
        || table.first_usable_lba != gpt::first_usable_lba(SECTOR).map_err(|_| RAW)?
        || table.last_usable_lba != last
        || table.disk_guid == gpt::Guid::ZERO
        || esp.type_guid != gpt::TYPE_ESP
        || esp.name != protocol::ESP_PARTITION_NAME
        || esp.start_lba != start
        || esp.end_lba != end - 1
        || volume.type_guid != gpt::TYPE_LINUX_FS
        || volume.name != protocol::VOLUME_PARTITION_NAME
        || volume.start_lba != end
        || volume.end_lba != last
        || esp.attributes != 0
        || volume.attributes != 0
    {
        return Err(RAW);
    }
    let mut boot = [0; 512];
    file.read_exact_at(&mut boot, start * SECTOR)
        .map_err(|_| RAW)?;
    if boot.get(82..90) != Some(b"FAT32   ") || !boot.ends_with(&[0x55, 0xaa]) {
        return Err("missing FAT32 boot sector");
    }
    let mut superblock = [0; SUPER_SIZE];
    file.read_exact_at(&mut superblock, end * SECTOR + SUPER_OFFSET)
        .map_err(|_| RAW)?;
    let volume = Super::parse(&superblock, SUPER_OFFSET).map_err(|_| "invalid Btrfs superblock")?;
    let sector = u64::from(SECTORSIZE);
    let formatted = (last + 1 - end) * SECTOR / sector * sector;
    if volume.total_bytes != formatted || volume.dev_total_bytes != formatted {
        return Err("Btrfs volume does not fit the td partition plan");
    }
    let version = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec(),
        )
    };
    if version(&meta) != version(&fs::symlink_metadata(path).map_err(|_| RAW)?) {
        return Err("disk changed during preflight");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used)]
    use super::*;
    use td_btrfs_format::format::{NODESIZE, SUPER_MAGIC};

    #[test]
    fn sparse_server_disk_needs_both_tables_and_both_filesystem_headers() {
        let dir = td_fs::TempDir::new("td-infra-disk-check").unwrap();
        let path = dir.join("disk.raw");
        let file = fs::File::create(&path).unwrap();
        let bytes = 10u64 << 30;
        file.set_len(bytes).unwrap();
        let first = protocol::PARTITION_ALIGN_BYTES / SECTOR;
        let second = first + protocol::ESP_BYTES / SECTOR;
        let last = gpt::last_usable_lba(SECTOR, bytes / SECTOR).unwrap();
        let layout = gpt::Layout {
            disk_guid: gpt::Guid([3; 16]),
            sector_size: SECTOR,
            disk_sectors: bytes / SECTOR,
            align_sectors: first,
            partitions: vec![
                gpt::Partition {
                    type_guid: gpt::TYPE_ESP,
                    unique_guid: gpt::Guid([1; 16]),
                    start_lba: first,
                    end_lba: second - 1,
                    attributes: 0,
                    name: protocol::ESP_PARTITION_NAME.into(),
                },
                gpt::Partition {
                    type_guid: gpt::TYPE_LINUX_FS,
                    unique_guid: gpt::Guid([2; 16]),
                    start_lba: second,
                    end_lba: last,
                    attributes: 0,
                    name: protocol::VOLUME_PARTITION_NAME.into(),
                },
            ],
        };
        let table = gpt::build(&layout).unwrap();
        file.write_all_at(&table.primary, table.primary_offset)
            .unwrap();
        file.write_all_at(&table.backup, table.backup_offset)
            .unwrap();
        assert_eq!(disk(&path, 10), Err("missing FAT32 boot sector"));
        file.write_all_at(b"FAT32   ", first * SECTOR + 82).unwrap();
        file.write_all_at(&[0x55, 0xaa], first * SECTOR + 510)
            .unwrap();
        assert_eq!(disk(&path, 10), Err("invalid Btrfs superblock"));
        let mut block = [0u8; SUPER_SIZE];
        block[48..56].copy_from_slice(&SUPER_OFFSET.to_le_bytes());
        block[64..72].copy_from_slice(SUPER_MAGIC);
        let formatted = (last + 1 - second) * SECTOR / 4096 * 4096;
        block[112..120].copy_from_slice(&formatted.to_le_bytes());
        block[209..217].copy_from_slice(&formatted.to_le_bytes());
        block[136..144].copy_from_slice(&1u64.to_le_bytes());
        block[201..209].copy_from_slice(&1u64.to_le_bytes());
        block[144..148].copy_from_slice(&SECTORSIZE.to_le_bytes());
        block[148..152].copy_from_slice(&NODESIZE.to_le_bytes());
        let crc = td_btrfs_format::crc32c::checksum(&block[32..]);
        block[..4].copy_from_slice(&crc.to_le_bytes());
        let offset = second * SECTOR + SUPER_OFFSET;
        file.write_all_at(&block, offset).unwrap();
        disk(&path, 10).unwrap();
        assert_eq!(disk(&path, 11), Err("disk length differs from profile"));
        file.try_lock().unwrap();
        assert_eq!(disk(&path, 10), Err("disk is busy"));
        file.unlock().unwrap();
        file.write_all_at(&[1], offset + 300).unwrap();
        assert_eq!(disk(&path, 10), Err("invalid Btrfs superblock"));
        file.write_all_at(&block, offset).unwrap();
        file.write_all_at(&[0], bytes - SECTOR).unwrap();
        assert_eq!(disk(&path, 10), Err("invalid primary or backup GPT"));

        // Both copies agree, with valid checksums, on impossible geometry or identity.
        for (first_usable, last_usable, guid) in [
            (1, last, layout.disk_guid),
            (34, layout.disk_sectors, layout.disk_guid),
            (34, last, gpt::Guid::ZERO),
        ] {
            for (addr, src) in [
                (SECTOR, &table.primary[512..1024]),
                (bytes - SECTOR, &table.backup[table.backup.len() - 512..]),
            ] {
                let mut header = src.to_vec();
                header[40..48].copy_from_slice(&u64::to_le_bytes(first_usable));
                header[48..56].copy_from_slice(&last_usable.to_le_bytes());
                header[56..72].copy_from_slice(&guid.0);
                header[16..20].fill(0);
                let crc = crate::crc32::crc32(&header[..gpt::HEADER_SIZE as usize]);
                header[16..20].copy_from_slice(&crc.to_le_bytes());
                file.write_all_at(&header, addr).unwrap();
            }
            assert_eq!(disk(&path, 10), Err(RAW));
        }
    }
}
