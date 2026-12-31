//! Removable media signatures, labels, reply grammar and watcher state.
use crate::probe;
use td_std::collections::BTreeSet;
use td_std::prelude::*;

pub const MAX_LABEL: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Media {
    Vfat,
    Exfat,
    Ext4,
    Iso9660,
    Udf,
}

impl Media {
    pub fn word(self) -> &'static str {
        match self {
            Self::Vfat => "vfat",
            Self::Exfat => "exfat",
            Self::Ext4 => "ext4",
            Self::Iso9660 => "iso9660",
            Self::Udf => "udf",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        [
            Self::Vfat,
            Self::Exfat,
            Self::Ext4,
            Self::Iso9660,
            Self::Udf,
        ]
        .into_iter()
        .find(|media| media.word() == word)
    }

    /// The `-o` words: never devices, setuid or programs; the owner's
    /// files where the filesystem can say so.
    pub fn options(self, uid: u32, gid: u32, read_only: bool) -> String {
        let base = if read_only || matches!(self, Self::Iso9660 | Self::Udf) {
            "nodev,nosuid,noexec,ro"
        } else {
            "nodev,nosuid,noexec"
        };
        // ext4 keeps inode owners and overrides a volume's errors=panic.
        match self {
            Self::Vfat | Self::Exfat => {
                format!("{base},uid={uid},gid={gid},umask=077,errors=remount-ro")
            }
            Self::Iso9660 | Self::Udf => format!("{base},uid={uid},gid={gid}"),
            Self::Ext4 => format!("{base},errors=remount-ro"),
        }
    }
}

pub fn trimmed(bytes: &[u8]) -> Option<String> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    let text = String::from_utf8_lossy(bytes.get(..end)?)
        .trim()
        .to_string();
    (!text.is_empty()).then_some(text)
}

/// FAT12/16/32 from its boot sector, with the BPB's volume label.
pub fn fat(sector: &[u8]) -> Option<Option<String>> {
    if sector.get(510..512)? != [0x55, 0xaa] {
        return None;
    }
    let per_sector = u16::from_le_bytes(sector.get(11..13)?.try_into().ok()?);
    if !matches!(per_sector, 512 | 1024 | 2048 | 4096) || *sector.get(13)? == 0 {
        return None;
    }
    let label = if sector.get(82..90)? == b"FAT32   " {
        sector.get(71..82)?
    } else if matches!(sector.get(54..62)?, b"FAT12   " | b"FAT16   " | b"FAT     ") {
        sector.get(43..54)?
    } else {
        return None;
    };
    Some(trimmed(label).filter(|label| label != "NO NAME"))
}

/// exFAT from its boot sector; its label lives in a directory entry, so
/// none is read.
pub fn exfat(sector: &[u8]) -> bool {
    sector.get(3..11) == Some(b"EXFAT   ".as_slice()) && sector.get(510..512) == Some(&[0x55, 0xaa])
}

/// ISO 9660's primary volume descriptor (sector 16) and its volume id.
pub fn iso9660(descriptor: &[u8]) -> Option<Option<String>> {
    if descriptor.first() != Some(&1) || descriptor.get(1..6)? != b"CD001" {
        return None;
    }
    Some(trimmed(descriptor.get(40..72)?))
}

/// UDF's volume recognition sequence from 32 KiB: BEA01, then NSR02 or
/// NSR03, its descriptors `spacing` apart (the larger of 2048 and the
/// block size).
pub fn udf(sectors: &[u8], spacing: usize) -> bool {
    if spacing == 0 {
        return false;
    }
    let mut begun = false;
    for sector in sectors.chunks(spacing) {
        match sector.get(1..6) {
            Some(b"BEA01") => begun = true,
            Some(b"NSR02") | Some(b"NSR03") if begun => return true,
            Some(b"CD001") | Some(b"BOOT2") | Some(b"CDW02") | Some(b"TEA01") => {}
            _ => return false,
        }
    }
    false
}

fn le32(block: &[u8], at: usize) -> u32 {
    block
        .get(at..at + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}

/// Why an ext4 superblock is not mounted from a stick: one that names an
/// external journal device makes the kernel open a device the stick
/// chose, and one carrying its own mount options chooses them.
pub fn ext4_refusal(block: &[u8]) -> Option<&'static str> {
    const HAS_JOURNAL: u32 = 0x4;
    let journaled = le32(block, 0x5c) & HAS_JOURNAL != 0;
    if journaled && (le32(block, 0xe0) == 0 || le32(block, 0xe4) != 0) {
        return Some("names an external journal");
    }
    if block.get(0x200).is_some_and(|byte| *byte != 0) {
        return Some("carries its own mount options");
    }
    None
}

/// Root's reading of that line. The bytes came from a medium's parser, so
/// nothing is taken unchecked: an unknown word or a second line is a
/// refusal, a reason is reduced to printable ASCII before it reaches a
/// reply, and the caller still maps a label through `label_name`.
pub fn parse_identity(reply: &str) -> Result<Option<(Media, Option<String>)>, String> {
    let line = reply
        .strip_suffix('\n')
        .filter(|line| !line.contains('\n'))
        .ok_or("the identify worker's reply is not one line")?;
    if line == "none" {
        return Ok(None);
    }
    if let Some(why) = line.strip_prefix("error ") {
        return Err(printable(why));
    }
    let found = line
        .strip_prefix("ok ")
        .ok_or("the identify worker's reply is malformed")?;
    let (word, label) = found
        .split_once(' ')
        .map_or((found, None), |(word, label)| (word, Some(label)));
    let media =
        Media::from_word(word).ok_or("the identify worker named no filesystem td mounts")?;
    Ok(Some((media, label.map(str::to_string))))
}

pub fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(MAX_LABEL * 4)
        .collect()
}

/// Whether `/proc/self/status` shows a process with no root uid or gid in any
/// column and no permitted, effective or ambient capability. The worker asks
/// before it reads a byte, so a launch that kept privilege refuses rather than
/// parses as root.
pub fn unprivileged(status: &str) -> bool {
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
    };
    let clear = |name: &str| {
        field(name).is_some_and(|ids| {
            let mut columns = ids.split_whitespace();
            (0..4).all(|_| columns.next().is_some_and(|id| id != "0")) && columns.next().is_none()
        })
    };
    clear("Uid")
        && clear("Gid")
        && ["CapPrm", "CapEff", "CapAmb"].into_iter().all(|name| {
            field(name).is_some_and(|set| set.trim().bytes().all(|digit| digit == b'0'))
        })
}

/// The owner's name and primary group from `/etc/passwd`.
pub fn owner(passwd: &str, uid: u32) -> Option<(&str, u32)> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let parsed: u32 = fields.nth(1)?.parse().ok()?;
        let gid: u32 = fields.next()?.parse().ok()?;
        (parsed == uid
            && name.chars().any(|c| c.is_ascii_alphanumeric())
            && label_chars(name).eq(name.chars()))
        .then_some((name, gid))
    })
}

/// A private group must have a matching record and no alias for its gid.
pub fn private_group(group: &str, user: &str, gid: u32) -> bool {
    let mut found = false;
    for line in group.lines() {
        let mut fields = line.split(':');
        let name = fields.next();
        if fields.nth(1).and_then(|g| g.parse::<u32>().ok()) != Some(gid) {
            continue;
        }
        if name != Some(user) {
            return false;
        }
        found |= fields
            .next()
            .is_some_and(|members| members.split(',').all(|m| m.is_empty() || m == user))
            && fields.next().is_none();
    }
    found
}

/// A label as a mount-point name: `[A-Za-z0-9._-]`, at most 32, never
/// starting with `.` or `-`.
pub fn label_name(label: &str) -> Option<String> {
    let name: String = label_chars(label).collect();
    name.chars()
        .any(|c| c.is_ascii_alphanumeric())
        .then_some(name)
}
fn label_chars(label: &str) -> impl Iterator<Item = char> + '_ {
    label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .skip_while(|c| matches!(c, '.' | '-'))
        .take(MAX_LABEL)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Mount(&'a str),
    Unmount(&'a str),
    Eject(&'a str),
    List,
    /// A whole disk's bytes to the caller.
    Read(&'a str),
    /// The caller's image over a whole disk.
    Write(&'a str),
}

pub fn request(text: &str) -> Option<Request<'_>> {
    if text == "list" {
        return Some(Request::List);
    }
    let (op, name) = text.split_once(' ')?;
    let canonical =
        || name.bytes().any(|c| c.is_ascii_alphanumeric()) && label_chars(name).eq(name.chars());
    match op {
        "mount" if media_name(name) => Some(Request::Mount(name)),
        "unmount" if canonical() => Some(Request::Unmount(name)),
        "eject" if canonical() => Some(Request::Eject(name)),
        "read" if media_name(name) => Some(Request::Read(name)),
        "write" if media_name(name) => Some(Request::Write(name)),
        _ => None,
    }
}

/// A mounted label takes priority over a device with the same name.
pub fn resolve<'a>(owned: &'a [(String, String)], which: &str) -> Option<(&'a str, &'a str)> {
    let (device, leaf) = owned
        .iter()
        .find(|(_, leaf)| leaf == which)
        .or_else(|| owned.iter().find(|(device, _)| device == which))?;
    Some((device, leaf))
}

#[derive(Debug, Eq, PartialEq)]
pub enum Check {
    Removable,
    Unheld,
    Unpartitioned,
    Present,
}
pub fn candidate(name: &str, mut passes: impl FnMut(Check) -> bool) -> bool {
    media_name(name)
        && [
            Check::Removable,
            Check::Unheld,
            Check::Unpartitioned,
            Check::Present,
        ]
        .into_iter()
        .all(&mut passes)
}

/// Block device names removable media take: `sd*` disks and partitions,
/// and `mmcblkN` with `pM` partitions.
pub fn media_name(name: &str) -> bool {
    if name.starts_with("sd") {
        return probe::supported_name(name);
    }
    let Some(rest) = name.strip_prefix("mmcblk") else {
        return false;
    };
    let (card, part) = rest
        .split_once('p')
        .map_or((rest, None), |(c, p)| (c, Some(p)));
    let number = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    number(card) && part.is_none_or(number)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lock {
    Unlocked,
    Locked,
    /// The compositor did not answer, or answered something else.
    Unknown,
}

pub fn lock_reply(reply: &str) -> Lock {
    match reply {
        "ok\nunlocked\n" => Lock::Unlocked,
        "ok\nlocked\n" => Lock::Locked,
        _ => Lock::Unknown,
    }
}

/// What the watcher does with the candidates present now, given the lock
/// state: the names to ask mounted, and the names passed over. `asked`
/// holds every name already decided, mounted or passed over, until it
/// leaves.
pub fn step(
    asked: &mut BTreeSet<String>,
    present: &BTreeSet<String>,
    lock: Lock,
) -> (Vec<String>, Vec<String>) {
    asked.retain(|name| present.contains(name));
    let mount = match lock {
        Lock::Unknown => return (Vec::new(), Vec::new()),
        Lock::Locked => false,
        Lock::Unlocked => true,
    };
    let fresh: Vec<String> = present.difference(asked).cloned().collect();
    asked.extend(fresh.iter().cloned());
    if mount {
        (fresh, Vec::new())
    } else {
        (Vec::new(), fresh)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    #[test]
    fn account_names_must_survive_label_mapping_unchanged() {
        for name in [
            "",
            "___",
            ".hidden",
            "-dash",
            "a/b",
            "é",
            "123456789012345678901234567890123",
        ] {
            assert_eq!(owner(&format!("{name}:x:42:7:"), 42), None);
        }
        assert_eq!(owner("short:x:42\n_a-1.b:x:42:7", 42), Some(("_a-1.b", 7)));
    }

    #[test]
    fn private_group_checks_aliases_even_after_a_valid_entry() {
        let good = "me:x:7:me,\n";
        assert!(private_group(good, "me", 7));
        for alias in ["other:x:7", "other:x:7:", "other:x:7::extra"] {
            assert!(!private_group(&format!("{good}{alias}"), "me", 7));
        }
        assert!(!private_group("me:x:7::extra", "me", 7));
        assert!(!private_group("me:x:7", "me", 7));
    }

    fn boot(kind: &[u8], at: usize, label: &[u8], label_at: usize) -> Vec<u8> {
        let mut sector = vec![0u8; 512];
        sector[11..13].copy_from_slice(&512u16.to_le_bytes());
        sector[13] = 8;
        sector[at..at + kind.len()].copy_from_slice(kind);
        sector[label_at..label_at + label.len()].copy_from_slice(label);
        sector[510] = 0x55;
        sector[511] = 0xaa;
        sector
    }

    #[test]
    fn fat_and_exfat_boot_sectors_are_told_apart_with_labels() {
        let fat32 = boot(b"FAT32   ", 82, b"CAMERA     ", 71);
        assert_eq!(fat(&fat32), Some(Some("CAMERA".into())));
        let fat16 = boot(b"FAT16   ", 54, b"NO NAME    ", 43);
        assert_eq!(fat(&fat16), Some(None));
        let mut bad = fat32.clone();
        bad[511] = 0;
        assert_eq!(fat(&bad), None);
        let mut sectors = fat32.clone();
        sectors[11..13].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(fat(&sectors), None, "implausible sector size");
        let mut ex = vec![0u8; 512];
        ex[3..11].copy_from_slice(b"EXFAT   ");
        ex[510] = 0x55;
        ex[511] = 0xaa;
        assert!(exfat(&ex));
        assert!(!exfat(&fat32));
        assert_eq!(fat(&ex), None);
    }

    #[test]
    fn optical_descriptors_identify_iso9660_and_udf() {
        let mut pvd = vec![0u8; 2048];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[40..51].copy_from_slice(b"DEBIAN_13  ");
        assert_eq!(iso9660(&pvd), Some(Some("DEBIAN_13".into())));
        pvd[0] = 2;
        assert_eq!(iso9660(&pvd), None, "a supplementary descriptor");
        let mut vrs = vec![0u8; 2048 * 3];
        vrs[1..6].copy_from_slice(b"CD001");
        vrs[2048 + 1..2048 + 6].copy_from_slice(b"BEA01");
        vrs[4096 + 1..4096 + 6].copy_from_slice(b"NSR03");
        assert!(udf(&vrs, 2048));
        assert!(!udf(&vrs, 0));
        vrs[2048 + 1..2048 + 6].copy_from_slice(b"XXXXX");
        assert!(!udf(&vrs, 2048), "no BEA01 first");
        let mut wide = vec![0u8; 4096 * 3];
        wide[4096 + 1..4096 + 6].copy_from_slice(b"BEA01");
        wide[8192 + 1..8192 + 6].copy_from_slice(b"NSR03");
        wide[1..6].copy_from_slice(b"CD001");
        assert!(udf(&wide, 4096), "4 KiB blocks space the sequence wider");
    }

    #[test]
    fn requests_use_canonical_names_and_prefer_label_matches() {
        for name in [
            "ok",
            "-first",
            ".dot",
            "_",
            "with space",
            "a/b",
            "ümlaut",
            &"x".repeat(MAX_LABEL + 1),
        ] {
            assert_eq!(
                request(&format!("eject {name}")).is_some(),
                label_name(name).as_deref() == Some(name)
            );
        }
        assert_eq!(request("mount sda1"), Some(Request::Mount("sda1")));
        assert_eq!(request("mount sda1 "), None);
        assert_eq!(request("read mmcblk0"), Some(Request::Read("mmcblk0")));
        assert_eq!(request("write sdc"), Some(Request::Write("sdc")));
        assert_eq!(request("write sdc 1"), None);
        assert_eq!(request("read ../sda"), None);
        assert_eq!(request("read vda"), None);
        let owned = [
            ("sda".into(), "backup".into()),
            ("sdb".into(), "sda".into()),
        ];
        assert_eq!(resolve(&owned, "sda"), Some(("sdb", "sda")));
        let mut checks = Vec::new();
        assert!(!candidate("sda", |step| {
            checks.push(step);
            false
        }));
        assert_eq!(checks, [Check::Removable]);
    }
    #[test]
    fn labels_become_safe_names() {
        assert_eq!(label_name("CAMERA").as_deref(), Some("CAMERA"));
        assert_eq!(label_name("My Disk/2").as_deref(), Some("My_Disk_2"));
        assert_eq!(label_name("../etc").as_deref(), Some("_etc"));
        assert_eq!(label_name("..").as_deref(), None);
        assert_eq!(label_name("   ").as_deref(), None);
        assert_eq!(label_name(&"a".repeat(40)).unwrap().len(), MAX_LABEL);
        assert_eq!(label_name("-x").as_deref(), Some("x"));
    }

    #[test]
    fn media_names_and_options() {
        for name in ["sdc", "sdc1", "mmcblk0", "mmcblk0p1"] {
            assert!(media_name(name), "{name}");
        }
        for name in [
            "nvme0n1",
            "vda",
            "mmcblk",
            "mmcblk0p",
            "mmcblk0boot0",
            "loop0",
        ] {
            assert!(!media_name(name), "{name}");
        }
        assert_eq!(
            Media::Vfat.options(1000, 100, false),
            "nodev,nosuid,noexec,uid=1000,gid=100,umask=077,errors=remount-ro"
        );
        assert_eq!(
            Media::Iso9660.options(1000, 100, false),
            "nodev,nosuid,noexec,ro,uid=1000,gid=100"
        );
        assert_eq!(
            Media::Ext4.options(1000, 100, true),
            "nodev,nosuid,noexec,ro,errors=remount-ro"
        );
        assert_eq!(
            Media::Exfat.options(1000, 100, true),
            "nodev,nosuid,noexec,ro,uid=1000,gid=100,umask=077,errors=remount-ro"
        );
        assert_eq!(
            Media::Udf.options(1000, 100, false),
            "nodev,nosuid,noexec,ro,uid=1000,gid=100"
        );
        let mut sb = vec![0u8; 1024];
        assert_eq!(ext4_refusal(&sb), None);
        sb[0x5c] = 0x4;
        assert_eq!(ext4_refusal(&sb), Some("names an external journal"));
        sb[0xe0] = 8;
        assert_eq!(ext4_refusal(&sb), None, "an internal journal at inode 8");
        sb[0x200..0x20c].copy_from_slice(b"errors=panic");
        assert_eq!(ext4_refusal(&sb), Some("carries its own mount options"));
    }

    #[test]
    fn the_watcher_mounts_only_what_arrives_while_unlocked() {
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
        let none: (Vec<String>, Vec<String>) = (vec![], vec![]);
        let mut asked = BTreeSet::new();
        assert_eq!(step(&mut asked, &set(&["sdc1"]), Lock::Unknown), none);
        assert!(asked.is_empty(), "an unknown state decides nothing");
        asked.insert("sdd1".into());
        assert_eq!(step(&mut asked, &set(&["sdc1"]), Lock::Unknown), none);
        assert!(
            asked.is_empty(),
            "unplugging still clears an earlier decision"
        );
        assert_eq!(
            step(&mut asked, &set(&["sdc1"]), Lock::Locked),
            (vec![], vec!["sdc1".to_string()])
        );
        assert_eq!(
            step(&mut asked, &set(&["sdc1", "sdd1"]), Lock::Unlocked),
            (vec!["sdd1".to_string()], vec![]),
            "sdc1 arrived behind the lock and stays passed over"
        );
        assert_eq!(step(&mut asked, &set(&["sdd1"]), Lock::Unlocked), none);
        assert_eq!(
            step(&mut asked, &set(&["sdc1", "sdd1"]), Lock::Unlocked),
            (vec!["sdc1".to_string()], vec![]),
            "replugged"
        );
        assert_eq!(lock_reply("ok\nunlocked\n"), Lock::Unlocked);
        assert_eq!(lock_reply("ok\nlocked\n"), Lock::Locked);
        assert_eq!(lock_reply("error no such request\n"), Lock::Unknown);
    }
}
