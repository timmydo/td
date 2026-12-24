//! Recovery runs under the enrollment lock. A child can outlive its worker.
use super::*;

fn note(slot: u8, buf: &mut [u8; 32]) -> io::Result<&Path> {
    Ok(Path::new(
        format_into(buf, format_args!("./guest-{slot}")).map_err(|_| invalid())?,
    ))
}

pub(super) fn vacant(slot: u8) -> io::Result<()> {
    match fs::symlink_metadata(note(slot, &mut [0; 32])?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(invalid()),
    }
}

pub(in super::super) fn scratch(
    root: &Path,
    slot: Option<u8>,
    id: Id,
) -> io::Result<td_fs::TempDir> {
    let Some(slot) = slot else {
        return td_fs::TempDir::new_in(root, "forge-ready");
    };
    let mut tag = [0; 96];
    let tag = format_into(&mut tag, format_args!("forge-guest-{id}")).map_err(|_| invalid())?;
    let scratch = td_fs::TempDir::new_in(root, tag)?;
    let dir = scratch.path().parent().ok_or_else(invalid)?;
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(invalid)?;
    let meta = dir.symlink_metadata()?;
    let parent = root.symlink_metadata()?;
    let mut buf = [0; 256];
    let data = format_into(
        &mut buf,
        format_args!(
            "{} {}:{} {} {name}",
            parent.dev(),
            parent.ino(),
            meta.dev(),
            meta.ino()
        ),
    )
    .map_err(|_| invalid())?;
    td_fs::replace(note(slot, &mut [0; 32])?, data.as_bytes(), 0o600)?;
    Ok(scratch)
}

pub(in super::super) fn retire(slot: u8, root: &Path) -> io::Result<()> {
    directory(root)?.sync_all()?;
    remove(note(slot, &mut [0; 32])?)
}

fn guest_root(config: &[u8]) -> io::Result<&Path> {
    let (args, _) = std::str::from_utf8(config)
        .map_err(|_| invalid())?
        .split_once("\n--connect\n")
        .ok_or_else(invalid)?;
    let mut fields = args.lines();
    let root = Path::new(fields.nth(6).ok_or_else(invalid)?);
    if !root.is_absolute()
        || !matches!(
            (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ),
            (Some(_), Some("--kvm"), Some(_), None, None, None)
                | (
                    Some(_),
                    Some("--kvm"),
                    Some(_),
                    Some("--vm-memory-mib"),
                    Some(_),
                    None
                )
        )
    {
        return Err(invalid());
    }
    Ok(root)
}

fn target<'a>(
    root: &Path,
    id: &[u8],
    data: &[u8],
    buf: &'a mut [u8; 4096],
) -> io::Result<Option<(&'a Path, File)>> {
    let (key, name) = std::str::from_utf8(data)
        .map_err(|_| invalid())?
        .rsplit_once(' ')
        .ok_or_else(invalid)?;
    let id = std::str::from_utf8(id).map_err(|_| invalid())?;
    let mut prefix = [0; 96];
    let prefix =
        format_into(&mut prefix, format_args!("forge-guest-{id}-")).map_err(|_| invalid())?;
    let (pid, seq) = name
        .strip_prefix(prefix)
        .and_then(|s| s.split_once('-'))
        .ok_or_else(invalid)?;
    if id.len() != 64
        || !id.bytes().all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f'))
        || revision_number(pid).is_err()
        || pid.parse::<u32>().is_err()
        || previous_number(seq).is_err()
    {
        return Err(invalid());
    }
    td_fs::check_private_dir(root)?;
    // Not the device numbers: btrfs gets a new one at each mount, so after a
    // reboot they say nothing. The name holds the job, the inodes the rest.
    let inode = |key: &str| {
        let (dev, ino) = key.split_once(' ').ok_or_else(invalid)?;
        previous_number(dev).map_err(|_| invalid())?;
        revision_number(ino).map_err(|_| invalid())
    };
    let (parent, key) = key.split_once(':').ok_or_else(invalid)?;
    let (parent, key) = (inode(parent)?, inode(key)?);
    if parent != root.symlink_metadata()?.ino() {
        return Err(invalid());
    }
    let path = ready::child_path(root, name, buf)?;
    match td_fs::check_private_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    }
    let guard = directory(path)?;
    if key != guard.metadata()?.ino() {
        return Err(invalid());
    }
    Ok(Some((path, guard)))
}

pub(super) fn reclaim(slot: u8, id: &[u8], retry: bool) -> io::Result<()> {
    let data = match td_fs::read_bounded_real_file(note(slot, &mut [0; 32])?, "guest scratch", 256)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let config =
        td_fs::read_bounded_real_file(Path::new(SAVED), "worker configuration", MAX as u64)?;
    let root = fs::canonicalize(guest_root(&config)?)?;
    cleanup(&root, id, &data, || {
        if !retry || !enabled()? {
            return Err(io::Error::other("guest helper is still running"));
        }
        thread::sleep(TICK);
        Ok(())
    })?;
    retire(slot, &root)
}

fn cleanup(
    root: &Path,
    id: &[u8],
    data: &[u8],
    mut wait: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = [0; 4096];
    if let Some((_, guard)) = target(root, id, data, &mut buf)? {
        while !lock(&guard)? {
            wait()?;
        }
        // The lock pins an inode. Recheck both names after a long wait.
        let (path, _) = target(root, id, data, &mut buf)?.ok_or_else(invalid)?;
        td_fs::remove_owned_tree(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_during_lease_wait_survives() -> io::Result<()> {
        let root = td_fs::TempDir::new("lease-replace")?;
        let job = "b".repeat(64);
        let name = format!("forge-guest-{job}-1-0");
        let path = root.join(&name);
        td_fs::private_dir(&path)?;
        let meta = path.metadata()?;
        let parent = root.metadata()?;
        let note = format!(
            "{} {}:{} {} {name}",
            parent.dev(),
            parent.ino(),
            meta.dev(),
            meta.ino()
        );
        let lease = File::open(&path)?;
        lease.lock_shared()?;
        let mut held = Some(td_fs::HeldLock::new(lease));
        let result = cleanup(&root, job.as_bytes(), note.as_bytes(), || {
            fs::rename(&path, root.join("old"))?;
            td_fs::private_dir(&path)?;
            fs::write(path.join("other"), b"keep")?;
            // Unlocks, so the next attempt takes it and rechecks the names.
            drop(held.take());
            Ok(())
        });
        assert!(result.is_err_and(|e| e.kind() == io::ErrorKind::InvalidData));
        assert_eq!(fs::read(path.join("other"))?, b"keep");
        Ok(())
    }

    #[test]
    fn reclaim_only_the_bound_private_job() -> io::Result<()> {
        let root = td_fs::TempDir::new("recovery")?;
        let id = "a".repeat(64);
        let name = format!("forge-guest-{id}-576-0");
        let path = root.join(&name);
        td_fs::private_dir(&path)?;
        let meta = path.metadata()?;
        let parent = root.metadata()?;
        let key = format!(
            "{} {}:{} {}",
            parent.dev(),
            parent.ino(),
            meta.dev(),
            meta.ino()
        );
        let data = format!("{key} {name}");
        let valid = |job: &str, record: &str| {
            target(
                root.path(),
                job.as_bytes(),
                record.as_bytes(),
                &mut [0; 4096],
            )
            .map(|t| t.is_some())
        };
        assert!(valid(&id, &data)?);
        // A reboot gave the file system another device number.
        let (dev, ino) = (parent.dev() + 1, parent.ino());
        let moved = format!("{dev} {ino}:{dev} {} {name}", meta.ino());
        assert!(valid(&id, &moved)?);
        for (root, job) in [(ino + 1, meta.ino()), (ino, meta.ino() + 1)] {
            let other = format!("{dev} {root}:{dev} {job} {name}");
            assert!(valid(&id, &other).is_err());
        }
        let other_root = td_fs::TempDir::new("wrong-root")?;
        assert!(target(
            other_root.path(),
            id.as_bytes(),
            data.as_bytes(),
            &mut [0; 4096]
        )
        .is_err());
        for bad in [
            format!("0 0 {name}"),
            format!("{data}/escape"),
            format!("{key} .."),
            format!("{key} other"),
            format!("{key} forge-guest-{id}-1-../outside"),
        ] {
            assert!(valid(&id, &bad).is_err());
        }
        assert!(valid(&"b".repeat(64), &data).is_err());
        assert!(valid("unknown", &data).is_err());
        let other = root.join("other");
        fs::rename(&path, &other)?;
        assert!(!valid(&id, &data)?);
        for bad in [
            format!("{} {}:bogus {name}", parent.dev(), parent.ino()),
            format!("{key} forge-guest-{id}-+576-0"),
            format!("{key} forge-guest-{id}-576-00"),
            format!("{key} forge-guest-{id}-0-0"),
        ] {
            assert!(valid(&id, &bad).is_err(), "{bad}");
        }
        std::os::unix::fs::symlink(&other, &path)?;
        assert!(valid(&id, &data).is_err());
        fs::remove_file(&path)?;
        td_fs::private_dir(&path)?;
        assert!(valid(&id, &data).is_err());
        let config = b"1\nsuite\nbuilder\nobjects\nsources\ntools\n/scratch\nreports\n--kvm\n/kit\n--connect\n/bin/ssh\n";
        assert_eq!(guest_root(config)?, Path::new("/scratch"));
        let sized = b"1\nsuite\nbuilder\nobjects\nsources\ntools\n/scratch\nreports\n--kvm\n/kit\n--vm-memory-mib\n8192\n--connect\n/bin/ssh\n";
        assert_eq!(guest_root(sized)?, Path::new("/scratch"));
        assert!(guest_root(
            b"1\nsuite\nbuilder\nobjects\nsources\ntools\n/scratch\nreports\n--kvm\n/kit\n--vm-memory-mib\n--connect\n/bin/ssh\n"
        )
        .is_err());
        assert!(guest_root(
            b"1\nsuite\nbuilder\nobjects\nsources\ntools\n/scratch\nreports\n--connect\n/bin/ssh\n"
        )
        .is_err());
        Ok(())
    }
}
