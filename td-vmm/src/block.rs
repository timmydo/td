//! Raw virtio block request handling.
use crate::{
    invalid,
    virtio::{part, read_at, Descriptor},
};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
};

const BLK_SIZE: u32 = 1 << 6;
const FLUSH: u32 = 1 << 9;
const READ_ONLY: u32 = 1 << 5;

pub(super) struct Block {
    disk: File,
    log: Option<File>,
    size: u64,
    writable: bool,
    sector_size: u32,
    id: &'static [u8; 20],
    recovery: Option<&'static crate::firmware::Power>,
}
pub(super) fn open_image(path: &Path, writable: bool, sector_size: u64) -> io::Result<(File, u64)> {
    let disk = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(0o400000 | 0o4000)
        .open(path)?;
    if writable {
        disk.try_lock()
    } else {
        disk.try_lock_shared()
    }
    .map_err(io::Error::from)?;
    let meta = disk.metadata()?;
    if !meta.is_file() || meta.len() == 0 || !meta.len().is_multiple_of(sector_size) {
        return Err(invalid(
            "raw disk must be a nonempty sector-aligned regular file",
        ));
    }
    Ok((disk, meta.len()))
}
impl Block {
    pub(super) fn open(path: &Path, writable: bool) -> io::Result<Self> {
        let (disk, size) = open_image(path, writable, 512)?;
        Ok(Self {
            disk,
            log: None,
            size,
            writable,
            sector_size: 512,
            id: b"td-vmm-disk000000000",
            recovery: None,
        })
    }

    pub(super) fn install_target(path: &Path, writable: bool) -> io::Result<Self> {
        let mut disk = Self::open(path, writable)?;
        disk.id = b"td-install-test\0\0\0\0\0";
        Ok(disk)
    }

    pub(super) fn set_sector_size(&mut self, bytes: u32) -> io::Result<()> {
        if !matches!(bytes, 512 | 4096) || !self.size.is_multiple_of(u64::from(bytes)) {
            return Err(invalid(
                "installer disk needs whole 512-byte or 4096-byte sectors",
            ));
        }
        self.sector_size = bytes;
        Ok(())
    }

    pub(super) fn sector_size(&self) -> u32 {
        self.sector_size
    }
    pub(super) fn features(&self) -> u32 {
        let geometry = if self.sector_size == 4096 {
            BLK_SIZE
        } else {
            0
        };
        FLUSH | geometry | if self.writable { 0 } else { READ_ONLY }
    }
    pub(super) fn sectors(&self) -> u64 {
        self.size / 512
    }
    pub(super) fn bytes(&self) -> u64 {
        self.size
    }
    pub(super) fn writable(&self) -> bool {
        self.writable
    }
    pub(super) fn serial(&self) -> &[u8; 20] {
        self.id
    }
    pub(super) fn image(&self) -> &File {
        &self.disk
    }
    pub(super) fn log_writes(&mut self, path: &Path) -> io::Result<()> {
        if !self.writable || self.log.is_some() {
            return Err(invalid("write logging needs a writable disk without a log"));
        }
        let mut log = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        log.write_all(b"TDVMLOG1")?;
        log.write_all(&self.size.to_le_bytes())?;
        self.log = Some(log);
        Ok(())
    }

    // The worker is the only writer. Its duplicates share the file offset.
    fn record(&self, offset: u64, len: u64) -> io::Result<()> {
        if let Some(mut log) = self.log.as_ref() {
            log.write_all(&offset.to_le_bytes())?;
            log.write_all(&len.to_le_bytes())?;
        }
        Ok(())
    }

    fn sync(&self) -> io::Result<bool> {
        match self.disk.sync_data() {
            Ok(()) => Ok(true),
            Err(e) if self.log.is_some() => Err(e),
            Err(_) => Ok(false),
        }
    }

    pub(super) fn pause_on_full(&mut self, power: &'static crate::firmware::Power) {
        self.recovery = Some(power);
    }
    pub(super) fn set_seed_id(&mut self) {
        self.id = b"td-vmm-disk000000001";
    }
    pub(super) fn set_id(&mut self, id: &'static [u8; 20]) {
        self.id = id;
    }
    pub(super) fn set_data_id(&mut self) {
        self.id = b"td-vmm-disk000000002";
    }
    /// The same disk over a duplicated descriptor, for the storage worker
    /// to serve requests with while the bus stays free.
    pub(super) fn duplicate(&self) -> io::Result<Self> {
        Ok(Self {
            disk: self.disk.try_clone()?,
            log: self.log.as_ref().map(File::try_clone).transpose()?,
            size: self.size,
            writable: self.writable,
            sector_size: self.sector_size,
            id: self.id,
            recovery: self.recovery,
        })
    }
    pub(super) fn request(
        &self,
        mem: &File,
        chain: &[Descriptor],
        negotiated: u32,
    ) -> io::Result<u32> {
        let [header, buffers @ .., status] = chain else {
            return Err(invalid("incomplete block request"));
        };
        if header.flags & 2 != 0 || header.len != 16 || status.flags & 2 == 0 || status.len != 1 {
            return Err(invalid("invalid block request framing"));
        }
        let request: [u8; 16] = read_at(mem, header.addr)?;
        let kind = u32::from_le_bytes(part(&request, 0)?);
        let sector = u64::from_le_bytes(part(&request, 8)?);
        let (status_byte, len) = self.transfer(mem, kind, sector, buffers, negotiated)?;
        mem.write_all_at(&[status_byte], status.addr)?;
        if let Some(power) = self.recovery {
            power.finish_disk_request()?;
        }
        Ok(len)
    }
    fn transfer(
        &self,
        mem: &File,
        kind: u32,
        sector: u64,
        buffers: &[Descriptor],
        negotiated: u32,
    ) -> io::Result<(u8, u32)> {
        if kind == 4 {
            if !buffers.is_empty() || (self.writable && !self.sync()?) {
                return Ok((1, 1));
            }
            self.record(0, 0)?;
            return Ok((0, 1));
        }
        if kind == 8 {
            let capacity: u64 = buffers.iter().map(|d| u64::from(d.len)).sum();
            if capacity < self.id.len() as u64 || buffers.iter().any(|d| d.flags & 2 == 0) {
                return Ok((1, 1));
            }
            let mut remaining = self.id.as_slice();
            for desc in buffers {
                if remaining.is_empty() {
                    break;
                }
                let (bytes, rest) = remaining.split_at(remaining.len().min(desc.len as usize));
                mem.write_all_at(bytes, desc.addr)?;
                remaining = rest;
            }
            return Ok((0, 21));
        }
        if !matches!(kind, 0 | 1) {
            return Ok((2, 1));
        }
        let read = kind == 0;
        let size: u64 = buffers.iter().map(|b| u64::from(b.len)).sum();
        let Some(mut offset) = sector.checked_mul(512) else {
            return Ok((1, 1));
        };
        if (!read && !self.writable)
            || size >= u64::from(u32::MAX)
            || !offset.is_multiple_of(u64::from(self.sector_size))
            || !size.is_multiple_of(u64::from(self.sector_size))
            || offset.checked_add(size).is_none_or(|end| end > self.size)
            || buffers.iter().any(|b| (b.flags & 2 != 0) != read)
        {
            return Ok((1, 1));
        }
        if !read && size != 0 {
            self.record(offset, size)?;
        }
        let mut chunk = [0; 8192];
        let mut produced = 0u32;
        for buffer in buffers {
            let mut done = 0usize;
            while done < (buffer.len as usize) {
                let n = chunk.len().min(buffer.len as usize - done);
                let chunk = chunk
                    .get_mut(..n)
                    .ok_or_else(|| invalid("invalid transfer range"))?;
                let addr = buffer.addr + done as u64;
                if read {
                    if self.disk.read_exact_at(chunk, offset).is_err() {
                        return Ok((1, produced + 1));
                    }
                    mem.write_all_at(chunk, addr)?;
                    produced += n as u32;
                } else {
                    mem.read_exact_at(chunk, addr)?;
                    // Keep this chunk stable across retries, even if the
                    // host accepted a prefix before running out of space.
                    let write = || self.disk.write_all_at(chunk, offset);
                    let result = match self.recovery {
                        Some(power) => power.disk_write(write)?,
                        None => write(),
                    };
                    if let Some(mut log) = self.log.as_ref() {
                        // Copy exactly what reached the disk, never reread guest RAM.
                        result?;
                        log.write_all(chunk)?;
                    } else if result.is_err() {
                        return Ok((1, 1));
                    }
                }
                offset += n as u64;
                done += n;
            }
        }
        if !read && negotiated & FLUSH == 0 && !self.sync()? {
            return Ok((1, 1));
        }
        Ok((0, produced + 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn descriptor(addr: u64, len: u32, flags: u16) -> Descriptor {
        Descriptor { addr, len, flags }
    }
    #[test]
    fn write_log_preserves_request_boundaries_across_worker_passes() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = td_fs::TempDir::new("td-vmm-write-log")?;
        let image = dir.join("disk");
        let trace = dir.join("trace");
        File::create_new(&image)?.set_len(16384)?;
        let mut disk = Block::open(&image, true)?;
        assert!(disk.log_writes(&image).is_err());
        disk.log_writes(&trace)?;
        assert!(disk.log_writes(&dir.join("second")).is_err());
        assert_eq!(fs::metadata(&trace)?.permissions().mode() & 0o077, 0);
        let mem = File::create_new(dir.join("ram"))?;
        let pattern: [u8; 10241] = std::array::from_fn(|i| (i % 251) as u8);
        mem.write_all_at(&pattern, 0)?;
        assert_eq!(disk.transfer(&mem, 1, 0, &[], FLUSH)?, (0, 1));
        let chain = [descriptor(0, 511, 0), descriptor(512, 9729, 0)];
        let worker = disk.duplicate()?;
        assert_eq!(worker.transfer(&mem, 1, 1, &chain, FLUSH)?, (0, 1));
        assert_eq!(worker.transfer(&mem, 1, 30, &chain, FLUSH)?, (1, 1));
        assert_eq!(
            worker.transfer(&mem, 0, 1, &[descriptor(0, 512, 2)], FLUSH)?,
            (0, 513)
        );
        assert_eq!(disk.duplicate()?.transfer(&mem, 4, 0, &[], FLUSH)?, (0, 1));
        let mut want = b"TDVMLOG1".to_vec();
        for field in [16384u64, 512, 10240] {
            want.extend_from_slice(&field.to_le_bytes());
        }
        want.extend_from_slice(&pattern[..511]);
        want.extend_from_slice(&pattern[512..]);
        want.extend_from_slice(&[0; 16]);
        assert_eq!(fs::read(&trace)?, want);
        let mut failed = disk.duplicate()?;
        failed.disk = File::open(&image)?;
        assert!(failed.transfer(&mem, 1, 0, &chain, FLUSH).is_err());
        failed.disk = File::open("/dev/null")?;
        assert!(failed.transfer(&mem, 4, 0, &[], FLUSH).is_err());
        disk.log = Some(File::options().write(true).open("/dev/full")?);
        assert!(disk.transfer(&mem, 4, 0, &[], FLUSH).is_err());
        drop(worker);
        drop(disk);
        assert!(Block::open(&image, false)?
            .log_writes(&dir.join("readonly"))
            .is_err());
        Ok(())
    }

    #[test]
    fn installer_target_reports_its_serial_and_enforces_the_requested_access() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-install-id")?;
        let image = dir.path().join("target");
        fs::write(&image, [0; 512])?;
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(512)?;
        let target = Block::install_target(&image, true)?;
        assert!(Block::open(&image, false).is_err());
        assert_eq!(target.features(), FLUSH);
        let id = [descriptor(0, 20, 2)];
        assert_eq!(target.transfer(&mem, 8, 0, &id, 0)?, (0, 21));
        assert_eq!(read_at::<20>(&mem, 0)?, *b"td-install-test\0\0\0\0\0");
        drop(target);

        let protected = Block::install_target(&image, false)?;
        let _reader = Block::open(&image, false)?;
        assert!(protected.disk.write_at(&[1], 0).is_err());
        assert!(Block::open(&image, true).is_err());
        assert_eq!(protected.features(), FLUSH | READ_ONLY);
        assert_eq!(protected.transfer(&mem, 8, 0, &id, 0)?, (0, 21));
        assert_eq!(read_at::<20>(&mem, 0)?, *b"td-install-test\0\0\0\0\0");
        assert_eq!(
            protected.transfer(&mem, 1, 0, &[descriptor(0, 512, 0)], 0)?,
            (1, 1)
        );
        assert_eq!(fs::read(&image)?, [0; 512]);
        Ok(())
    }

    #[test]
    fn only_an_opted_in_disk_holds_the_request_on_enospc() -> io::Result<()> {
        use crate::firmware::Power;
        use std::time::{Duration, Instant};
        static POWER: Power = Power::new();
        let root = td_fs::TempDir::new("td-vmm-full")?;
        let mem = File::create_new(root.join("ram"))?;
        mem.set_len(1024)?;
        mem.write_all_at(&1u32.to_le_bytes(), 0)?;
        let chain = [
            descriptor(0, 16, 0),
            descriptor(512, 512, 0),
            descriptor(16, 1, 2),
        ];
        let image = root.join("disk");
        File::create(&image)?.set_len(512)?;
        let mut disk = Block::open(&image, true)?;
        disk.disk = File::options().write(true).open("/dev/full")?;
        assert_eq!(disk.request(&mem, &chain, FLUSH)?, 1);
        assert_eq!(read_at::<1>(&mem, 16)?, [1]);
        mem.write_all_at(&[255], 16)?;
        disk.pause_on_full(&POWER);
        // /dev/null accepts writes but refuses fdatasync.
        disk.disk = File::options().write(true).open("/dev/null")?;
        assert_eq!(disk.transfer(&mem, 4, 0, &[], FLUSH)?, (1, 1));
        assert_eq!(
            disk.transfer(&mem, 1, 0, &[descriptor(512, 512, 0)], 0)?,
            (1, 1)
        );
        assert_eq!(POWER.status(false), Some(b"running".as_slice()));
        disk.disk = File::options().write(true).open("/dev/full")?;
        let worker = disk.duplicate()?;
        std::thread::scope(|scope| {
            let request = scope.spawn(|| worker.request(&mem, &chain, FLUSH));
            let until = Instant::now() + Duration::from_secs(5);
            while POWER.status(false) != Some(b"nospace".as_slice())
                && !request.is_finished()
                && Instant::now() < until
            {
                std::thread::yield_now();
            }
            let status = POWER.status(false);
            let completion = read_at::<1>(&mem, 16);
            POWER.stop_storage();
            assert_eq!(status, Some(b"nospace".as_slice()));
            assert_eq!(completion?, [255]);
            assert_eq!(request.join().map_err(|_| invalid("worker panicked"))??, 1);
            assert_eq!(read_at::<1>(&mem, 16)?, [1]);
            Ok(())
        })
    }

    #[test]
    fn four_kn_rejects_unaligned_reads_and_writes_before_io() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-4kn-alignment")?;
        let image = dir.path().join("disk");
        fs::write(&image, [0xaa; 8192])?;
        let mut disk = Block::open(&image, true)?;
        disk.set_sector_size(4096)?;
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(4096)?;
        for (kind, flags) in [(0, 2), (1, 0)] {
            for (sector, len) in [(1, 4096), (8, 512)] {
                let buffers = [descriptor(0, len, flags)];
                assert_eq!(
                    disk.transfer(&mem, kind, sector, &buffers, BLK_SIZE)?,
                    (1, 1)
                );
            }
        }
        assert_eq!(read_at::<4096>(&mem, 0)?, [0; 4096]);
        assert_eq!(fs::read(image)?, [0xaa; 8192]);
        Ok(())
    }

    #[test]
    fn transfers_respect_disk_access_and_report_completed_bytes() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-block")?;
        let disk = dir.path().join("image");
        let memory = dir.path().join("ram");
        fs::write(&disk, [0; 1024])?;
        let mem = File::create_new(memory)?;
        mem.set_len(8192)?;
        mem.write_all_at(&[0x5a; 256], 512)?;
        mem.write_all_at(&[0xa5; 256], 2048)?;
        let sources = [descriptor(512, 256, 0), descriptor(2048, 256, 0)];
        let device = Block::open(&disk, true)?;
        assert_eq!(device.transfer(&mem, 1, 1, &sources, 0)?, (0, 1));
        assert!(Block::open(&disk, false).is_err());
        assert_eq!(device.transfer(&mem, 1, 2, &sources, 0)?, (1, 1));
        assert_eq!(device.transfer(&mem, 4, 0, &[], 0)?, (0, 1));
        drop(device);
        let device = Block::open(&disk, false)?;
        let id_segments = [descriptor(0, 7, 2), descriptor(3000, 13, 2)];
        assert_eq!(device.transfer(&mem, 8, 0, &id_segments, 0)?, (0, 21));
        assert_eq!(read_at::<7>(&mem, 0)?, *b"td-vmm-");
        assert_eq!(read_at::<13>(&mem, 3000)?, *b"disk000000000");
        assert_eq!(device.transfer(&mem, 1, 0, &sources, 0)?, (1, 1));
        assert_eq!(
            device.transfer(&mem, 0, 1, &[descriptor(4096, 512, 2)], 0)?,
            (0, 513)
        );
        assert_eq!(read_at::<256>(&mem, 4096)?, [0x5a; 256]);
        assert_eq!(read_at::<256>(&mem, 4352)?, [0xa5; 256]);
        assert_eq!(device.transfer(&mem, 0, u64::MAX, &sources, 0)?, (1, 1));
        Ok(())
    }
}
