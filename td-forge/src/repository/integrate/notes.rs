//! What the forge remembers of a candidate or a group's check beside the
//! database: a file in the repository's directory, named by its ID and
//! mostly empty. Losing one costs a look more, so none is backed up.
use super::*;
use std::os::fd::AsRawFd;
use std::time::Duration;

/// One kind of note, by how its files' names begin.
pub(super) struct Note(&'static str);

/// Its commits are over what a check takes (DESIGN.md, "The order of checks"),
/// so its bundle is not built again at every look.
pub(super) const LARGE: Note = Note("too-large-");
/// Its landing was refused for want of room (DESIGN.md, "How large main may
/// grow"), which only the process that lands knows.
pub(super) const NO_ROOM: Note = Note("no-room-");
/// Its landing failed as the disk was full. On a full disk this may fail too.
pub(super) const NO_DISK: Note = Note("no-disk-");
/// What came of one "Land all when ready", under an ID of its own, for the
/// page that answers it (DESIGN.md, "Several at once").
pub(super) const APPROVED: Note = Note("approved-");
/// Why main's policy leaves it to the owner (DESIGN.md, "Approval by the
/// policy"), for the pages and commands that say so.
pub(super) const ASKS: Note = Note("asks-owner-");
/// How far the owner has seen what landed (DESIGN.md, "What landed"), by the
/// epoch of the store.
pub(super) const SEEN: Note = Note("landed-seen-");
/// How many lines a landed candidate changed, which takes reading all of them.
pub(super) const SIZE: Note = Note("landed-size-");
/// More than the PRs that one form carries take, or the entries of a policy.
const LIST: usize = 64 << 10;

/// Notes this old go once another of their kind is written. One that still
/// holds is then found again.
const KEPT: Duration = Duration::from_secs(30 * 86_400);

impl Note {
    pub(super) fn has(&self, root: &File, id: &[u8; 32]) -> Result<bool, Failure> {
        let mut buf = [0; 128];
        let (fd, kind, id) = (root.as_raw_fd(), self.0, Id::Sha256(*id));
        let path = format_into(&mut buf, format_args!("/proc/self/fd/{fd}/{kind}{id}"))
            .map_err(|_| invalid())?;
        Ok(Path::new(path).try_exists()?)
    }

    pub(super) fn set(&self, path: &Path, id: &[u8; 32]) -> Result<(), Failure> {
        self.keep(path, id, b"")
    }

    /// What a note says, if it is there.
    pub(super) fn read(
        &self,
        admission: &impl Reservations,
        path: &Path,
        id: &[u8; 32],
    ) -> Result<Option<Vec<u8>>, Failure> {
        let mut buf = [0; 128];
        let root = directory(path)?;
        let (fd, kind, id) = (root.as_raw_fd(), self.0, Id::Sha256(*id));
        let path = format_into(&mut buf, format_args!("/proc/self/fd/{fd}/{kind}{id}"))
            .map_err(|_| invalid())?;
        let mut file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        let length = usize::try_from(file.metadata()?.len()).map_err(|_| invalid())?;
        if length > LIST {
            return Err(invalid().into());
        }
        let mut text = td_alloc::filled_vec(admission, length, 0)
            .map_err(|_| Failure::from(refs::Error::Allocation))?;
        file.read_exact(&mut text)?;
        Ok(Some(text))
    }

    /// `read` for what decides nothing: one that cannot be read says nothing.
    pub(super) fn known(
        &self,
        admission: &impl Reservations,
        path: &Path,
        id: &[u8; 32],
    ) -> Result<Option<Vec<u8>>, Failure> {
        match self.read(admission, path, id) {
            Err(e) if !standing::short(&e) => Ok(None),
            read => read,
        }
    }

    pub(super) fn keep(&self, path: &Path, id: &[u8; 32], text: &[u8]) -> Result<(), Failure> {
        self.put(path, id, text)?;
        self.expire(path)
    }

    /// `keep` for one that writes several, and calls `expire` after them.
    pub(super) fn put(&self, path: &Path, id: &[u8; 32], text: &[u8]) -> Result<(), Failure> {
        let mut buf = [0; 96];
        let name = format_into(&mut buf, format_args!("{}{}", self.0, Id::Sha256(*id)))
            .map_err(|_| invalid())?;
        Ok(td_fs::replace_cache(
            &directory(path)?,
            name.as_ref(),
            text,
        )?)
    }

    /// Remove the old ones of this kind, which reads the whole directory.
    pub(super) fn expire(&self, path: &Path) -> Result<(), Failure> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = self.0.as_bytes();
            if !entry.file_name().as_encoded_bytes().starts_with(kind) {
                continue;
            }
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|time| time.elapsed().unwrap_or_default() > KEPT);
            if old {
                // It costs nothing but its name until the next note.
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    /// Remove every note of this kind.
    pub(super) fn clear_all(&self, path: &Path) -> Result<(), Failure> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(self.0.as_bytes()) {
                gone(std::fs::remove_file(entry.path()))?;
            }
        }
        Ok(())
    }

    pub(super) fn clear(&self, path: &Path, id: &[u8; 32]) -> Result<(), Failure> {
        let mut buf = [0; 128];
        let root = directory(path)?;
        let (fd, kind, id) = (root.as_raw_fd(), self.0, Id::Sha256(*id));
        let path = format_into(&mut buf, format_args!("/proc/self/fd/{fd}/{kind}{id}"))
            .map_err(|_| invalid())?;
        gone(std::fs::remove_file(path))
    }
}

/// One that is not there needs no removal.
fn gone(removed: io::Result<()>) -> Result<(), Failure> {
    match removed {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_note_names_one_candidate_and_old_ones_go() {
        let dir = td_fs::TempDir::new("notes").unwrap();
        let root = directory(dir.path()).ok().unwrap();
        let known = |n: u8| LARGE.has(&root, &[n; 32]).ok().unwrap();
        assert!(!known(1));
        assert!(LARGE.set(dir.path(), &[1; 32]).is_ok());
        assert!(known(1) && !known(2));
        // The other kind has its own.
        assert!(!NO_ROOM.has(&root, &[1; 32]).ok().unwrap());
        assert!(NO_ROOM.set(dir.path(), &[3; 32]).is_ok());
        let other = dir.join("builder-1-0");
        std::fs::write(&other, b"").unwrap();
        let old = std::time::SystemTime::now() - 2 * KEPT;
        for path in [
            dir.join(format!("too-large-{}", Id::Sha256([1; 32]))),
            dir.join(format!("no-room-{}", Id::Sha256([3; 32]))),
            other.clone(),
        ] {
            let file = File::options().append(true).open(path).unwrap();
            file.set_modified(old).unwrap();
        }
        assert!(LARGE.put(dir.path(), &[2; 32], b"").is_ok());
        assert!(known(1) && known(2));
        assert!(LARGE.expire(dir.path()).is_ok());
        assert!(!known(1) && known(2) && other.exists());
        assert!(NO_ROOM.has(&root, &[3; 32]).ok().unwrap());
        // Twice is no error.
        for _ in 0..2 {
            assert!(NO_ROOM.clear(dir.path(), &[3; 32]).is_ok());
            assert!(!NO_ROOM.has(&root, &[3; 32]).ok().unwrap());
        }
        assert!(NO_ROOM.set(dir.path(), &[4; 32]).is_ok());
        for _ in 0..2 {
            assert!(LARGE.clear_all(dir.path()).is_ok());
            assert!(!known(2) && other.exists());
            assert!(NO_ROOM.has(&root, &[4; 32]).ok().unwrap());
        }
    }
}
