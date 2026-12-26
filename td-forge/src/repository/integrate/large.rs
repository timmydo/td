//! Candidates whose commits are over what a check takes (DESIGN.md, "The
//! order of checks"). Each leaves an empty file in the repository's
//! directory, so its bundle is not built again at every look.
use super::*;
use std::os::fd::AsRawFd;
use std::time::Duration;
use td_git::pack::Error;

const NAME: &str = "too-large-";
/// Notes this old go once another is written. A candidate that still
/// stands is then found again.
const KEPT: Duration = Duration::from_secs(30 * 86_400);

/// Whether what a bundle holds, and not this machine or a full forge,
/// stopped it.
pub(super) fn is(failure: &Failure) -> bool {
    !failure.is_full() && matches!(failure, Failure::Pack(Error::Limit | Error::Exceeds(_)))
}

pub(super) fn noted(root: &File, ticket: &[u8; 32]) -> Result<bool, Failure> {
    let mut buf = [0; 128];
    let (fd, id) = (root.as_raw_fd(), Id::Sha256(*ticket));
    let path = format_into(&mut buf, format_args!("/proc/self/fd/{fd}/{NAME}{id}"))
        .map_err(|_| invalid())?;
    Ok(Path::new(path).try_exists()?)
}

pub(super) fn note(path: &Path, ticket: &[u8; 32]) -> Result<(), Failure> {
    let mut buf = [0; 96];
    let name = format_into(&mut buf, format_args!("{NAME}{}", Id::Sha256(*ticket)))
        .map_err(|_| invalid())?;
    td_fs::replace_cache(&directory(path)?, name.as_ref(), b"")?;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let ours = |name: &std::ffi::OsStr| name.as_encoded_bytes().starts_with(NAME.as_bytes());
        if !ours(&entry.file_name()) {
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_full_forge_makes_no_candidate_too_large() {
        use td_git::pack::Bound;
        assert!(is(&Error::Limit.into()) && is(&Error::Exceeds(Bound::Pack).into()));
        assert!(!is(&Error::Exceeds(Bound::Snapshot).into()));
    }

    #[test]
    fn a_note_names_one_candidate_and_old_ones_go() {
        let dir = td_fs::TempDir::new("too-large").unwrap();
        let root = directory(dir.path()).ok().unwrap();
        let known = |n: u8| noted(&root, &[n; 32]).ok().unwrap();
        assert!(!known(1));
        assert!(note(dir.path(), &[1; 32]).is_ok());
        assert!(known(1) && !known(2));
        let other = dir.join("builder-1-0");
        std::fs::write(&other, b"").unwrap();
        let old = std::time::SystemTime::now() - 2 * KEPT;
        for path in [
            dir.join(format!("{NAME}{}", Id::Sha256([1; 32]))),
            other.clone(),
        ] {
            let file = File::options().append(true).open(path).unwrap();
            file.set_modified(old).unwrap();
        }
        assert!(note(dir.path(), &[2; 32]).is_ok());
        assert!(!known(1) && known(2) && other.exists());
    }

    #[test]
    fn only_its_size_makes_a_candidate_too_large() {
        assert!(is(&Error::Limit.into()));
        assert!(is(&Error::Exceeds(td_git::pack::Bound::Pack).into()));
        for other in [Error::Allocation, Error::Checksum, Error::Missing] {
            assert!(!is(&other.into()));
        }
        assert!(!is(&refs::Error::Allocation.into()));
    }
}
