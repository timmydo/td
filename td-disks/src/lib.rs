//! td's extra volumes: per-machine data disks the session owner names
//! through one consented operation and a root oneshot mounts at boot, and
//! removable media mounted for the owner while the session is unlocked.
//! See DESIGN.md.
#![forbid(unsafe_code)]

pub mod data;
pub mod health;
pub mod media;
pub mod probe;
pub mod raw;
pub mod runtime;
pub use td_disks_model::{setting, table};

use std::io::{self, Read};
use td_disks_model::table::Mounts;

/// Read and decode in the caller's storage.
fn read_mounts(
    path: &std::path::Path,
    bytes: Vec<u8>,
    a: &impl td_alloc::Reservations,
) -> io::Result<Mounts> {
    Mounts::parse(mount_text(path, bytes, a)?).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// The whole table as the kernel writes it: no partially read one can
/// establish that a disk is unused.
fn mount_text(
    path: &std::path::Path,
    mut bytes: Vec<u8>,
    a: &impl td_alloc::Reservations,
) -> io::Result<String> {
    const MAX: usize = 1 << 20;
    let mut file = std::fs::File::open(path)?.take(MAX as u64 + 1);
    bytes.clear();
    let mut chunk = [0; 8192];
    loop {
        let n = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if bytes.len().saturating_add(n) > MAX {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let part = chunk.get(..n).ok_or(io::ErrorKind::InvalidData)?;
        td_alloc::extend_from_slice_in(a, &mut bytes, part)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn mounts(path: &std::path::Path, bytes: Vec<u8>) -> Result<Mounts, String> {
    let a = td_alloc::Alloc::UNLIMITED;
    read_mounts(path, bytes, &a).map_err(|error| {
        if error.kind() == io::ErrorKind::OutOfMemory {
            let _ = std::io::Write::write_all(
                &mut io::stderr(),
                b"td-disks: mount table storage refused\n",
            );
            return String::new();
        }
        td_alloc::format_in(&a, format_args!("{}: {error}", path.display())).unwrap_or_default()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn mount_read_refuses_partial_storage() {
        let dir = td_fs::TempDir::new("td-disk-mount-growth").unwrap();
        let path = dir.path().join("mounts");
        std::fs::write(&path, "s t fs rw\n".repeat(4096)).unwrap();
        let mut success = false;
        for n in 0..64 {
            match read_mounts(&path, Vec::new(), &td_alloc::Alloc::new(n)) {
                Ok(table) => {
                    assert_eq!(table.iter().count(), 4096);
                    success = true;
                    break;
                }
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::OutOfMemory),
            }
        }
        assert!(success);
        let a = td_alloc::Alloc::UNLIMITED;
        assert_eq!(
            read_mounts(&path, Vec::new(), &a).unwrap().iter().count(),
            4096
        );
    }
}
