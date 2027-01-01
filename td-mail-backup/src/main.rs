//! Pull a server-checked stream and check the local bytes before rotating.
//! With a public key the copy is encrypted on its way to the disk.

mod rotation;
mod sealed;
mod secret;

use rotation::{labels, Retention};
use sealed::{Fresh, Keys, Opener, Public, Sealer, Secret, Written};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{self, IsTerminal, Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use td_db::backup;

const USAGE: &str = "usage: td-mail-backup key FILE | pull DIRECTORY [--key FILE] | \
                     verify [--secret | --secret-stdin] FILE | open [--secret-stdin] FILE";
const HELP: &str = "\
key     Make a key for encrypted copies. Its public part goes to FILE. Its
        secret is shown once, on the terminal, for you to keep.
pull    Save a backup in an existing private directory, by the mail-backup
        SSH alias. Keep seven daily copies and eight weekly copies. With
        --key each is encrypted for the public part in FILE.
verify  Check a copy. Only the secret can look into an encrypted one.
open    Write the backup in an encrypted copy to standard output, a pipe or
        a file. It asks for the secret at the terminal.
See td-mta/OPERATING.md.";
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
    Sealed(sealed::Error),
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
            Self::Sealed(error) => error.fmt(f),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<sealed::Error> for Error {
    fn from(error: sealed::Error) -> Self {
        match error {
            sealed::Error::Io(error) => Self::Io(error),
            other => Self::Sealed(other),
        }
    }
}

fn ssh(op: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.args(SSH).arg(op).stdin(Stdio::null());
    ssh
}

fn succeeded(op: &'static str, status: ExitStatus) -> Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(Error::Command(op, status))
    }
}

fn remote(op: &'static str, output: Option<File>) -> Result<()> {
    let output = output.map_or_else(Stdio::inherit, Stdio::from);
    succeeded(op, ssh(op).stdout(output).status()?)
}

fn verify(stream: impl Read) -> Result<u64> {
    backup::read(stream, &mut |_| Ok(()))
        .map(|summary| summary.blocks)
        .map_err(Error::Stream)
}

/// What an encrypted copy has to be when it is read back.
struct Sealed {
    blocks: u64,
    written: Written,
}

/// Encrypts what the checker reads through it.
struct Tee<R, W> {
    input: R,
    sealer: Sealer<W>,
    failure: Option<sealed::Error>,
}

impl<R: Read, W: Write> Read for Tee<R, W> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(bytes)?;
        if let Err(error) = self.sealer.write(bytes.get(..count).unwrap_or_default()) {
            self.failure = Some(error);
            return Err(io::Error::from(io::ErrorKind::Other));
        }
        Ok(count)
    }
}

impl<R: Read, W: Write> Tee<R, W> {
    /// Nothing has to be believed of a file before `ended` agreed and the
    /// last piece was written.
    fn seal(mut self, ended: impl FnOnce(&Result<u64>) -> Result<()>) -> Result<Sealed> {
        let mut blocks = verify(&mut self);
        if let Some(error) = self.failure.take() {
            blocks = Err(Error::from(error));
        }
        // A sender that is still at work learns that nobody reads.
        drop(self.input);
        let sent = ended(&blocks);
        let blocks = match blocks {
            // The transport says better why the stream is short.
            Err(Error::Stream(backup::StreamError::Truncated)) if sent.is_err() => {
                return Err(sent.err().unwrap_or(Error::Reason("the backup is short")))
            }
            other => other?,
        };
        sent?;
        Ok(Sealed {
            blocks,
            written: self.sealer.finish()?,
        })
    }
}

fn receive_sealed(file: File, public: &Public) -> Result<Sealed> {
    let sealer = Sealer::new(file, public, &Fresh::generate()?)?;
    let mut child = ssh("backup").stdout(Stdio::piped()).spawn()?;
    let Some(input) = child.stdout.take() else {
        return Err(Error::Reason("ssh has no output"));
    };
    let tee = Tee {
        input,
        sealer,
        failure: None,
    };
    tee.seal(|checked| {
        if !matches!(
            checked,
            Ok(_) | Err(Error::Stream(backup::StreamError::Truncated))
        ) {
            let _ = child.kill();
        }
        succeeded("backup", child.wait()?)
    })
}

/// Whether `file` is an encrypted copy. Reading starts over afterwards.
fn is_sealed(mut file: &File) -> Result<bool> {
    let mut start = [0; sealed::MAGIC.len()];
    let sealed = match file.read_exact(&mut start) {
        Ok(()) => start == *sealed::MAGIC,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => false,
        Err(error) => return Err(Error::from(error)),
    };
    file.rewind()?;
    Ok(sealed)
}

const KEY_TITLE: &[u8] = b"td-mail-backup public key 1\n";
const KEY_ID: usize = 16;
const KEY_TEXT: usize = KEY_TITLE.len() + KEY_ID + 1 + 2 * Public::LEN + 1;

/// The public key as its file holds it: a title, the name and the key.
fn key_text(public: &Public) -> Result<[u8; KEY_TEXT]> {
    let mut key = [0; Public::LEN];
    for (out, byte) in key.iter_mut().zip(public.parts().into_iter().flatten()) {
        *out = *byte;
    }
    let mut text = [b'\n'; KEY_TEXT];
    let (title, rest) = text.split_at_mut(KEY_TITLE.len());
    title.copy_from_slice(KEY_TITLE);
    let long = |_| Error::Reason("cannot format the public key");
    td_alloc::format_into(rest, format_args!("{}", public.id())).map_err(long)?;
    let hex = rest.get_mut(KEY_ID + 1..).unwrap_or_default();
    td_encoding::hex_into(&key, hex).ok_or(Error::Reason("cannot format the public key"))?;
    Ok(text)
}

fn read_key(path: &Path) -> Result<Public> {
    let damaged =
        || Error::Reason("the public key file is damaged, or none: nothing was asked for");
    let (mut file, metadata) = td_fs::open_real_file(path, "public key")?;
    // Whoever can change it can read every copy from then on.
    let owner = fs::metadata("/proc/self")?.uid();
    if (metadata.uid() != owner && metadata.uid() != 0) || metadata.mode() & 0o022 != 0 {
        return Err(Error::Reason(
            "the public key file must be yours and closed to changes by others",
        ));
    }
    let mut text = [0; KEY_TEXT];
    if metadata.len() != KEY_TEXT as u64 {
        return Err(damaged());
    }
    file.read_exact(&mut text)?;
    let mut key = [0; Public::LEN];
    let hex = text.get(KEY_TITLE.len() + KEY_ID + 1..KEY_TEXT - 1);
    hex.and_then(|hex| td_encoding::from_hex_into(hex, &mut key))
        .ok_or_else(damaged)?;
    let public = Public::decode(&key)?;
    // The name in the file finds a damaged key, and the title another kind.
    if key_text(&public)? != text {
        return Err(damaged());
    }
    Ok(public)
}

fn make_key(path: &Path, out: &mut impl Write) -> Result<()> {
    let exists = || Error::Reason("that file exists: a key is never replaced, name a new file");
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::from(error)),
        Ok(_) => return Err(exists()),
    }
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = File::open(parent)?;
    let secret = Secret::generate()?;
    let public = secret.keys()?.public;
    secret::hand_over(&secret, public.id())?;
    let text = key_text(&public)?;
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => exists(),
            _ => Error::Io(error),
        })?;
    if let Err(error) = file.write_all(&text).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(Error::from(error));
    }
    parent.sync_all()?;
    writeln!(
        out,
        "made key {}, public part in {}",
        public.id(),
        path.display()
    )?;
    Ok(())
}

/// Check the backup in an encrypted copy, every byte of both.
fn verify_sealed(mut file: &File, keys: &Keys) -> Result<u64> {
    file.rewind()?;
    let mut opener = Opener::new(file, file.metadata()?.len(), keys)?;
    let blocks = verify(&mut opener);
    match opener.failure() {
        Some(error) => Err(Error::from(error)),
        None => blocks,
    }
}

/// Write the backup in `file` to `out`. All of it is checked before the
/// first byte goes out. If the file changes after that, the output ends
/// before its last piece, and nothing takes a backup without its trailer.
fn open_sealed(mut file: &File, keys: &Keys, mut out: impl Write) -> Result<()> {
    verify_sealed(file, keys)?;
    file.rewind()?;
    let mut opener = Opener::new(file, file.metadata()?.len(), keys)?;
    loop {
        let piece = opener.advance()?;
        if piece.is_empty() {
            return Ok(out.flush()?);
        }
        out.write_all(piece)?;
    }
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

fn pull(path: &Path, key: Option<&Path>, now: i64, out: &mut impl Write) -> Result<()> {
    let public = key.map(read_key).transpose()?;
    td_fs::check_private_dir(path)?;
    let dir = File::open(path)?;
    dir.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => Error::Reason("a backup is already in progress"),
        TryLockError::Error(e) => Error::Io(e),
    })?;
    if public.is_none() {
        refuse_beside_sealed(member(&dir, ".", &mut [0; 64])?)?;
    }
    save(
        &dir,
        now,
        out,
        |file| match &public {
            Some(public) => receive_sealed(file, public).map(Some),
            None => remote("backup", Some(file)).map(|()| None),
        },
        File::sync_all,
    )?;
    remote("status", None)
}

/// A forgotten `--key` must not put a readable copy among encrypted ones.
fn refuse_beside_sealed(directory: &Path) -> Result<()> {
    rotation::visit(directory, |_, entry| {
        if entry.file_type()?.is_file() && is_sealed(&File::open(entry.path())?)? {
            return Err(Error::Reason(
                "the copies here are encrypted: name the public key with --key",
            ));
        }
        Ok(())
    })
}

fn save(
    dir: &File,
    now: i64,
    out: &mut impl Write,
    download_copy: impl FnOnce(File) -> Result<Option<Sealed>>,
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
    let sealed = download_copy(file.try_clone()?)?;
    sync(&file)?;
    file.rewind()?;
    let blocks = match &sealed {
        Some(sealed) => {
            if sealed::whole(&file, file.metadata()?.len())? != sealed.written {
                return Err(Error::Reason(
                    "the disk holds something else than was written",
                ));
            }
            sealed.blocks
        }
        None => verify(file)?,
    };
    // The directory may have changed during a long download.
    let retention = Retention::plan(root, today, week)?;
    fs::rename(staging.download, member(dir, today, &mut [0; 64])?)?;
    fs::rename(staging.link, member(dir, week, &mut [0; 64])?)
        .map_err(|e| Error::Saved("publishing the weekly copy", e))?;
    sync(dir).map_err(|e| Error::Saved("syncing both names, durability uncertain", e))?;
    let written = match &sealed {
        Some(Sealed { blocks, written }) => writeln!(
            out,
            "verified {blocks} blocks, encrypted for key {}, saved {today} and {week}",
            written.id
        ),
        None => writeln!(out, "verified {blocks} blocks, saved {today} and {week}"),
    };
    written
        .and_then(|()| out.flush())
        .map_err(|e| Error::Saved("writing the confirmation", e))?;
    retention
        .prune(root)
        .map_err(|e| Error::Saved("pruning old copies", e))?;
    sync(dir).map_err(|e| Error::Saved("syncing the removals", e))
}

/// How the secret is given.
#[derive(Clone, Copy, PartialEq)]
enum Given {
    Terminal,
    Input,
}

impl Given {
    /// Nobody is asked for the secret of a file that cannot be opened.
    fn keys(self, file: &File) -> Result<Keys> {
        let id = sealed::needs(file, file.metadata()?.len())?;
        let secret = match self {
            Self::Terminal => secret::from_terminal(id)?,
            Self::Input => secret::from_input()?,
        };
        Ok(secret.keys()?)
    }
}

fn check(path: &Path, given: Option<Given>, out: &mut impl Write) -> Result<()> {
    let (file, metadata) = td_fs::open_real_file(path, "backup")?;
    let sealed = is_sealed(&file)?;
    match given {
        Some(_) if !sealed => Err(Error::Reason(
            "this is no encrypted copy, and needs no secret",
        )),
        None if sealed => {
            let Written { id, length, .. } = sealed::whole(&file, metadata.len())?;
            writeln!(
                out,
                "unchanged since it was written for key {id}: {length} bytes in {}",
                path.display()
            )?;
            writeln!(
                out,
                "Only the secret shows whether it holds a good backup: verify --secret"
            )?;
            Ok(())
        }
        _ => {
            let blocks = match given {
                Some(given) => verify_sealed(&file, &given.keys(&file)?)?,
                None => verify(file)?,
            };
            writeln!(out, "verified {blocks} blocks in {}", path.display())?;
            Ok(())
        }
    }
}

fn open(path: &Path, given: Given) -> Result<()> {
    let (file, _) = td_fs::open_real_file(path, "backup")?;
    if !is_sealed(&file)? {
        return Err(Error::Reason(
            "this is no encrypted copy: if verify accepts it, use it as it is",
        ));
    }
    // Without std's own buffer, which nobody clears.
    let out = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    if out.is_terminal() {
        return Err(Error::Reason(
            "a terminal cannot take a backup: send the output into a pipe or a file",
        ));
    }
    open_sealed(&file, &given.keys(&file)?, out)
}

/// Whether `slot` was still empty. An argument may come once.
fn once<T>(slot: &mut Option<T>, value: T) -> bool {
    let empty = slot.is_none();
    *slot = Some(value);
    empty
}

fn execute(args: impl Iterator<Item = OsString>, out: &mut impl Write) -> Result<()> {
    let usage = || Error::Reason(USAGE);
    let mut args = args;
    let op = args.next().ok_or_else(usage)?;
    let (mut value, mut key, mut given) = (None, None, None);
    while let Some(arg) = args.next() {
        let fresh = if arg == "--key" && op == "pull" {
            once(&mut key, args.next().ok_or_else(usage)?)
        } else if arg == "--secret" && op == "verify" {
            once(&mut given, Given::Terminal)
        } else if arg == "--secret-stdin" && (op == "verify" || op == "open") {
            once(&mut given, Given::Input)
        } else {
            // A mistyped option is no file name.
            !arg.as_encoded_bytes().starts_with(b"--") && once(&mut value, arg)
        };
        if !fresh {
            return Err(usage());
        }
    }
    if op == "--help" && value.is_none() {
        writeln!(out, "{USAGE}\n{HELP}")?;
        return Ok(());
    }
    let value = value.ok_or_else(usage)?;
    let path = Path::new(&value);
    match op.to_str() {
        Some("key") => make_key(path, out),
        Some("pull") => pull(
            path,
            key.as_deref().map(Path::new),
            td_civil_std::now_unix(),
            out,
        ),
        Some("verify") => check(path, given, out),
        Some("open") => open(path, given.unwrap_or(Given::Terminal)),
        _ => Err(usage()),
    }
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
                Ok(None)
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
                Ok(None)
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
            Ok(None)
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

    fn keys() -> Keys {
        sealed::tests::secret().keys().unwrap()
    }

    /// An encrypted copy of `stream`, as `pull` writes it.
    fn encrypted(stream: &[u8]) -> Result<File> {
        let home = td_fs::TempDir::new_in(Path::new("/dev/shm"), "mail-sealed")?;
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(home.join("copy"))?;
        let tee = Tee {
            input: stream,
            sealer: Sealer::new(&file, &keys().public, &Fresh::generate()?)?,
            failure: None,
        };
        let sealed = tee.seal(|_| Ok(()))?;
        file.rewind()?;
        assert!(sealed::whole(&file, file.metadata()?.len())? == sealed.written);
        Ok(file)
    }

    /// What the mail server's `restore` does with what comes in: whether it
    /// takes it, and whether a store is there afterwards.
    fn restore(stream: &[u8]) -> (std::result::Result<Vec<u8>, backup::StreamError>, bool) {
        use td_db::{io::Storage, layout::MIN_STORE, sim::SimStorage, superblock};
        let storage = SimStorage::new(0, MIN_STORE, 1).unwrap();
        let result = backup::restore(&storage, stream, [3; 16], None).map(|_| {
            let mut store = vec![0; storage.size().unwrap() as usize];
            storage.read_at(&mut store, 0).unwrap();
            store
        });
        let store = storage.size().unwrap() > 0 && superblock::select_read_only(&storage).is_ok();
        (result, store)
    }

    #[test]
    fn a_backup_restores_to_the_same_store_through_an_encrypted_copy() -> Result<()> {
        for stream in [fixture::stream(), fixture::long()] {
            let file = encrypted(&stream)?;
            let mut out = Vec::new();
            open_sealed(&file, &keys(), &mut out)?;
            assert!(out == stream);
            let (direct, there) = restore(&stream);
            assert!(there && direct.is_ok());
            assert!(restore(&out).0 == direct);
        }
        // The encrypted copy itself is no backup to the server.
        let mut raw = Vec::new();
        encrypted(&fixture::stream())?.read_to_end(&mut raw)?;
        let (refused, there) = restore(&raw);
        assert!(refused.is_err() && !there);
        Ok(())
    }

    /// `open` can only stop early: a bad piece, a broken pipe or a stopped
    /// process leave the start of the backup. None of these is taken.
    #[test]
    fn restore_takes_no_start_of_a_backup() -> Result<()> {
        let stream = fixture::long();
        let pieces = stream.len().div_ceil(sealed::PIECE);
        assert!(pieces > 20);
        let mut cuts: Vec<usize> = (0..pieces).map(|n| n * sealed::PIECE).collect();
        cuts.extend([1, 15, 16, 79, 80, 96, 97]);
        cuts.extend((1..=90).map(|n| stream.len() - n));
        for cut in cuts {
            let (refused, there) = restore(&stream[..cut]);
            assert_eq!(refused.err(), Some(backup::StreamError::Truncated), "{cut}");
            assert!(!there, "{cut}");
        }
        Ok(())
    }

    #[test]
    fn open_checks_everything_before_the_first_byte_goes_out() -> Result<()> {
        use std::os::unix::fs::FileExt;
        let file = encrypted(&fixture::long())?;
        let length = file.metadata()?.len();
        for at in [0, 500, 2_000, length / 2, length - 40, length - 1] {
            let mut byte = [0];
            file.read_exact_at(&mut byte, at)?;
            file.write_all_at(&[byte[0] ^ 1], at)?;
            let mut out = Vec::new();
            assert!(open_sealed(&file, &keys(), &mut out).is_err());
            assert!(out.is_empty(), "{at}");
            file.write_all_at(&byte, at)?;
        }

        // The file changes after the check, while it goes out.
        struct Spoil<'a>(&'a File, u64, Vec<u8>);
        impl Write for Spoil<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.write_all_at(b"spoilt", self.1)?;
                self.2.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut out = Spoil(&file, length - 100, Vec::new());
        assert!(matches!(
            open_sealed(&file, &keys(), &mut out),
            Err(Error::Sealed(sealed::Error::Piece(_)))
        ));
        assert!(!out.2.is_empty());
        let (refused, there) = restore(&out.2);
        assert_eq!(refused.err(), Some(backup::StreamError::Truncated));
        assert!(!there);
        Ok(())
    }

    #[test]
    fn a_copy_that_reads_back_differently_is_not_published() -> Result<()> {
        use std::os::unix::fs::FileExt;
        let home = td_fs::TempDir::new_in(Path::new("/dev/shm"), "mail-back")?;
        let dir = File::open(home.path())?;
        let stream = fixture::stream();
        let receive = |file: File| {
            let tee = Tee {
                input: &stream[..],
                sealer: Sealer::new(file, &keys().public, &Fresh::generate()?)?,
                failure: None,
            };
            tee.seal(|_| Ok(())).map(Some)
        };
        // Another whole file in its place, which passes every check but one.
        let other = encrypted(&stream)?;
        let error = save(&dir, 0, &mut io::sink(), receive, |file| {
            let mut bytes = vec![0; file.metadata()?.len() as usize];
            other.read_exact_at(&mut bytes, 0)?;
            file.write_all_at(&bytes, 0)
        })
        .unwrap_err();
        assert!(error.to_string().contains("something else"), "{error}");
        let error = save(&dir, 0, &mut io::sink(), receive, |file| {
            file.write_all_at(b"x", 2_000)
        })
        .unwrap_err();
        assert!(error.to_string().contains("damaged"), "{error}");
        assert_eq!(fs::read_dir(home.path())?.count(), 0);
        save(&dir, 0, &mut io::sink(), receive, File::sync_all)?;
        assert_eq!(fs::read_dir(home.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn the_public_key_file_has_one_form() {
        let text = key_text(&keys().public).unwrap();
        assert!(text[..] == include_bytes!("../tests/support/known.key")[..]);
    }
}
