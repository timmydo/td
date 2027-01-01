//! Pull a server-checked stream and check the local bytes before rotating.

mod rotation;

use rotation::{labels, Retention};
use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{self, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use td_db::backup;

const USAGE: &str = "usage: td-mail-backup pull DIRECTORY | verify FILE";
const SSH: &[&str] = &[
    "-T",
    "-a",
    "-x",
    "-oBatchMode=yes",
    "-oIdentitiesOnly=yes",
    "-oStrictHostKeyChecking=yes",
    "-oClearAllForwardings=yes",
    "-oControlPath=none",
    "-oRemoteCommand=none",
    "-oConnectTimeout=30",
    "-oServerAliveInterval=15",
    "-oServerAliveCountMax=4",
    "--",
    "mail-backup",
];

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
enum Error {
    Reason(&'static str),
    Io(io::Error),
    Saved(&'static str, io::Error),
    Command(&'static str, ExitStatus),
    Stream(backup::StreamError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reason(reason) => f.write_str(reason),
            Self::Io(error) => error.fmt(f),
            Self::Saved(stage, error) => write!(
                f,
                "daily copy published, {stage}: {error}. Check the copies before retrying."
            ),
            Self::Command(op, status) => write!(f, "ssh mail-backup {op}: {status}"),
            Self::Stream(error) => write!(f, "backup refused: {error}"),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn remote(op: &'static str, output: Option<File>) -> Result<()> {
    let status = Command::new("ssh")
        .args(SSH)
        .arg(op)
        .stdin(Stdio::null())
        .stdout(output.map_or_else(Stdio::inherit, Stdio::from))
        .status()?;
    if !status.success() {
        return Err(Error::Command(op, status));
    }
    Ok(())
}

fn verify(file: File) -> Result<u64> {
    backup::read(file, &mut |_| Ok(()))
        .map(|summary| summary.blocks)
        .map_err(Error::Stream)
}

// Use the locked directory even if the mount or the path changes.
fn member<'a>(
    directory: &File,
    name: impl fmt::Display,
    buf: &'a mut [u8; 64],
) -> Result<&'a Path> {
    td_alloc::format_into(
        buf,
        format_args!("/proc/self/fd/{}/{name}", directory.as_raw_fd()),
    )
    .map(Path::new)
    .map_err(|_| Error::Reason("cannot format backup path"))
}

struct Staging<'a> {
    download: &'a Path,
    link: &'a Path,
}

impl Staging<'_> {
    fn clear(&self) -> io::Result<()> {
        for path in [self.download, self.link] {
            match fs::remove_file(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                other => other?,
            }
        }
        Ok(())
    }
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        let _ = self.clear();
    }
}

fn pull(path: &Path, now: i64, out: &mut impl Write) -> Result<()> {
    td_fs::check_private_dir(path)?;
    let dir = File::open(path)?;
    dir.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => Error::Reason("a backup is already in progress"),
        TryLockError::Error(e) => Error::Io(e),
    })?;
    save(
        &dir,
        now,
        out,
        |file| remote("backup", Some(file)),
        File::sync_all,
    )?;
    remote("status", None)
}

fn save(
    dir: &File,
    now: i64,
    out: &mut impl Write,
    download_copy: impl FnOnce(File) -> Result<()>,
    sync: impl Fn(&File) -> io::Result<()>,
) -> Result<()> {
    let (today, week) = labels(now)?;
    let mut parent = [0; 64];
    let root = member(dir, ".", &mut parent)?;
    // Check the opened directory as well as the pathname.
    td_fs::check_private_dir(root)?;
    // The server marks a whole transfer as fresh even if we cannot keep it.
    Retention::plan(root, today, week)?;
    let mut download = [0; 64];
    let mut link = [0; 64];
    let staging = Staging {
        download: member(dir, ".mail-backup.part", &mut download)?,
        link: member(dir, ".mail-week.part", &mut link)?,
    };
    staging.clear()?;
    let mut file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(staging.download)?;
    // Check hard-link support before requesting the stream.
    fs::hard_link(staging.download, staging.link)?;
    download_copy(file.try_clone()?)?;
    sync(&file)?;
    file.rewind()?;
    let blocks = verify(file)?;
    // The directory may have changed during a long download.
    let retention = Retention::plan(root, today, week)?;
    fs::rename(staging.download, member(dir, today, &mut [0; 64])?)?;
    fs::rename(staging.link, member(dir, week, &mut [0; 64])?)
        .map_err(|e| Error::Saved("publishing the weekly copy", e))?;
    sync(dir).map_err(|e| Error::Saved("syncing both names, durability uncertain", e))?;
    writeln!(out, "verified {blocks} blocks, saved {today} and {week}")
        .and_then(|()| out.flush())
        .map_err(|e| Error::Saved("writing the confirmation", e))?;
    retention
        .prune(root)
        .map_err(|e| Error::Saved("pruning old copies", e))?;
    sync(dir).map_err(|e| Error::Saved("syncing the removals", e))
}

fn execute(mut args: impl Iterator<Item = std::ffi::OsString>, out: &mut impl Write) -> Result<()> {
    let op = args.next().ok_or(Error::Reason(USAGE))?;
    let arg = args.next();
    if op == "--help" && arg.is_none() {
        writeln!(out, "{USAGE}")?;
        writeln!(
            out,
            "Pull using the mail-backup SSH alias into an existing private directory."
        )?;
        writeln!(
            out,
            "Keep seven daily copies and eight weekly copies. See td-mta/OPERATING.md."
        )?;
        return Ok(());
    }
    let value = arg.ok_or(Error::Reason(USAGE))?;
    if args.next().is_some() {
        return Err(Error::Reason(USAGE));
    }
    let path = Path::new(&value);
    if op == "pull" {
        return pull(path, td_civil_std::now_unix(), out);
    }
    if op == "verify" {
        let (file, _) = td_fs::open_real_file(path, "backup")?;
        let blocks = verify(file)?;
        writeln!(out, "verified {blocks} blocks in {}", path.display())?;
        return Ok(());
    }
    Err(Error::Reason(USAGE))
}

fn main() -> ExitCode {
    let mut out = io::stdout().lock();
    match execute(std::env::args_os().skip(1), &mut out)
        .and_then(|()| out.flush().map_err(Error::Io))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("td-mail-backup: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/stream.rs"]
mod fixture;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn a_newer_copy_arriving_during_the_download_still_stops_publication() -> Result<()> {
        let home = td_fs::TempDir::new_in(Path::new("/dev/shm"), "mail-late")?;
        let dir = File::open(home.path())?;
        let error = save(
            &dir,
            0,
            &mut io::sink(),
            |mut file| {
                file.write_all(&fixture::stream())?;
                fs::write(home.join("mail-1970-01-02"), b"newer")?;
                Ok(())
            },
            File::sync_all,
        )
        .unwrap_err();
        assert!(error.to_string().contains("newer backup"));
        assert_eq!(fs::read_dir(home.path())?.count(), 1);
        assert_eq!(fs::read(home.join("mail-1970-01-02"))?, b"newer");
        Ok(())
    }

    #[test]
    fn pruning_failure_reports_that_the_copy_was_saved() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let home = td_fs::TempDir::new_in(Path::new("/dev/shm"), "mail-prune")?;
        let dir = File::open(home.path())?;
        let bytes = fixture::stream();
        let result = save(
            &dir,
            0,
            &mut io::sink(),
            |mut file| {
                file.write_all(&bytes)?;
                Ok(())
            },
            |file| {
                file.sync_all()?;
                if file.metadata()?.is_dir() {
                    file.set_permissions(fs::Permissions::from_mode(0o300))?;
                }
                Ok(())
            },
        );
        dir.set_permissions(fs::Permissions::from_mode(0o700))?;
        let diagnostic = result.unwrap_err().to_string();
        assert!(
            diagnostic.contains("daily copy published") && diagnostic.contains("pruning"),
            "{diagnostic}"
        );
        assert_eq!(fs::read(home.join("mail-1970-01-01"))?, bytes);
        assert_eq!(fs::read(home.join("mail-week-1970-01"))?, bytes);
        Ok(())
    }

    #[test]
    fn short_write_and_sync_failures_preserve_the_recovery_points() -> Result<()> {
        let home = td_fs::TempDir::new_in(Path::new("/dev/shm"), "mail-save")?;
        let dir = File::open(home.path())?;
        let day = home.join("mail-1970-01-01");
        let week = home.join("mail-week-1970-01");
        File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&day)?
            .write_all(b"previous")?;
        fs::hard_link(&day, &week)?;
        for n in 1..=8 {
            fs::write(home.join(format!("mail-1969-12-{n:02}")), b"old")?;
        }
        let original = fs::metadata(&day)?;
        let bytes = fixture::stream();
        let full = || io::Error::from_raw_os_error(28);
        let receive = |mut file: File| {
            file.write_all(&bytes)?;
            Ok(())
        };
        let partial = |mut file: File| {
            file.write_all(&bytes[..64])?;
            Err(Error::Io(full()))
        };
        let unchanged = |err: Error| -> Result<()> {
            assert!(matches!(err, Error::Io(_)));
            for path in [&day, &week] {
                let meta = fs::metadata(path)?;
                assert_eq!(
                    (meta.ino(), meta.nlink(), meta.mode()),
                    (original.ino(), 2, original.mode())
                );
                assert_eq!(fs::read(path)?, b"previous");
            }
            assert_eq!(fs::read_dir(home.path())?.count(), 10);
            Ok(())
        };
        unchanged(save(&dir, 0, &mut io::sink(), partial, File::sync_all).unwrap_err())?;
        unchanged(save(&dir, 0, &mut io::sink(), receive, |_| Err(full())).unwrap_err())?;
        let error = save(&dir, 0, &mut io::sink(), receive, |file| {
            if file.metadata()?.is_dir() {
                return Err(full());
            }
            file.sync_all()
        })
        .unwrap_err();
        assert!(matches!(error, Error::Saved(..)));
        assert!(error.to_string().contains("durability uncertain"));
        assert_eq!(fs::read(&day)?, bytes);
        assert_eq!(fs::metadata(&day)?.ino(), fs::metadata(&week)?.ino());
        assert_eq!(
            fs::read_dir(home.path())?.count(),
            10,
            "no pruning before directory sync"
        );
        Ok(())
    }
}
