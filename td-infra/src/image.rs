//! Google Compute Engine manual import. One old GNU sparse member, disk.raw.
//! Omit zero runs before framing the already compressed system in gzip.
use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

#[path = "../../engine/src/crc32.rs"]
#[allow(dead_code, reason = "gzip uses only the incremental checksum")]
mod crc32;

const GIB: u64 = 1 << 30;
const TILES: usize = 1 << 16;
const BUFFER: usize = 32 * 1024;

pub(super) fn package(input: &Path, output: &Path, gib: u16) -> io::Result<()> {
    if !output.as_os_str().as_encoded_bytes().ends_with(b".tar.gz") {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = output.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match fs::symlink_metadata(output) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let directory = File::open(parent)?;
    let (source, before) = td_fs::open_real_file(input, "raw image")?;
    source.try_lock_shared()?;
    let size = before.len();
    if !(GIB..=2048 * GIB).contains(&size) || size != u64::from(gib) * GIB {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    publish(&directory, name, &source, &before)
}

fn publish(
    directory: &File,
    name: &std::ffi::OsStr,
    source: &File,
    before: &Metadata,
) -> io::Result<()> {
    td_fs::replace_stream_strict(
        directory,
        name,
        0o600,
        |stage| {
            encode(source, before.len(), stage)?;
            let version = |m: &Metadata| {
                (
                    m.len(),
                    m.ctime(),
                    m.ctime_nsec(),
                    m.mtime(),
                    m.mtime_nsec(),
                )
            };
            if version(before) != version(&source.metadata()?) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        },
        |stage, destination| {
            fs::hard_link(stage, destination)?;
            fs::remove_file(stage)
        },
    )?;
    Ok(())
}

fn encode(source: &File, size: u64, output: &mut File) -> io::Result<()> {
    // Whole GiB disks divide exactly. Even the smallest tile is sector aligned.
    let grain = size / TILES as u64;
    let mut map = [false; TILES];
    let mut buffer = [0; BUFFER];
    let mut stored = 0;
    for (i, present) in map.iter_mut().enumerate() {
        let mut offset = i as u64 * grain;
        let end = offset + grain;
        while offset < end {
            let bytes = read(source, offset, end, &mut buffer)?;
            if Some(bytes) != [0; BUFFER].get(..bytes.len()) {
                *present = true;
                stored += grain;
                break;
            }
            offset += bytes.len() as u64;
        }
    }
    let extents = || {
        let mut offset = 0;
        map.chunk_by(|a, b| a == b).filter_map(move |run| {
            let start = offset;
            offset += run.len() as u64 * grain;
            if run.first() == Some(&true) {
                Some((start, offset - start))
            } else {
                // A final zero-sized extent preserves the trailing hole.
                (offset == size).then_some((size, 0))
            }
        })
    };
    let mut gzip = Gzip {
        file: output,
        crc: crc32::Crc32::new(),
        size: 0,
    };
    gzip.file.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3])?;
    header(&mut gzip, size, stored, extents())?;
    for (start, len) in extents() {
        let mut offset = start;
        while offset < start + len {
            let bytes = read(source, offset, start + len, &mut buffer)?;
            gzip.block(bytes, false)?;
            offset += bytes.len() as u64;
        }
    }
    gzip.block(&[0; 1024], true)?;
    gzip.file.write_all(&gzip.crc.finalize().to_le_bytes())?;
    gzip.file.write_all(&gzip.size.to_le_bytes())
}

fn read<'a>(source: &File, offset: u64, end: u64, buffer: &'a mut [u8]) -> io::Result<&'a [u8]> {
    let len = (end - offset).min(buffer.len() as u64) as usize;
    let bytes = buffer.get_mut(..len).ok_or(io::ErrorKind::InvalidInput)?;
    source.read_exact_at(bytes, offset)?;
    Ok(bytes)
}

struct Gzip<'a> {
    file: &'a mut File,
    crc: crc32::Crc32,
    size: u32,
}

impl Gzip<'_> {
    // Byte-aligned DEFLATE stored blocks bound memory independently of disk size.
    fn block(&mut self, bytes: &[u8], last: bool) -> io::Result<()> {
        let len = u16::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let [a, b] = len.to_le_bytes();
        self.file.write_all(&[u8::from(last), a, b, !a, !b])?;
        self.file.write_all(bytes)?;
        self.crc.update(bytes);
        self.size = self.size.wrapping_add(u32::from(len));
        Ok(())
    }
}

fn field(block: &mut [u8; 512], pos: usize, data: &[u8]) -> io::Result<()> {
    block
        .get_mut(pos..pos + data.len())
        .ok_or(io::ErrorKind::InvalidInput)?
        .copy_from_slice(data);
    Ok(())
}

// A GNU 12-byte field uses binary for offsets or lengths at and above 8 GiB.
fn number(block: &mut [u8; 512], pos: usize, value: u64) -> io::Result<()> {
    if value < 1 << 33 {
        write!(
            block
                .get_mut(pos..pos + 12)
                .ok_or(io::ErrorKind::InvalidInput)?,
            "{value:011o}\0"
        )
    } else {
        field(block, pos, &[0x80, 0, 0, 0])?;
        field(block, pos + 4, &value.to_be_bytes())
    }
}

fn header(
    gzip: &mut Gzip<'_>,
    size: u64,
    stored: u64,
    extents: impl Iterator<Item = (u64, u64)>,
) -> io::Result<()> {
    let mut block = [0; 512];
    field(&mut block, 0, b"disk.raw")?;
    field(&mut block, 100, b"0000600\0")?;
    field(&mut block, 108, b"0000000\0")?;
    field(&mut block, 116, b"0000000\0")?;
    number(&mut block, 124, stored)?;
    number(&mut block, 136, 0)?;
    field(&mut block, 148, b"        S")?;
    field(&mut block, 257, b"ustar  \0")?;
    number(&mut block, 483, size)?;
    // Four sparse descriptors fit in the member header, then 21 per extension.
    let mut entries = extents.peekable();
    let mut member = true;
    loop {
        let (first, flag) = if member { (386, 482) } else { (0, 504) };
        for pos in (first..flag).step_by(24) {
            let Some((offset, len)) = entries.next() else {
                break;
            };
            number(&mut block, pos, offset)?;
            number(&mut block, pos + 12, len)?;
        }
        let more = entries.peek().is_some();
        field(&mut block, flag, &[u8::from(more)])?;
        if member {
            let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
            write!(
                block.get_mut(148..156).ok_or(io::ErrorKind::InvalidInput)?,
                "{sum:06o}\0 "
            )?;
        }
        gzip.block(&block, false)?;
        if !more {
            return Ok(());
        }
        block.fill(0);
        member = false;
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn sparse_map_spans_multiple_extension_blocks() -> io::Result<()> {
        let dir = td_fs::TempDir::new("infra-image")?;
        let raw = dir.join("source");
        let archive = dir.join("forge.tar.gz");
        let file = File::create_new(&raw)?;
        file.set_len(1 << 30)?;
        let grain = 1 << 14;
        for n in 1..=26u8 {
            file.write_all_at(&[n], u64::from(n) * 2 * grain + 123)?;
        }
        package(&raw, &archive, 1)?;
        assert_eq!(archive.metadata()?.mode() & 0o777, 0o600);
        let bytes = fs::read(&archive)?;
        let alloc = td_inflate::allocation::Alloc::UNLIMITED;
        let tar = td_inflate::decompress_bytes_with_limit(&alloc, &bytes, 1 << 20).unwrap();
        let read = |pos| {
            u64::from_str_radix(std::str::from_utf8(&tar[pos..pos + 11]).unwrap(), 8).unwrap()
        };
        assert_eq!(&tar[..9], b"disk.raw\0");
        assert_eq!(tar[156], b'S');
        assert_eq!(&tar[257..265], b"ustar  \0");
        assert_eq!(read(124), 26 * grain);
        assert_eq!(read(483), 1 << 30);
        assert_eq!((tar[482], tar[1016], tar[1528]), (1, 1, 0));
        let checksum = tar[..512]
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u64::from(*b)
                }
            })
            .sum::<u64>();
        assert_eq!(
            u64::from_str_radix(std::str::from_utf8(&tar[148..154]).unwrap(), 8).unwrap(),
            checksum
        );
        for n in 0..26 {
            let pos = match n {
                0..4 => 386 + 24 * n,
                4..25 => 512 + 24 * (n - 4),
                _ => 1024,
            };
            assert_eq!(
                (read(pos), read(pos + 12)),
                (2 * (n + 1) as u64 * grain, grain)
            );
            assert_eq!(tar[1536 + n * grain as usize + 123], (n + 1) as u8);
        }
        assert_eq!((read(1048), read(1060)), (1 << 30, 0));
        assert_eq!(&tar[1536 + 26 * grain as usize..], &[0; 1024]);
        assert!(package(&raw, &archive, 1).is_err());
        assert_eq!(fs::read(&archive)?, bytes);
        assert_eq!(dir.read_dir()?.count(), 2);
        Ok(())
    }

    #[test]
    fn large_fields_use_gnu_binary() -> io::Result<()> {
        let mut block = [0; 512];
        number(&mut block, 386, 8 * GIB - 1)?;
        number(&mut block, 398, 8 * GIB)?;
        assert_eq!(&block[386..398], b"77777777777\0");
        assert_eq!(&block[398..410], &[128, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0]);
        Ok(())
    }

    #[test]
    fn changed_source_discards_the_completed_stage() -> io::Result<()> {
        let dir = td_fs::TempDir::new("infra-change")?;
        let raw = dir.join("disk");
        let mut file = File::create_new(&raw)?;
        file.set_len(GIB)?;
        file.try_lock_shared()?;
        let before = file.metadata()?;
        file.set_len(GIB + 1)?;
        file.write_all(b"changed")?;
        let error = publish(
            &File::open(dir.path())?,
            std::ffi::OsStr::new("disk.tar.gz"),
            &file,
            &before,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(dir.read_dir()?.count(), 1);
        Ok(())
    }

    #[test]
    fn invalid_input_does_not_publish() -> io::Result<()> {
        let dir = td_fs::TempDir::new("infra-reject")?;
        let raw = dir.join("image");
        let archive = dir.join("disk.tar.gz");
        let file = File::create_new(&raw)?;
        for len in [0, 1, (1 << 30) + 1] {
            file.set_len(len)?;
            assert!(package(&raw, &archive, 1).is_err());
        }
        file.set_len(1 << 30)?;
        assert!(package(&raw, &archive, 10).is_err());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&raw, &link)?;
        assert!(package(&link, &archive, 1).is_err());
        assert!(package(&raw, &dir.join("bad.tar"), 1).is_err());
        file.try_lock()?;
        assert_eq!(
            package(&raw, &archive, 1).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(dir.read_dir()?.count(), 2);
        Ok(())
    }
}
