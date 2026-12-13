//! td's own TPM 2.0 (td-vtpm) behind the TIS interface, its
//! non-volatile state in a host file the monitor holds locked.

use crate::invalid;
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    time::Instant,
};
use td_vtpm::{Tpm, RESPONSE_MAX, STATE_MAX};

/// O_NOFOLLOW and O_NONBLOCK: a symlink is refused and a FIFO cannot
/// stall the open before the regular-file check.
pub(super) const NO_FOLLOW_OR_BLOCK: i32 = 0o400000 | 0o4000;

/// Host entropy and a monotonic clock. A failed entropy read is
/// remembered and stops the machine, never answered with weak bytes.
struct Host {
    start: Instant,
    failed: bool,
}

impl td_vtpm::Environment for Host {
    fn random(&mut self, out: &mut [u8]) {
        if td_primitives::random::fill(out).is_err() {
            out.fill(0);
            self.failed = true;
        }
    }

    fn milliseconds(&mut self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

pub(super) struct Device {
    tpm: Tpm,
    host: Host,
    path: PathBytes,
    temporary: PathBytes,
    /// The state file's current inode, exclusively locked for the
    /// machine's lifetime.
    file: File,
    state: [u8; STATE_MAX],
}

impl Device {
    /// Opens the TPM whose state is at `path`, or manufactures a new one
    /// there when no file exists. Another monitor holding it is refused.
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let mut host = Host {
            start: Instant::now(),
            failed: false,
        };
        let mut state = [0; STATE_MAX];
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(NO_FOLLOW_OR_BLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(NO_FOLLOW_OR_BLOCK)
                .open(path)?,
            Err(error) => return Err(error),
        };
        lock(&file, path)?;
        let info = file.metadata()?;
        if !info.is_file() || info.len() > STATE_MAX as u64 {
            return Err(invalid("TPM state is not a regular file of its size"));
        }
        let len = usize::try_from(info.len()).map_err(|_| invalid("TPM state size"))?;
        // An empty file never held a TPM: a creation that failed before
        // its first write left it, and it is manufactured again.
        let tpm = if len == 0 {
            let tpm = Tpm::manufacture(&mut host);
            if host.failed {
                return Err(invalid("TPM entropy unavailable"));
            }
            tpm
        } else {
            let bytes = state
                .get_mut(..len)
                .ok_or_else(|| invalid("TPM state size"))?;
            (&file).read_exact(bytes)?;
            Tpm::restore(bytes).map_err(|_| invalid("refused TPM state"))?
        };
        let mut device = Self {
            tpm,
            host,
            path: PathBytes::new(path, b"")?,
            temporary: PathBytes::new(path, b".new")?,
            file,
            state,
        };
        if device.tpm.nv_changed() {
            device.persist()?;
        }
        Ok(device)
    }

    /// Writes the state to a locked temporary file, syncs it and renames
    /// it over the old one, so the file always holds a whole state and
    /// the lock always covers the current inode.
    fn persist(&mut self) -> io::Result<()> {
        let len = self
            .tpm
            .save(&mut self.state)
            .map_err(|_| invalid("TPM state does not fit"))?;
        let bytes = self.state.get(..len).ok_or_else(|| invalid("TPM state"))?;
        let (path, temporary) = (self.path.path(), self.temporary.path());
        // Only the holder of the state's lock writes here, so whatever
        // the name holds is stale: it goes, and the file is created anew
        // with the state's mode.
        match fs::remove_file(temporary) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(NO_FOLLOW_OR_BLOCK)
            .open(temporary)?;
        file.try_lock()
            .map_err(|_| invalid("another monitor writes this TPM state"))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(temporary, path)?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)?.sync_all()?;
        self.file = file;
        Ok(())
    }
}

/// A path held in fixed storage, so the monitor copies its argument
/// without allocating.
struct PathBytes {
    bytes: [u8; PATH_MAX],
    len: usize,
}

const PATH_MAX: usize = 4096;

impl PathBytes {
    /// `path` with `suffix` appended to its final component.
    fn new(path: &Path, suffix: &[u8]) -> io::Result<Self> {
        let name = path.as_os_str().as_bytes();
        if path.file_name().is_none() {
            return Err(invalid("TPM state path has no file name"));
        }
        let len = name.len() + suffix.len();
        let mut bytes = [0; PATH_MAX];
        let (head, tail) = bytes
            .get_mut(..len)
            .filter(|_| len < PATH_MAX)
            .ok_or_else(|| invalid("TPM state path is too long"))?
            .split_at_mut(name.len());
        head.copy_from_slice(name);
        tail.copy_from_slice(suffix);
        Ok(Self { bytes, len })
    }

    fn path(&self) -> &Path {
        Path::new(OsStr::from_bytes(
            self.bytes.get(..self.len).unwrap_or_default(),
        ))
    }
}

/// Takes the exclusive lock and checks it covers what `path` names now.
fn lock(file: &File, path: &Path) -> io::Result<()> {
    file.try_lock()
        .map_err(|_| invalid("another monitor holds this TPM state"))?;
    let held = file.metadata()?;
    let named = fs::symlink_metadata(path)?;
    if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
        return Err(invalid("TPM state was replaced while opening it"));
    }
    Ok(())
}

impl crate::tis::Backend for Device {
    fn execute(
        &mut self,
        locality: u8,
        command: &[u8],
        response: &mut [u8; RESPONSE_MAX],
    ) -> io::Result<usize> {
        let len = self
            .tpm
            .execute(&mut self.host, locality, command, response);
        if self.host.failed {
            return Err(invalid("TPM entropy unavailable"));
        }
        if self.tpm.nv_changed() {
            self.persist()?;
        }
        Ok(len)
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tis::Backend;

    /// TPM2_Startup(CLEAR), TPM2_GetRandom(8) and TPM2_Shutdown(CLEAR).
    const STARTUP: [u8; 12] = [0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x44, 0, 0];
    const RANDOM: [u8; 12] = [0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x7b, 0, 8];
    const SHUTDOWN: [u8; 12] = [0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x45, 0, 0];

    fn run(device: &mut Device, command: &[u8]) -> Vec<u8> {
        let mut response = [0; RESPONSE_MAX];
        let len = device.execute(0, command, &mut response).unwrap();
        response[..len].to_vec()
    }

    fn code(response: &[u8]) -> u32 {
        u32::from_be_bytes(response[6..10].try_into().unwrap())
    }

    #[test]
    fn state_persists_locked_across_opens_and_a_new_path_is_another_tpm() {
        let scratch = td_fs::TempDir::new("td-vmm-tpm").unwrap();
        let path = scratch.path().join("tpm.state");
        let mut first = Device::open(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(Device::open(&path).is_err());
        assert_eq!(code(&run(&mut first, &STARTUP)), 0);
        let random = run(&mut first, &RANDOM);
        assert_eq!((code(&random), random.len()), (0, 20));
        assert_eq!(code(&run(&mut first, &SHUTDOWN)), 0);
        let saved = fs::read(&path).unwrap();
        drop(first);
        assert!(!scratch.path().join("tpm.state.new").exists());

        // The same file restores the same TPM: an orderly restart.
        let mut again = Device::open(&path).unwrap();
        assert_eq!(code(&run(&mut again, &STARTUP)), 0);
        drop(again);
        let other = Device::open(&scratch.path().join("other.state")).unwrap();
        drop(other);
        assert_ne!(
            fs::read(scratch.path().join("other.state")).unwrap()[..40],
            saved[..40]
        );
    }

    #[test]
    fn an_empty_state_left_by_a_failed_creation_is_manufactured_again() {
        let scratch = td_fs::TempDir::new("td-vmm-tpm").unwrap();
        let path = scratch.path().join("tpm.state");
        fs::write(&path, b"").unwrap();
        // A stale temporary of another mode is replaced, not reused.
        let stale = scratch.path().join("tpm.state.new");
        fs::write(&stale, b"stale").unwrap();
        fs::set_permissions(&stale, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let mut device = Device::open(&path).unwrap();
        assert_eq!(code(&run(&mut device, &STARTUP)), 0);
        drop(device);
        assert!(!stale.exists());
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(fs::metadata(&path).unwrap().len() > 0);
        drop(Device::open(&path).unwrap());
    }

    #[test]
    fn a_damaged_or_foreign_state_file_is_refused() {
        let scratch = td_fs::TempDir::new("td-vmm-tpm").unwrap();
        let path = scratch.path().join("tpm.state");
        drop(Device::open(&path).unwrap());
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(Device::open(&path).is_err());
        fs::write(&path, vec![0; STATE_MAX + 1]).unwrap();
        assert!(Device::open(&path).is_err());
        let link = scratch.path().join("link.state");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(Device::open(&link).is_err());
    }
}
