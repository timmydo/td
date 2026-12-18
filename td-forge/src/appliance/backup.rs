//! One online logical backup for a separately enrolled SSH key.
use super::{field, invalid, Command, Path, Stdio};
use std::fs::{self, File};
use std::io::{self, Write};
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
    let mut path = [0; 4096];
    let scratch =
        Path::new(format_into(&mut path, format_args!("{repo}/.backup")).map_err(|_| invalid())?);
    td_fs::private_dir(scratch)?;
    let lock = File::open(scratch)?;
    lock.try_lock()?;
    // A crash can leave a full backup here. Never accumulate another one.
    if fs::read_dir(scratch)?.next().is_some() {
        return Err(invalid());
    }
    let stage = td_fs::TempDir::new_in(scratch, "export")?;
    let mut input = [0; 4096];
    let input = format_into(
        &mut input,
        format_args!("{}/metadata.export", stage.display()),
    )
    .map_err(|_| invalid())?;
    let process = || {
        let mut cmd = Command::new(db);
        cmd.env_clear().stdin(Stdio::null());
        cmd
    };
    let mut report = [0; 1024];
    let digest = hex(
        field(
            process().args(["export", "--run", run, "--out", input]),
            11,
            &mut report,
        )?,
        64,
    )?;
    let mut metadata = [0; 1024];
    let store = hex(
        field(
            process().args(["verify-export", "--in", input]),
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
        process().args([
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
    out.write_all(b"td-forge backup 1\n")?;
    out.write_all(store.as_bytes())?;
    out.write_all(digest.as_bytes())?;
    send(input, &mut out)?;
    out.write_all(&count.to_be_bytes())?;
    let mut left = count;
    for entry in fs::read_dir(objects)? {
        left = left.checked_sub(1).ok_or_else(invalid)?;
        let name = entry?.file_name();
        let key = hex(name.to_str().ok_or_else(invalid)?, 64)?;
        out.write_all(key.as_bytes())?;
        let mut buf = [0; 4096];
        let member =
            format_into(&mut buf, format_args!("{objects}/{key}")).map_err(|_| invalid())?;
        send(member, &mut out)?;
    }
    if left != 0 {
        return Err(invalid());
    }
    stage.cleanup()?;
    out.write_all(b"done\n")?;
    out.flush()
}
