//! Name what a disk holds, for a person about to erase it. The bytes are an
//! untrusted disk's: only signatures and superblocks at fixed offsets are
//! read, and a label is shown as printable ASCII in quotes.
use crate::{media, probe};
use core::fmt::{self, Write};
use td_btrfs_format::identity::Header;

/// Every signature known here lies in a volume's first bytes, the Btrfs
/// superblock last.
pub const HEAD: usize = probe::BTRFS_OFFSET as usize + probe::BTRFS_SUPER;
/// The most words one disk is given.
pub const WORDS: usize = 160;
/// Kept free for what names the partitions left out.
const REST: usize = 24;
/// What a disk without a known signature must have blank at both ends to
/// look empty: where partition tables, their copies and RAID records lie.
const ENDS: u64 = 1 << 20;

/// Signatures no more is read of: offset, bytes, words.
const SIGNATURES: &[(usize, &[u8], &str)] = &[
    (4096, &[0xfc, 0x4e, 0x2b, 0xa9], "part of a Linux RAID"),
    (0, &[0xfc, 0x4e, 0x2b, 0xa9], "part of a Linux RAID"),
    (512, b"LABELONE", "part of a Linux volume group (LVM)"),
    (3, b"NTFS    ", "Windows (NTFS)"),
    (3, b"-FVE-FS-", "Windows, encrypted (BitLocker)"),
    (0, b"XFSB", "Linux files (XFS)"),
    (4086, b"SWAPSPACE2", "Linux swap"),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Found {
    /// Nothing known, and both ends of the disk are blank.
    Empty,
    Unknown,
    /// The words say what.
    Named,
}

/// Printable ASCII, cut at `WORDS`.
pub struct Words {
    bytes: [u8; WORDS],
    used: usize,
    limit: usize,
}

impl Default for Words {
    fn default() -> Self {
        Self {
            bytes: [0; WORDS],
            used: 0,
            limit: WORDS,
        }
    }
}

impl Words {
    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..self.used)
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }
}

impl Write for Words {
    /// All of `text`, or an error and none of it.
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.used.checked_add(text.len()).ok_or(fmt::Error)?;
        if end > self.limit || !text.bytes().all(|byte| matches!(byte, b' '..=b'~')) {
            return Err(fmt::Error);
        }
        self.bytes
            .get_mut(self.used..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.used = end;
        Ok(())
    }
}

/// `, label "NAME"` for a label that is there: anything but printable ASCII
/// is a question mark, and so is a quote, so no label reads as td's words.
struct Label<'a>(&'a [u8]);

impl fmt::Display for Label<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = self.0.split(|byte| *byte == 0).next().unwrap_or_default();
        let text = text.trim_ascii();
        if text.is_empty() {
            return Ok(());
        }
        f.write_str(", label \"")?;
        for byte in text.iter().take(media::MAX_LABEL) {
            f.write_char(match byte {
                b'"' => '?',
                b' '..=b'~' => char::from(*byte),
                _ => '?',
            })?;
        }
        if text.len() > media::MAX_LABEL {
            f.write_str("...")?;
        }
        f.write_str("\"")
    }
}

/// Names what the volume starting with `head` holds; false when unknown.
/// `system` is the label td gives its own volume.
fn volume(head: &[u8], system: &str, out: &mut Words) -> Result<bool, fmt::Error> {
    let part = |from: usize, bytes: usize| {
        head.get(from..)
            .and_then(|rest| rest.get(..bytes))
            .unwrap_or_default()
    };
    if matches!(part(0, 6), b"LUKS\xba\xbe" | b"SKUL\xba\xbe") {
        // Only version 2 has a label.
        let label = if part(6, 2) == [0, 2] {
            part(24, 48)
        } else {
            &[]
        };
        if label.split(|byte| *byte == 0).next() == Some(system.as_bytes()) {
            write!(out, "td system, encrypted")?;
        } else {
            write!(out, "encrypted (LUKS){}", Label(label))?;
        }
        return Ok(true);
    }
    let at = probe::BTRFS_OFFSET as usize;
    let block = part(at, probe::BTRFS_SUPER);
    if let Some(header) = Header::read(block) {
        match probe::btrfs(block) {
            // td boots a volume with crc32c only.
            Ok(Some((_, _, 1)))
                if header.checksum_type == 0 && header.label == system.as_bytes() =>
            {
                write!(out, "td system")?
            }
            Ok(Some((_, _, 1))) => write!(out, "Btrfs{}", Label(header.label))?,
            Ok(Some((_, _, count))) => write!(
                out,
                "Btrfs, part of a RAID of {count} disks{}",
                Label(header.label)
            )?,
            _ => write!(out, "Btrfs td cannot read")?,
        }
        return Ok(true);
    }
    let ext4 = part(probe::EXT4_OFFSET as usize, probe::EXT4_BYTES);
    if probe::ext4(ext4).is_some() {
        let label = ext4.get(120..136).unwrap_or_default();
        write!(out, "Linux files (ext4){}", Label(label))?;
        return Ok(true);
    }
    for (offset, bytes, words) in SIGNATURES {
        if part(*offset, bytes.len()) == *bytes {
            out.write_str(words)?;
            return Ok(true);
        }
    }
    let boot = part(0, 512);
    if media::exfat(boot) {
        write!(out, "exFAT")?;
    } else if let Some(label) = media::fat(boot) {
        write!(out, "FAT{}", Label(label.unwrap_or_default().as_bytes()))?;
    } else if let Some(label) = media::iso9660(part(32 << 10, 2048)) {
        write!(
            out,
            "disc image{}",
            Label(label.unwrap_or_default().as_bytes())
        )?;
    } else if [2048, 4096]
        .iter()
        .any(|spacing| media::udf(part(32 << 10, 32 << 10), *spacing))
    {
        write!(out, "disc image (UDF)")?;
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// What the disk of `capacity` bytes holds, with the kernel's partitions as
/// their count and each one's start and length in bytes. `read` fills its
/// buffer from an offset, and its error is the answer; `scratch` is any
/// storage of at least `HEAD`.
pub fn disk<E>(
    capacity: u64,
    (count, partitions): (usize, impl Iterator<Item = (u64, u64)>),
    system: &str,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<(), E>,
    scratch: &mut [u8; HEAD],
    out: &mut Words,
) -> Result<Found, E> {
    let mut head = |start: u64, length: u64, buffer: &mut [u8; HEAD]| {
        let length = length.min(capacity.saturating_sub(start)).min(HEAD as u64) as usize;
        let (part, rest) = buffer.split_at_mut_checked(length).unwrap_or_default();
        rest.fill(0);
        read(start, part)
    };
    head(0, capacity, scratch)?;
    // One volume's words always fit: its longest label is cut.
    let whole = volume(scratch, system, out).unwrap_or(true);
    if count != 0 {
        let _ = write!(
            out,
            "{}{count} partition{}: ",
            if whole { "; " } else { "" },
            if count == 1 { "" } else { "s" }
        );
        out.limit = WORDS - REST;
        for (index, (start, length)) in partitions.take(count).enumerate() {
            head(start, length, scratch)?;
            let used = out.used;
            let named = (|| {
                if index != 0 {
                    out.write_str("; ")?;
                }
                if !volume(scratch, system, out)? {
                    out.write_str("unknown")?;
                }
                fmt::Result::Ok(())
            })();
            if named.is_err() {
                out.used = used;
                out.limit = WORDS;
                let more = count - index;
                let _ = write!(out, "{}{more} more", if index == 0 { "" } else { "; and " });
                break;
            }
        }
        return Ok(Found::Named);
    }
    if whole {
        return Ok(Found::Named);
    }
    for start in [0, capacity.saturating_sub(ENDS)] {
        let end = start.saturating_add(ENDS).min(capacity);
        let mut at = start;
        while at < end {
            let length = (end - at).min(HEAD as u64);
            head(at, length, scratch)?;
            if scratch.iter().any(|byte| *byte != 0) {
                return Ok(Found::Unknown);
            }
            at += length;
        }
    }
    Ok(Found::Empty)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const SIZE: usize = 8 << 20;

    fn btrfs(disk: &mut [u8], at: usize, count: u64, label: &[u8]) {
        let block = &mut disk[at + probe::BTRFS_OFFSET as usize..][..probe::BTRFS_SUPER];
        block[32..48].fill(7);
        block[48..56].copy_from_slice(&probe::BTRFS_OFFSET.to_le_bytes());
        block[64..72].copy_from_slice(b"_BHRfS_M");
        block[136..144].copy_from_slice(&count.to_le_bytes());
        block[201..209].copy_from_slice(&1u64.to_le_bytes());
        block[283..299].fill(7);
        block[299..][..label.len()].copy_from_slice(label);
        let sum = td_btrfs_format::crc32c::checksum(&block[32..]);
        block[0..4].copy_from_slice(&sum.to_le_bytes());
    }

    fn put(disk: &mut [u8], at: usize, bytes: &[u8]) {
        disk[at..][..bytes.len()].copy_from_slice(bytes);
    }

    fn named(disk: &[u8], partitions: &[(u64, u64)]) -> (Found, String) {
        let mut out = Words::default();
        let found = super::disk(
            disk.len() as u64,
            (partitions.len(), partitions.iter().copied()),
            "td-system",
            |at, buffer| {
                buffer.copy_from_slice(&disk[at as usize..][..buffer.len()]);
                Ok::<_, ()>(())
            },
            &mut [0; HEAD],
            &mut out,
        )
        .unwrap();
        (found, out.as_str().into())
    }

    #[test]
    fn a_blank_disk_looks_empty_and_an_unknown_one_does_not() {
        let mut disk = vec![0; SIZE];
        assert_eq!(named(&disk, &[]), (Found::Empty, String::new()));
        for at in [0, HEAD, ENDS as usize - 1, SIZE - ENDS as usize, SIZE - 1] {
            disk[at] = 1;
            assert_eq!(named(&disk, &[]), (Found::Unknown, String::new()), "{at}");
            disk[at] = 0;
        }
    }

    #[test]
    fn a_whole_disk_volume_is_named() {
        for (count, label, words) in [
            (
                2,
                &b"raid"[..],
                "Btrfs, part of a RAID of 2 disks, label \"raid\"",
            ),
            (1, b"photos", "Btrfs, label \"photos\""),
            (1, b"", "Btrfs"),
            (1, b"td-system", "td system"),
            // Not td's own, whatever it is called.
            (
                2,
                b"td-system",
                "Btrfs, part of a RAID of 2 disks, label \"td-system\"",
            ),
        ] {
            let mut disk = vec![0; SIZE];
            btrfs(&mut disk, 0, count, label);
            assert_eq!(named(&disk, &[]), (Found::Named, words.into()));
            // Its checksum fails: it still is no empty disk.
            disk[probe::BTRFS_OFFSET as usize + 700] ^= 1;
            assert_eq!(named(&disk, &[]).1, "Btrfs td cannot read");
        }
        for (at, bytes, words) in [
            (0, &b"LUKS\xba\xbe\0\x01"[..], "encrypted (LUKS)"),
            (4096, b"\xfc\x4e\x2b\xa9", "part of a Linux RAID"),
            (3, b"NTFS    ", "Windows (NTFS)"),
        ] {
            let mut disk = vec![0; SIZE];
            put(&mut disk, at, bytes);
            assert_eq!(named(&disk, &[]), (Found::Named, words.into()));
        }
        let mut disk = vec![0; SIZE];
        put(&mut disk, 0, b"LUKS\xba\xbe\0\x02");
        put(&mut disk, 24, b"td-system");
        assert_eq!(named(&disk, &[]).1, "td system, encrypted");
        put(&mut disk, 24, b"vault\0ttt");
        assert_eq!(named(&disk, &[]).1, "encrypted (LUKS), label \"vault\"");
        for spacing in [2048, 4096] {
            let mut disk = vec![0; SIZE];
            put(&mut disk, (32 << 10) + 1, b"BEA01");
            put(&mut disk, (32 << 10) + spacing + 1, b"NSR03");
            assert_eq!(named(&disk, &[]).1, "disc image (UDF)");
        }
    }

    #[test]
    fn a_volume_with_xxhash64_is_no_td_system() {
        for (count, label, words) in [
            (1, &b"td-system"[..], "Btrfs, label \"td-system\""),
            (
                2,
                b"raid",
                "Btrfs, part of a RAID of 2 disks, label \"raid\"",
            ),
        ] {
            let mut disk = vec![0; SIZE];
            btrfs(&mut disk, 0, count, label);
            let block = &mut disk[probe::BTRFS_OFFSET as usize..][..probe::BTRFS_SUPER];
            block[196] = 1;
            let sum = td_btrfs_format::xxhash64::checksum(&block[32..]);
            block[..8].copy_from_slice(&sum.to_le_bytes());
            assert_eq!(named(&disk, &[]), (Found::Named, words.into()));
            disk[probe::BTRFS_OFFSET as usize + 700] ^= 1;
            assert_eq!(named(&disk, &[]).1, "Btrfs td cannot read");
        }
    }

    #[test]
    fn a_label_cannot_speak_for_td() {
        let mut disk = vec![0; SIZE];
        btrfs(
            &mut disk,
            0,
            1,
            b"x\"; looks\x1b[2J \xe2\x80\xae empty and very long",
        );
        assert_eq!(
            named(&disk, &[]).1,
            "Btrfs, label \"x?; looks?[2J ??? empty and very...\""
        );
    }

    #[test]
    fn partitions_are_named_in_order_and_the_rest_counted() {
        let mib = 1u64 << 20;
        let mut disk = vec![0; SIZE];
        put(&mut disk, 3 * mib as usize + 3, b"NTFS    ");
        btrfs(&mut disk, 4 * mib as usize, 2, b"raid");
        let table = [(mib, mib), (3 * mib, mib), (4 * mib, mib)];
        assert_eq!(
            named(&disk, &table),
            (
                Found::Named,
                "3 partitions: unknown; Windows (NTFS); \
                 Btrfs, part of a RAID of 2 disks, label \"raid\""
                    .into()
            )
        );
        // A volume over the whole disk is named beside a partition.
        btrfs(&mut disk, 0, 2, b"raid");
        assert_eq!(
            named(&disk, &table[..1]).1,
            "Btrfs, part of a RAID of 2 disks, label \"raid\"; 1 partition: unknown"
        );
        let many = [(4 * mib, mib); 128];
        let (_, words) = named(&disk, &many);
        assert!(words.ends_with("; and 127 more"), "{words}");
        // One past the disk's end, or too short for a superblock.
        assert_eq!(
            named(&disk, &[(SIZE as u64, mib), (4 * mib, 4096)]).1,
            "Btrfs, part of a RAID of 2 disks, label \"raid\"; 2 partitions: unknown; unknown"
        );
    }

    #[test]
    fn a_failed_read_is_no_answer() {
        for bad in [0, 1 << 20, SIZE as u64 - 1] {
            let answer = super::disk(
                SIZE as u64,
                (
                    usize::from(bad == 1 << 20),
                    [(1 << 20, 1 << 20)]
                        .into_iter()
                        .take(usize::from(bad == 1 << 20)),
                ),
                "td-system",
                |at, buffer| {
                    buffer.fill(0);
                    if (at..at + buffer.len() as u64).contains(&bad) {
                        Err("unreadable")
                    } else {
                        Ok(())
                    }
                },
                &mut [0; HEAD],
                &mut Words::default(),
            );
            assert_eq!(answer, Err("unreadable"), "{bad}");
        }
    }
}
