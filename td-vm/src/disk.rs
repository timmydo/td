//! Private raw disks for td-vmm.
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const NOFOLLOW_NONBLOCK: i32 = 0x20000 | 0x800;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn open(path: &Path, writable: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(NOFOLLOW_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("disk must be a regular file"));
    }
    Ok(file)
}

/// Keep the stopped image exclusive through the caller's filesystem operation.
pub fn lock_idle(path: &Path) -> io::Result<File> {
    let file = open(path, true)?;
    file.try_lock()?;
    Ok(file)
}

/// Copy one sector-aligned raw fixture into an unpublished instance.
pub fn copy_raw(source: &Path, dest: &Path) -> io::Result<()> {
    let file = open(source, false)?;
    file.try_lock_shared()?;
    let size = file.metadata()?.len();
    if size == 0 || !size.is_multiple_of(512) {
        return Err(invalid("raw disk must contain whole sectors"));
    }
    copy_locked(&file, size, dest)
}

fn copy_locked(file: &File, size: u64, dest: &Path) -> io::Result<()> {
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)?;
    let copied = td_fs::sparse::copy(file.take(size), &output, &mut [0; 64 * 1024], None)?;
    if copied != size || file.metadata()?.len() != size {
        return Err(invalid("raw image size changed during copy"));
    }
    output.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::FileExt;

    #[test]
    fn raw_copy_preserves_holes_length_and_independent_writes() -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = td_fs::TempDir::new("vm-raw-copy")?;
        let source = dir.join("source");
        let dest = dir.join("instance");
        let size = (4 << 20) + 512;
        {
            let mut disk = File::create_new(&source)?;
            // Explicit zeros also need to become holes on the destination.
            for _ in 0..64 {
                disk.write_all(&[0; 65536])?;
            }
            disk.set_len(size)?;
            disk.write_all_at(b"td", 65535)?;
            disk.write_all_at(b"end", size - 1024)?;
        }
        copy_raw(&source, &dest)?;
        let instance = open(&dest, true)?;
        let info = instance.metadata()?;
        assert_eq!(info.len(), size);
        assert_eq!(info.mode() & 0o777, 0o600);
        assert!(info.blocks() * 512 < size / 2);
        assert_eq!(std::fs::read(&source)?, std::fs::read(&dest)?);
        instance.write_all_at(b"new", 1 << 20)?;
        let mut bytes = [0xff; 3];
        File::open(&source)?.read_exact_at(&mut bytes, 1 << 20)?;
        assert_eq!(bytes, [0; 3]);
        assert!(
            matches!(copy_raw(&source, &dest), Err(e) if e.kind() == io::ErrorKind::AlreadyExists)
        );
        instance.read_exact_at(&mut bytes, 1 << 20)?;
        assert_eq!(&bytes, b"new");
        Ok(())
    }

    #[test]
    fn zero_disk_keeps_its_size_and_a_changed_size_fails() -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = td_fs::TempDir::new("vm-raw-zero")?;
        let source = dir.join("source");
        let dest = dir.join("instance");
        let size = 2 << 20;
        File::create_new(&source)?.set_len(size)?;
        copy_raw(&source, &dest)?;
        let info = std::fs::metadata(&dest)?;
        assert_eq!(info.len(), size);
        assert!(info.blocks() * 512 < size / 2);
        for observed in [size + 512, size - 512] {
            let copy = dir.join(observed.to_string());
            let input = File::open(&source)?;
            assert!(
                matches!(copy_locked(&input, observed, &copy), Err(e) if e.kind() == io::ErrorKind::InvalidData)
            );
            assert_eq!(std::fs::metadata(copy)?.len(), observed.min(size));
        }
        Ok(())
    }
}
