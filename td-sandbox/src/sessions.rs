//! A CLI session owns a locked marker. Unlinking it stops that relay.

use crate::state::{open_private, Profile};
use crate::{failure_in, refused};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const PREFIX: &str = "session-";
// The profile holds its record, lock and markers (root admits 16 launches).
const MAX_ENTRIES: usize = 1024;

fn parse_id(word: &str) -> Option<u64> {
    if word.len() != 16
        || !word
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    u64::from_str_radix(word, 16).ok()
}

/// Hold the profile directory lock only while registering, selecting or removing markers.
pub struct Registry(File);

impl Registry {
    pub(super) fn open(profile: &Path) -> io::Result<Self> {
        let directory = File::open(profile)?;
        directory.lock()?;
        Ok(Self(directory))
    }

    // A decimal RawFd and a sixteen-digit ID fit even at their maxima.
    fn path<'a>(&self, buffer: &'a mut [u8; 64], id: Option<u64>) -> io::Result<&'a Path> {
        let mut out = io::Cursor::new(buffer.as_mut_slice());
        write!(out, "/proc/self/fd/{}", self.0.as_raw_fd())?;
        if let Some(id) = id {
            write!(out, "/{PREFIX}{id:016x}")?;
        }
        let len = out.position() as usize;
        let bytes = buffer.get(..len).ok_or(io::ErrorKind::InvalidData)?;
        Ok(Path::new(
            std::str::from_utf8(bytes).map_err(io::Error::other)?,
        ))
    }

    pub fn active(&self, admission: &impl td_alloc::Reservations) -> io::Result<Vec<u64>> {
        let mut active = Vec::new();
        self.scan(MAX_ENTRIES, |id| {
            td_alloc::push_in(admission, &mut active, id).map_err(refused)
        })?;
        active.sort_unstable();
        Ok(active)
    }

    fn scan(&self, limit: usize, mut live: impl FnMut(u64) -> io::Result<()>) -> io::Result<()> {
        let mut buffer = [0; 64];
        let root = self.path(&mut buffer, None)?;
        for (index, entry) in fs::read_dir(root)?.enumerate() {
            if index >= limit {
                return Err(io::Error::other("too many entries in sandbox profile"));
            }
            let name = entry?.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|n| n.strip_prefix(PREFIX))
                .and_then(parse_id)
            else {
                continue;
            };
            let path = self.path(&mut buffer, Some(id))?;
            let marker = open_private(path, false)?;
            match marker.try_lock() {
                Ok(()) => fs::remove_file(path)?,
                Err(fs::TryLockError::WouldBlock) => live(id)?,
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn stop(
        &self,
        admission: &impl td_alloc::Reservations,
        name: &str,
        selected: Option<&str>,
    ) -> io::Result<()> {
        let ids = self.active(admission)?;
        let id = match (selected, ids.as_slice()) {
            (Some(word), _) => {
                let id = parse_id(word).ok_or_else(|| {
                    io::Error::other("expected a 16-digit lowercase hex session ID")
                })?;
                if !ids.contains(&id) {
                    return Err(failure_in(
                        admission,
                        io::ErrorKind::NotFound,
                        format_args!("no active session {word} for sandbox {name}"),
                    ));
                }
                id
            }
            (None, [id]) => *id,
            (None, []) => return Err(io::Error::other("no active sandbox shell or command")),
            (None, _) => {
                return Err(failure_in(
                    admission,
                    io::ErrorKind::InvalidInput,
                    format_args!(
                        "multiple sessions for {name}: {ids:016x?}; use td-sandbox stop {name} ID"
                    ),
                ))
            }
        };
        fs::remove_file(self.path(&mut [0; 64], Some(id))?)
    }
}

pub struct Session<'a> {
    profile: &'a Profile,
    pub marker: File,
    pub id: u64,
}

impl<'a> Session<'a> {
    pub fn register(profile: &'a Profile) -> io::Result<Self> {
        let registry = profile.sessions()?;
        registry.scan(MAX_ENTRIES - 1, |_| Ok(()))?; // Reap the unlocked markers of crashed clients.
        let mut bytes = [0; 8];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let id = u64::from_ne_bytes(bytes);
        let mut buffer = [0; 64];
        let path = registry.path(&mut buffer, Some(id))?;
        let marker = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        if let Err(error) = marker.try_lock() {
            let _ = fs::remove_file(path);
            return Err(error.into());
        }
        Ok(Session {
            profile,
            marker,
            id,
        })
    }

    fn remove(&self) -> io::Result<()> {
        let registry = self.profile.sessions()?;
        if self.marker.metadata()?.nlink() != 0 {
            fs::remove_file(registry.path(&mut [0; 64], Some(self.id))?)?;
        }
        Ok(())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

#[cfg(test)]
mod tests {
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;
    use crate::state::{profiles, removal, Access};

    #[test]
    fn stop_selects_one_live_session_and_exits_release_the_profile() -> io::Result<()> {
        let root = td_fs::TempDir::new("sandbox-sessions")?;
        let profiles = profiles(&UNLIMITED, &root)?;
        let create = Profile::create(&UNLIMITED, &profiles, "tools", None, None)?;
        let open = || Profile::open(&profiles, "tools", Access::Session);
        assert!(open().is_err());
        drop(create);
        let first = open()?;
        let second = open()?;
        let a = Session::register(&first)?;
        let b = td_alloc::with_reservation_limit(0, || Session::register(&second))?;
        let admission = td_alloc::Alloc::UNLIMITED;
        let a_id = format!("{:016x}", a.id);
        let b_id = format!("{:016x}", b.id);
        let registry = first.sessions()?;
        let zero = td_alloc::Alloc::new(0);
        assert_eq!(
            registry.active(&zero).err().map(|e| e.kind()),
            Some(io::ErrorKind::OutOfMemory)
        );
        assert_eq!(
            registry
                .stop(&zero, "tools", Some(&a_id))
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::OutOfMemory)
        );
        let error = registry
            .stop(&admission, "tools", None)
            .err()
            .ok_or_else(|| io::Error::other("an ambiguous stop succeeded"))?
            .to_string();
        assert!(error.contains(&a_id) && error.contains(&b_id));
        assert!(registry.stop(&admission, "tools", Some("../lock")).is_err());
        assert_eq!(a.marker.metadata()?.nlink(), 1);
        assert_eq!(b.marker.metadata()?.nlink(), 1);
        assert!(removal(&UNLIMITED, &profiles, "tools").is_err());
        assert!(Profile::open(&profiles, "tools", Access::Change).is_err());
        td_alloc::with_reservation_limit(0, || registry.stop(&admission, "tools", Some(&a_id)))?;
        assert_eq!(a.marker.metadata()?.nlink(), 0);
        assert_eq!(b.marker.metadata()?.nlink(), 1);
        assert!(registry.stop(&admission, "tools", Some(&a_id)).is_err());
        assert_eq!(
            td_alloc::with_reservation_limit(0, || registry.active(&admission))?,
            [b.id]
        );
        drop(registry);
        drop(a);
        drop(first);
        assert!(removal(&UNLIMITED, &profiles, "tools").is_err());
        second.sessions()?.stop(&admission, "tools", None)?;
        assert_eq!(b.marker.metadata()?.nlink(), 0);
        drop(b);
        assert!(second.sessions()?.stop(&admission, "tools", None).is_err());
        // After a crash the pathname survives but the kernel releases the lock.
        let dir = profiles.join("tools");
        let stale = dir.join("session-0000000000000001");
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&stale)?;
        let c = Session::register(&second)?;
        assert!(!stale.exists());
        let id = c.id;
        td_alloc::with_reservation_limit(0, || drop(c));
        assert!(!dir.join(format!("session-{id:016x}")).exists());
        drop(second);
        removal(&UNLIMITED, &profiles, "tools")?
            .ok_or_else(|| io::Error::other("lost sandbox record"))?
            .remove()?;
        assert!(open().is_err());
        Ok(())
    }
}
