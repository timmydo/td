//! One online logical backup for a separately enrolled SSH key.
use super::{field, invalid, Command, Path};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use td_alloc::format_into;

fn hex(value: &str, len: usize) -> io::Result<&str> {
    if value.len() != len || !value.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')) {
        return Err(invalid());
    }
    Ok(value)
}

fn send(path: &str, out: &mut impl Write) -> io::Result<()> {
    let (mut file, meta) = td_fs::open_real_file(Path::new(path), "backup member")?;
    out.write_all(&meta.len().to_be_bytes())?;
    if io::copy(&mut file, out)? != meta.len() {
        return Err(invalid());
    }
    Ok(())
}

/// Locks the repository's scratch directory, removes what an interrupted
/// export left there and makes a stage in it. Every helper holds the lock too,
/// so one that outlives its export is never cleared under its feet.
fn stage(repo: &str) -> io::Result<(File, td_fs::TempDir)> {
    let mut path = [0; 4096];
    let scratch =
        Path::new(format_into(&mut path, format_args!("{repo}/.backup")).map_err(|_| invalid())?);
    td_fs::private_dir(scratch)?;
    let lock = File::open(scratch)?;
    lock.try_lock()?;
    for entry in fs::read_dir(scratch)? {
        let entry = entry?;
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("export-"));
        if !ours || !entry.file_type()?.is_dir() {
            return Err(invalid());
        }
        td_fs::remove_owned_tree(&entry.path())?;
    }
    Ok((lock, td_fs::TempDir::new_in(scratch, "export")?))
}

pub(crate) fn serve(db: &str, run: &str, repo: &str) -> io::Result<()> {
    let id_only = match std::env::var("SSH_ORIGINAL_COMMAND").as_deref() {
        Ok("backup-store") => true,
        Ok("backup") => false,
        _ => return Err(invalid()),
    };
    if ![db, run, repo].iter().all(|p| Path::new(p).is_absolute()) {
        return Err(invalid());
    }
    td_fs::check_private_dir(Path::new(repo))?;
    let (lock, stage) = stage(repo)?;
    let mut input = [0; 4096];
    let input = format_into(
        &mut input,
        format_args!("{}/metadata.export", stage.display()),
    )
    .map_err(|_| invalid())?;
    let process = || -> io::Result<Command> {
        let mut cmd = Command::new(db);
        cmd.env_clear().stdin(lock.try_clone()?);
        Ok(cmd)
    };
    let mut report = [0; 1024];
    let digest = hex(
        field(
            process()?.args(["export", "--run", run, "--out", input]),
            11,
            &mut report,
        )?,
        64,
    )?;
    let mut metadata = [0; 1024];
    let store = hex(
        field(
            process()?.args(["verify-export", "--in", input]),
            3,
            &mut metadata,
        )?,
        32,
    )?;
    let mut src = [0; 4096];
    let src =
        format_into(&mut src, format_args!("{repo}/objects-{store}")).map_err(|_| invalid())?;
    td_fs::check_private_dir(Path::new(src))?;
    let mut out = io::stdout().lock();
    if id_only {
        return writeln!(out, "{store}");
    }
    let mut objects = [0; 4096];
    let objects = format_into(&mut objects, format_args!("{}/objects", stage.display()))
        .map_err(|_| invalid())?;
    let count = field(
        process()?.args([
            "copy-objects",
            "--in",
            input,
            "--dir",
            src,
            "--out",
            objects,
        ]),
        0,
        &mut [0; 512],
    )?
    .parse::<u64>()
    .map_err(|_| invalid())?;
    out.write_all(b"td-forge backup 2\n")?;
    out.write_all(store.as_bytes())?;
    out.write_all(digest.as_bytes())?;
    send(input, &mut out)?;
    out.write_all(&count.to_be_bytes())?;
    transfer(objects, count, &mut io::stdin().lock(), &mut out)?;
    stage.cleanup()?;
    out.write_all(b"done\n")?;
    out.flush()
}

const BATCH: usize = 256;

fn transfer(
    objects: &str,
    mut left: u64,
    requests: &mut impl Read,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut entries = fs::read_dir(objects)?;
    let mut keys = [[0u8; 64]; BATCH];
    let mut flags = [0; BATCH];
    let mut buf = [0; 4096];
    while left > 0 {
        let n = left.min(BATCH as u64) as usize;
        let keys = keys.get_mut(..n).ok_or_else(invalid)?;
        let flags = flags.get_mut(..n).ok_or_else(invalid)?;
        for key in keys.iter_mut() {
            let name = entries.next().ok_or_else(invalid)??.file_name();
            key.copy_from_slice(hex(name.to_str().ok_or_else(invalid)?, 64)?.as_bytes());
        }
        out.write_all(keys.as_flattened())?;
        out.flush()?;
        requests.read_exact(flags)?;
        // Only pick from this verified export. The peer never sends a path.
        for (key, &flag) in keys.iter().zip(flags.iter()) {
            match flag {
                0 => continue,
                1 => {}
                _ => return Err(invalid()),
            }
            let key = std::str::from_utf8(key).map_err(|_| invalid())?;
            let member =
                format_into(&mut buf, format_args!("{objects}/{key}")).map_err(|_| invalid())?;
            send(member, out)?;
        }
        left -= n as u64;
    }
    out.flush()?;
    if entries.next().is_some() || requests.read(&mut [0])? != 0 {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn require_exact_selection_and_send_only_requested_members() -> io::Result<()> {
        let objects = td_fs::TempDir::new("backup-requests")?;
        let dir = objects.to_str().unwrap();
        let count = BATCH + 1;
        for i in 0..count {
            fs::write(objects.join(format!("{i:064x}")), b"new")?;
        }
        let mut requests = vec![0u8; count];
        requests[0] = 1;
        requests[BATCH] = 1;
        let mut out = Vec::new();
        transfer(dir, count as u64, &mut requests.as_slice(), &mut out)?;
        assert_eq!(out.len(), count * 64 + 22);
        assert_eq!(&out[BATCH * 64..BATCH * 64 + 11], b"\0\0\0\0\0\0\0\x03new");
        assert!(out.ends_with(b"\0\0\0\0\0\0\0\x03new"));
        for n in [0, 1, BATCH - 1, BATCH] {
            assert!(transfer(dir, count as u64, &mut &requests[..n], &mut io::sink()).is_err());
        }
        requests[BATCH] = 2;
        assert!(transfer(dir, count as u64, &mut requests.as_slice(), &mut io::sink()).is_err());
        requests[BATCH] = 0;
        requests.push(0);
        assert!(transfer(dir, count as u64, &mut requests.as_slice(), &mut io::sink()).is_err());
        Ok(())
    }

    #[test]
    fn an_interrupted_export_does_not_block_the_next() -> io::Result<()> {
        let repo = td_fs::TempDir::new("backup-leftover")?;
        let scratch = repo.join(".backup");
        td_fs::private_dir(&scratch)?;
        let left = scratch.join("export-7-0");
        fs::create_dir_all(left.join("d/objects"))?;
        fs::write(left.join("d/metadata.export"), b"half")?;
        let (lock, made) = stage(repo.to_str().unwrap())?;
        assert!(!left.exists());
        assert_eq!(fs::read_dir(&scratch)?.count(), 1);
        // A running export is never taken for a leftover.
        assert!(stage(repo.to_str().unwrap()).is_err());
        assert!(made.exists());
        drop((lock, made));
        assert_eq!(fs::read_dir(&scratch)?.count(), 0);
        Ok(())
    }

    #[test]
    fn unknown_contents_of_the_scratch_directory_stay() -> io::Result<()> {
        let repo = td_fs::TempDir::new("backup-unknown")?;
        let scratch = repo.join(".backup");
        td_fs::private_dir(&scratch)?;
        fs::write(scratch.join("export-7-0"), b"a file")?;
        assert!(stage(repo.to_str().unwrap()).is_err());
        fs::remove_file(scratch.join("export-7-0"))?;
        fs::create_dir(scratch.join("notes"))?;
        assert!(stage(repo.to_str().unwrap()).is_err());
        assert!(scratch.join("notes").exists());
        Ok(())
    }
}
