//! The pinned files of the commit a guest checks. The guest is offline, so
//! what its branch pins and the machine's snapshot lacks is downloaded here.
//! The pins are read as text; nothing of the branch runs.
use super::*;
use std::fs;
use std::process::{Command, Stdio};
use std::time::Duration;

/// On the job's disk: files for `/sources`, with [`CRATES`] below them.
pub(super) const FILES: &str = "pinned";
pub(super) const CRATES: &str = "crates";
/// The job's commit and main's, in a bare repository of the job's own.
pub(super) const REPOSITORY: &str = "pins.git";
/// Beside them, what the check's output says of them.
pub(super) const NOTES: &str = "pinned-notes";
/// The worker's own store of downloads, by SHA-256.
const STORE: &str = "pinned";
pub(super) const VENDOR: &str = "crate-vendor";
const CRATE: &str = ".crate";
const TABLE: &str = "recipes/src/source_pins.rs";
const ROOT: &str = "recipes/src/debian-root.lock";
const LOCKS: &str = ":(glob)**/Cargo.lock";
/// A crates.io program's lock, whose crates the recipe of the name in place
/// of `*` takes as a vendored set.
const RECIPE_LOCK: &str = "recipes/locks/*/Cargo.lock";
const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";
const MIRROR: &str = "https://releases.tdlinux.org/sources";
const HUB: &str = "https://registry-1.docker.io/v2/";
const HUB_TOKEN: &str = "https://auth.docker.io/token?service=registry.docker.io&scope=repository:";
/// The longest answer with a token, which holds it twice.
const TOKEN: usize = 32 * 1024;
/// The longest file of pins, and the longest list of such files.
const TEXT: u64 = 4 << 20;
const PATHS: u64 = 64 * 1024;
const URL: usize = 1024;
/// The largest file a pin may name, as td-feed bounds one.
const FILE: u64 = 4 << 30;
pub(super) const NOTE_BYTES: usize = 8 * 1024;
const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CONNECT: &str = "20";
const TRANSFER: &str = "1800";
/// Downloads without an answer before the rest is not tried: a machine
/// without a network must not wait for each file.
const SILENT: u8 = 5;
/// curl's statuses for an HTTP error, and for a file it cannot write.
const REFUSED: i32 = 22;
const UNWRITTEN: i32 = 23;

/// One file a commit pins.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pin<'a> {
    origin: Origin<'a>,
    sha256: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Origin<'a> {
    Url { file: &'a str, url: &'a str },
    Crate { name: &'a str, version: &'a str },
}

impl<'a> Pin<'a> {
    fn url(file: &'a str, sha256: &str, url: &'a str) -> Option<Self> {
        // A name of its own in a flat directory, and one word to curl.
        let plain = (1..=200).contains(&file.len())
            && !file.starts_with(['.', '-'])
            && !matches!(file, VENDOR | CRATES)
            && file.bytes().all(|b| b.is_ascii_graphic() && b != b'/');
        let https = url.len() < URL
            && url.starts_with("https://")
            // curl reads these as a pattern of several addresses, and
            // td-curl has no option to tell it otherwise.
            && url
                .bytes()
                .all(|b| b.is_ascii_graphic() && !b"[]{}".contains(&b));
        Some(Self {
            origin: Origin::Url { file, url },
            sha256: checks::digest(sha256).ok().filter(|_| plain && https)?,
        })
    }

    fn package(name: &'a str, version: &'a str, sha256: &str) -> Option<Self> {
        Self::crate_named(name, version, checks::digest(sha256).ok()?)
    }

    fn crate_named(name: &'a str, version: &'a str, sha256: [u8; 32]) -> Option<Self> {
        let word = |s: &str, longest: usize| {
            (1..=longest).contains(&s.len())
                && s.starts_with(|c: char| c.is_ascii_alphanumeric())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+._-".contains(&b))
        };
        (word(name, 64) && word(version, 128)).then_some(Self {
            origin: Origin::Crate { name, version },
            sha256,
        })
    }

    fn file<'b>(&'b self, buf: &'b mut [u8; 256]) -> io::Result<&'b str> {
        match self.origin {
            Origin::Url { file, .. } => Ok(file),
            Origin::Crate { name, version } => {
                format_into(buf, format_args!("{name}-{version}.crate")).map_err(|_| invalid())
            }
        }
    }

    fn address<'b>(&'b self, buf: &'b mut [u8; URL]) -> io::Result<&'b str> {
        match self.origin {
            Origin::Url { url, .. } => Ok(url),
            Origin::Crate { name, version } => format_into(
                buf,
                format_args!("https://static.crates.io/crates/{name}/{name}-{version}.crate"),
            )
            .map_err(|_| invalid()),
        }
    }
}

/// The string of `name: "..."` in one entry of the table.
fn field<'a>(entry: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = entry;
    loop {
        let (line, next) = rest.split_once('\n')?;
        let value = line
            .trim_start()
            .strip_prefix(name)
            .and_then(|value| value.strip_prefix(':'));
        if let Some(value) = value {
            // rustfmt puts a string too long for the line on the next.
            let value = if value.trim().is_empty() { next } else { value };
            let (text, _) = value.trim_start().strip_prefix('"')?.split_once('"')?;
            return Some(text);
        }
        rest = next;
    }
}

/// Each pin of [`TABLE`], none for an entry that is not read.
fn table(text: &str) -> impl Iterator<Item = Option<Pin<'_>>> {
    let text = text
        .split_once("\n#[cfg(test)]\nmod ")
        .map_or(text, |(shipped, _)| shipped);
    let mut declared = true;
    text.split("PinDef {").filter_map(move |entry| {
        // What follows the type's own declaration, or nothing yet.
        let skip = std::mem::replace(&mut declared, entry.ends_with("struct "));
        (!skip).then(|| {
            Pin::url(
                field(entry, "file")?,
                field(entry, "sha256")?,
                field(entry, "url")?,
            )
        })
    })
}

/// Each pin of [`ROOT`].
fn rows(text: &str) -> impl Iterator<Item = Option<Pin<'_>>> {
    text.lines().filter_map(|line| {
        let mut words = line.split_ascii_whitespace();
        matches!(words.next(), Some("layer" | "deb")).then(|| {
            let (_key, file, sha256) = (words.next()?, words.next()?, words.next()?);
            let (_size, url) = (words.next()?, words.next()?);
            Pin::url(file, sha256, url)
        })
    })
}

/// The recipe a lock is the vendored set of, if it is one's.
fn recipe(path: &str) -> Option<&str> {
    let (before, after) = RECIPE_LOCK.split_once('*')?;
    let name = path.strip_prefix(before)?.strip_suffix(after)?;
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    plain.then_some(name)
}

/// The value of `name = "..."` in one entry of a lock.
fn value<'a>(entry: &'a str, name: &str) -> Option<&'a str> {
    entry.lines().find_map(|line| {
        line.strip_prefix(name)?
            .strip_prefix(" = \"")?
            .strip_suffix('"')
    })
}

fn entries(text: &str) -> impl Iterator<Item = &str> {
    text.split("[[package]]\n").skip(1)
}

/// The one package a lock is of: the only one without a source.
fn package(text: &str) -> Option<(&str, &str)> {
    let mut own = entries(text).filter(|entry| value(entry, "source").is_none());
    let entry = own.next().filter(|_| own.next().is_none())?;
    Some((value(entry, "name")?, value(entry, "version")?))
}

/// Each registry package of a Cargo.lock.
fn packages(text: &str) -> impl Iterator<Item = Option<Pin<'_>>> {
    entries(text).filter_map(|entry| {
        // A path package names no source.
        let source = value(entry, "source")?;
        Some((|| {
            let pin = Pin::package(
                value(entry, "name")?,
                value(entry, "version")?,
                value(entry, "checksum")?,
            );
            pin.filter(|_| source == REGISTRY)
        })())
    })
}

fn matches(path: &Path, want: &[u8; 32]) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(kvm::hash(path)? == *want),
        Ok(_) => Ok(false),
        // Lock files lie beside the vendored sets.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

pub(super) struct Stage<'a> {
    /// The machine's snapshot of sources.
    pub sources: &'a Path,
    /// Trusted main's Git objects.
    pub objects: &'a Path,
    /// The worker's private scratch, which holds the store.
    pub scratch: &'a Path,
    /// This job's private directory, with its bundle.
    pub dir: &'a Path,
    pub curl: &'a str,
}

struct Notes {
    text: [u8; NOTE_BYTES],
    used: usize,
    full: bool,
}

impl Notes {
    fn add(&mut self, line: std::fmt::Arguments<'_>) {
        const MORE: &[u8] = b"td-forge: and more\n";
        if self.full {
            return;
        }
        let room = NOTE_BYTES - MORE.len();
        let rest = self.text.get_mut(self.used..room).unwrap_or_default();
        match format_into(rest, format_args!("td-forge: {line}\n")) {
            Ok(text) => self.used += text.len(),
            Err(_) => {
                self.full = true;
                if let Some(slot) = self.text.get_mut(self.used..self.used + MORE.len()) {
                    slot.copy_from_slice(MORE);
                    self.used += MORE.len();
                }
            }
        }
    }

    fn text(&self) -> &[u8] {
        self.text.get(..self.used).unwrap_or_default()
    }
}

impl Stage<'_> {
    /// Put what `job`'s commit pins and the snapshot lacks into the job's
    /// [`FILES`], with [`NOTES`] beside it. A file that cannot be had, or a
    /// pin that cannot be read, is a note: the check that needs it fails.
    pub(super) fn run(
        &self,
        admission: &impl Reservations,
        job: &Request<'_>,
        relay: &mut Relay<'_>,
    ) -> Result<(), Failure> {
        let mut buf = [0; 4096];
        fs::create_dir(child_path(self.dir, FILES, &mut buf)?)?;
        td_fs::private_dir(child_path(self.scratch, STORE, &mut buf)?)?;
        // While files of the store are in use no slot expires one.
        let store = in_use(self.scratch)?;
        let mut fetch = Fetch {
            stage: self,
            job,
            relay,
            notes: Notes {
                text: [0; NOTE_BYTES],
                used: 0,
                full: false,
            },
            mirror: true,
            silent: 0,
            files: 0,
            bytes: 0,
        };
        // A result check builds nothing.
        if job.prior.is_none() {
            fetch.commit(admission)?;
        }
        if fetch.files > 0 {
            let (files, mib) = (fetch.files, fetch.bytes.div_ceil(1 << 20));
            fetch.notes.add(format_args!(
                "downloaded {files} pinned files, {mib} MiB, that this machine did not hold"
            ));
        }
        let Fetch { notes, relay, .. } = fetch;
        (relay.progress)(notes.text());
        File::create_new(child_path(self.dir, NOTES, &mut buf)?)?.write_all(notes.text())?;
        drop(store);
        expire(self.scratch)?;
        Ok(())
    }

    fn git(&self, args: &[&str]) -> io::Result<Command> {
        let mut cmd = Command::new("git");
        cmd.current_dir(self.dir)
            .env_clear()
            .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["--git-dir=pins.git", "-c", "core.hooksPath=/dev/null"])
            .args(args)
            .stdin(kvm::lease(self.dir)?)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(cmd)
    }

    /// The job's commit in a repository of its own.
    fn unpack(&self, job: &Request<'_>) -> io::Result<bool> {
        let mut buf = [0; 4096];
        let mut format = [0; 48];
        let format = format_into(
            &mut format,
            format_args!("--object-format={}", job.format.name()),
        )
        .map_err(|_| invalid())?;
        if !self
            .git(&["init", "-q", "--bare", "--template=", format])?
            .status()?
            .success()
        {
            return Ok(false);
        }
        let mut info = [0; 4096];
        fs::create_dir_all(child_path(self.dir, "pins.git/objects/info", &mut info)?)?;
        let alternates = child_path(self.dir, "pins.git/objects/info/alternates", &mut buf)?;
        writeln!(
            File::create_new(alternates)?,
            "{}",
            self.objects.to_str().ok_or_else(invalid)?
        )?;
        Ok(self
            .git(&["bundle", "unbundle", "candidate.bundle"])?
            .status()?
            .success())
    }

    /// What Git prints, none if it fails or prints more than `limit`. A
    /// `search` that finds nothing ends with status 1.
    fn output(
        &self,
        admission: &impl Reservations,
        args: &[&str],
        limit: u64,
        search: bool,
    ) -> Result<Option<Vec<u8>>, Failure> {
        let mut child = self.git(args)?.stdout(Stdio::piped()).spawn()?;
        let mut out = Vec::new();
        let mut hash = Sha256::new();
        let mut refused = false;
        let read = child.stdout.take().ok_or_else(invalid).and_then(|pipe| {
            drain(pipe.take(limit + 1), &mut hash, |part| {
                td_alloc::extend_from_slice_in(admission, &mut out, part).map_err(|_| {
                    refused = true;
                    io::Error::from(io::ErrorKind::OutOfMemory)
                })
            })
        });
        // Git ends on the closed pipe when there was more.
        let status = child.wait()?;
        if refused {
            return Err(refs::Error::Allocation.into());
        }
        let done = status.success() || search && status.code() == Some(1);
        Ok((read? <= limit && done).then_some(out))
    }

    /// Whether `found` holds for one of the snapshot's vendored sets.
    fn vendor(&self, mut found: impl FnMut(&Path) -> io::Result<bool>) -> io::Result<bool> {
        if !sandbox::vendor_present(self.sources)? {
            return Ok(false);
        }
        let mut buf = [0; 4096];
        for entry in fs::read_dir(child_path(self.sources, VENDOR, &mut buf)?)? {
            let path = entry?.path();
            let mut dir = [0; 4096];
            if found(child_path(&path, "vendor", &mut dir)?)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the snapshot holds the crates of the lock with this SHA-256,
    /// which td-feed writes first in a complete set's marker. A recipe's
    /// must be in the set of its name.
    fn vendored(&self, lock: &[u8; 32], recipe: Option<&str>) -> io::Result<bool> {
        let complete = |dir: &Path| {
            let mut buf = [0; 4096];
            let mut line = [0; 65];
            let read = File::open(child_path(dir, ".warm-complete", &mut buf)?)
                .and_then(|mut file| file.read_exact(&mut line));
            let digest = std::str::from_utf8(&line)
                .ok()
                .and_then(|text| checks::digest(text.strip_suffix('\n')?).ok());
            Ok(read.is_ok() && digest.as_ref() == Some(lock))
        };
        let Some(name) = recipe else {
            return self.vendor(complete);
        };
        let (mut a, mut b, mut c) = ([0; 4096], [0; 4096], [0; 4096]);
        let sets = child_path(self.sources, VENDOR, &mut a)?;
        complete(child_path(
            child_path(sets, name, &mut b)?,
            "vendor",
            &mut c,
        )?)
    }
}

/// The store of downloads, held against expiry until the lock drops.
fn in_use(scratch: &Path) -> io::Result<td_fs::HeldLock> {
    let store = File::open(child_path(scratch, STORE, &mut [0; 4096])?)?;
    store.lock_shared()?;
    Ok(td_fs::HeldLock::new(store))
}

/// Drop downloads that no check has used for a month, and say whether there
/// was one. Another slot at work leaves them to a later time.
pub(super) fn expire(scratch: &Path) -> io::Result<bool> {
    let mut buf = [0; 4096];
    let dir = child_path(scratch, STORE, &mut buf)?;
    let store = match File::open(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    match store.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(false),
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    let _lock = td_fs::HeldLock::new(store);
    let mut any = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|time| time.elapsed().unwrap_or_default() > KEEP);
        if old {
            landed::remove(&entry.path())?;
            any = true;
        }
    }
    Ok(any)
}

/// What came of asking one server for one file.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Got,
    /// An HTTP error or other bytes: the server is there.
    Wrong,
    Silent,
}

/// The running state of one job's downloads.
struct Fetch<'a, 'b, 'c> {
    stage: &'a Stage<'a>,
    job: &'a Request<'a>,
    relay: &'b mut Relay<'c>,
    notes: Notes,
    mirror: bool,
    silent: u8,
    files: u32,
    bytes: u64,
}

impl Fetch<'_, '_, '_> {
    fn commit(&mut self, admission: &impl Reservations) -> Result<(), Failure> {
        let commit = self.job.result;
        // Only the files that pin something, each as COMMIT:PATH.
        const PINS: &str = "^checksum = |^ +sha256:|^(layer|deb) ";
        let args = [
            "grep", "-z", "-l", "-E", "-e", PINS, commit, "--", TABLE, ROOT, LOCKS,
        ];
        let list = if self.stage.unpack(self.job)? {
            self.stage.output(admission, &args, PATHS, true)?
        } else {
            None
        };
        let Some(list) = list else {
            // The guest judges the bundle.
            self.notes
                .add(format_args!("cannot read what {commit} pins"));
            return Ok(());
        };
        // A recipe's set needs the package's own archive, a source pin.
        for sets in [false, true] {
            for object in list.split(|b| *b == 0).filter(|object| !object.is_empty()) {
                let Ok(object) = std::str::from_utf8(object) else {
                    if !sets {
                        self.notes.add(format_args!(
                            "cannot read a Cargo.lock: its path is no text"
                        ));
                    }
                    continue;
                };
                let (_, path) = object.split_once(':').ok_or_else(invalid)?;
                if recipe(path).is_some() == sets {
                    self.list(admission, object, path)?;
                }
            }
        }
        Ok(())
    }

    fn list(
        &mut self,
        admission: &impl Reservations,
        object: &str,
        path: &str,
    ) -> Result<(), Failure> {
        let text = self
            .stage
            .output(admission, &["cat-file", "blob", object], TEXT, false)?;
        let Some(text) = text.as_deref().and_then(|t| std::str::from_utf8(t).ok()) else {
            self.notes.add(format_args!("cannot read {path}"));
            return Ok(());
        };
        let stage = self.stage;
        let mut unread = 0u32;
        let mut each = |pin: Option<Pin<'_>>| match pin {
            Some(pin) => self.pin(&pin),
            None => {
                unread += 1;
                Ok(())
            }
        };
        match path {
            TABLE => table(text).try_for_each(&mut each)?,
            ROOT => rows(text).try_for_each(&mut each)?,
            _ => {
                let digest = Sha256::digest(text.as_bytes());
                if !stage.vendored(&digest, recipe(path))? {
                    packages(text).try_for_each(&mut each)?;
                    if let Some(name) = recipe(path) {
                        if unread > 0 || !self.set(name, text, digest)? {
                            self.notes.add(format_args!(
                                "the crates of {path} are not complete: {name} does not build"
                            ));
                        }
                    }
                }
            }
        }
        if unread > 0 {
            self.notes
                .add(format_args!("cannot read {unread} pins of {path}"));
        }
        Ok(())
    }

    /// Lay out a recipe's vendored set as td-feed leaves one, which then
    /// finds it done: the guest's may be older than the lock and has no
    /// registry. Whether every file of it is there.
    fn set(&self, name: &str, text: &str, digest: [u8; 32]) -> Result<bool, Failure> {
        let stage = self.stage;
        let Some((krate, version)) = package(text) else {
            return Ok(false);
        };
        // Of the same plain words as any crate.
        let Some(own) = Pin::crate_named(krate, version, digest) else {
            return Ok(false);
        };
        let (mut a, mut b, mut c, mut d) = ([0; 4096], [0; 4096], [0; 4096], [0; 4096]);
        let files = child_path(stage.dir, FILES, &mut a)?;
        let mut file = [0; 256];
        let file = own.file(&mut file)?;
        // Verified on its way there.
        let archive = child_path(files, file, &mut b)?;
        if !archive.try_exists()? {
            return Ok(false);
        }
        let crates = child_path(files, CRATES, &mut c)?;
        let mut count = 0u32;
        for pin in packages(text).flatten() {
            let mut name = [0; 256];
            if !matches(
                child_path(crates, pin.file(&mut name)?, &mut d)?,
                &pin.sha256,
            )? {
                return Ok(false);
            }
            count += 1;
        }
        let mut path = [0; 4096];
        let set = format_into(
            &mut path,
            format_args!("{}/{VENDOR}/{name}", files.to_str().ok_or_else(invalid)?),
        )
        .map_err(|_| invalid())?;
        let set = Path::new(set);
        let vendor = child_path(set, "vendor", &mut d)?;
        fs::create_dir_all(vendor)?;
        for pin in packages(text).flatten() {
            let mut name = [0; 256];
            let name = pin.file(&mut name)?;
            let (mut from, mut to) = ([0; 4096], [0; 4096]);
            fs::copy(
                child_path(crates, name, &mut from)?,
                child_path(vendor, name, &mut to)?,
            )?;
        }
        let mut buf = [0; 4096];
        let work = child_path(set, "work", &mut buf)?;
        fs::create_dir(work)?;
        fs::copy(archive, child_path(work, file, &mut [0; 4096])?)?;
        let mut buf = [0; 4096];
        let src = child_path(set, "src", &mut buf)?;
        let mut buf = [0; 4096];
        let src = child_path(src, file.strip_suffix(CRATE).ok_or_else(invalid)?, &mut buf)?;
        fs::create_dir_all(src)?;
        fs::write(child_path(src, "Cargo.lock", &mut [0; 4096])?, text)?;
        // td-feed asks only that it is there.
        write!(
            File::create_new(child_path(src, "Cargo.toml", &mut [0; 4096])?)?,
            "[package]\nname = \"{krate}\"\nversion = \"{version}\"\n\n[workspace]\n"
        )?;
        write!(
            File::create_new(child_path(vendor, ".warm-complete", &mut [0; 4096])?)?,
            "{}\n{count}\n",
            Id::Sha256(digest)
        )?;
        Ok(true)
    }

    fn pin(&mut self, pin: &Pin<'_>) -> Result<(), Failure> {
        let stage = self.stage;
        let mut name = [0; 256];
        let name = pin.file(&mut name)?;
        let mut dir = [0; 4096];
        let mut dest = [0; 4096];
        let mut buf = [0; 4096];
        let dest = match pin.origin {
            Origin::Url { .. } => {
                let held = child_path(stage.sources, name, &mut buf)?;
                let mut files = [0; 4096];
                let dest = child_path(child_path(stage.dir, FILES, &mut files)?, name, &mut dest)?;
                if matches(held, &pin.sha256)? {
                    // A recipe's set can need it.
                    if name.ends_with(CRATE) {
                        fs::copy(held, dest)?;
                    }
                    return Ok(());
                }
                dest
            }
            Origin::Crate { .. } => {
                let files = child_path(stage.dir, FILES, &mut buf)?;
                let crates = child_path(files, CRATES, &mut dir)?;
                td_fs::private_dir(crates)?;
                let dest = child_path(crates, name, &mut dest)?;
                // Locks share most of their crates.
                if matches(dest, &pin.sha256)?
                    || stage.vendor(|set| {
                        let mut buf = [0; 4096];
                        let file = child_path(set, name, &mut buf)?;
                        let held = matches(file, &pin.sha256)?;
                        if held {
                            fs::copy(file, dest)?;
                        }
                        Ok(held)
                    })?
                {
                    return Ok(());
                }
                dest
            }
        };
        let store = child_path(stage.scratch, STORE, &mut buf)?;
        let mut hex = [0; 64];
        let hex = format_into(&mut hex, format_args!("{}", Id::Sha256(pin.sha256)))
            .map_err(|_| invalid())?;
        let mut stored = [0; 4096];
        let stored = child_path(store, hex, &mut stored)?;
        if !matches(stored, &pin.sha256)? && !self.download(pin, name, hex, stored)? {
            return Ok(());
        }
        File::open(stored)?.set_modified(std::time::SystemTime::now())?;
        fs::copy(stored, dest)?;
        Ok(())
    }

    /// Get the file into the store, or say why not.
    fn download(
        &mut self,
        pin: &Pin<'_>,
        name: &str,
        hex: &str,
        stored: &Path,
    ) -> Result<bool, Failure> {
        let mut buf = [0; 4096];
        let part = child_path(self.stage.dir, "pinned-part", &mut buf)?;
        let mut url = [0; URL];
        let origin = pin.address(&mut url)?;
        let mut why = Why::default();
        let mut got = false;
        if self.mirror && matches!(pin.origin, Origin::Url { .. }) {
            let mut url = [0; URL];
            let url =
                format_into(&mut url, format_args!("{MIRROR}/{hex}")).map_err(|_| invalid())?;
            let answer = self.ask(url, part, &pin.sha256, &mut why)?;
            got = answer == Answer::Got;
            self.mirror = answer != Answer::Silent;
        }
        if !got && self.silent >= SILENT {
            self.notes.add(format_args!(
                "did not try to get {name} (sha256 {hex}) from {origin}: too many downloads got no answer"
            ));
            return Ok(false);
        }
        if !got {
            let answer = self.ask(origin, part, &pin.sha256, &mut why)?;
            if answer != Answer::Got {
                self.silent += u8::from(answer == Answer::Silent);
                let why = why.text();
                self.notes.add(format_args!(
                    "cannot get {name} (sha256 {hex}) from {origin}: {why}"
                ));
                return Ok(false);
            }
        }
        self.bytes += part.metadata()?.len();
        self.files += 1;
        fs::rename(part, stored)?;
        Ok(true)
    }

    /// Get `part` with the bytes `want`; without them there is no `part`.
    fn ask(
        &mut self,
        url: &str,
        part: &Path,
        want: &[u8; 32],
        why: &mut Why,
    ) -> Result<Answer, Failure> {
        let mut header = [0; TOKEN];
        let mut answer = Answer::Got;
        let mut token = None;
        if let Some(repository) = repository(url) {
            let mut url = [0; URL];
            let url = format_into(&mut url, format_args!("{HUB_TOKEN}{repository}:pull"))
                .map_err(|_| invalid())?;
            answer = self.transfer(url, None, part, TOKEN as u64, why)?;
            if answer == Answer::Got {
                token = bearer(&fs::read(part)?, &mut header);
                if token.is_none() {
                    why.set("the registry gave no token");
                    answer = Answer::Wrong;
                }
            }
        }
        if answer == Answer::Got {
            answer = self.transfer(url, token, part, FILE, why)?;
        }
        if answer == Answer::Got && !matches(part, want)? {
            why.set("it has another SHA-256");
            answer = Answer::Wrong;
        }
        if answer != Answer::Got {
            tool::gone(fs::remove_file(part))?;
        }
        Ok(answer)
    }

    fn transfer(
        &mut self,
        url: &str,
        header: Option<&str>,
        part: &Path,
        limit: u64,
        why: &mut Why,
    ) -> Result<Answer, Failure> {
        tool::gone(fs::remove_file(part))?;
        let mut child = Command::new(self.stage.curl)
            .current_dir(self.stage.dir)
            .env_clear()
            .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
            // Only options td-curl has too: it is a td worker's curl.
            .args(["-f", "-s", "-S", "-L", "--proto", "=https"])
            .args(["--connect-timeout", CONNECT, "-m", TRANSFER])
            .args(header.into_iter().flat_map(|header| ["-H", header]))
            .arg("-o")
            .args([part, Path::new(url)])
            .stdin(kvm::lease(self.stage.dir)?)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let large = || part.metadata().is_ok_and(|meta| meta.len() > limit);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            let ended = (self.relay.ended)();
            if ended || large() {
                kvm::stop(&mut child)?;
                if ended {
                    return Err(Failure::CheckEnded(self.job.id));
                }
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if large() {
            why.set("it is too large");
            return Ok(Answer::Wrong);
        }
        match status.code() {
            Some(0) => return Ok(Answer::Got),
            // This machine's fault, and no word on the commit.
            Some(UNWRITTEN) => return Err(io::Error::other("cannot write a download").into()),
            _ => why.read(child.stderr.take()),
        }
        Ok(match status.code() {
            Some(REFUSED) => Answer::Wrong,
            _ => Answer::Silent,
        })
    }
}

/// The repository of a blob on Docker Hub, which gives one only with a
/// token, and that to anyone.
fn repository(url: &str) -> Option<&str> {
    let (name, _) = url.strip_prefix(HUB)?.split_once("/blobs/")?;
    // As long as Docker lets one be, so its token's URL fits.
    let plain = (1..=255).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
    plain.then_some(name)
}

/// The header for the token in the registry's JSON.
fn bearer<'a>(json: &[u8], header: &'a mut [u8]) -> Option<&'a str> {
    let (_, rest) = std::str::from_utf8(json).ok()?.split_once("\"token\"")?;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let (token, _) = rest.strip_prefix('"')?.split_once('"')?;
    let plain = !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b));
    if !plain {
        return None;
    }
    let header = format_into(header, format_args!("Authorization: Bearer {token}")).ok()?;
    Some(header)
}

/// Why a file was not had.
struct Why {
    text: [u8; 256],
    used: usize,
}

impl Default for Why {
    fn default() -> Self {
        Self {
            text: [0; 256],
            used: 0,
        }
    }
}

impl Why {
    fn set(&mut self, text: &str) {
        self.used = text.len().min(self.text.len());
        for (to, from) in self.text.iter_mut().zip(text.bytes()) {
            *to = from;
        }
    }

    /// The first line of what a program that ended says.
    fn read(&mut self, output: Option<std::process::ChildStderr>) {
        self.used = output.map_or(0, |mut out| out.read(&mut self.text).unwrap_or(0));
        let said = self.text.get_mut(..self.used).unwrap_or_default();
        self.used = said.iter().position(|b| *b == b'\n').unwrap_or(self.used);
        for byte in said {
            if !matches!(byte, b' '..=b'~') {
                *byte = b'?';
            }
        }
    }

    fn text(&self) -> &str {
        match std::str::from_utf8(self.text.get(..self.used).unwrap_or_default()) {
            Ok("") | Err(_) => "the download program failed",
            Ok(text) => text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn source(file: &str, sha256: &str) -> String {
        format!(
            "    PinDef {{\n        key: \"k\",\n        aliases: &[],\n        \
             // url: \"https://old.test/x\"\n        \
             url:\n            \"https://up.test/{file}\",\n        \
             sha256: \"{sha256}\",\n        file: \"{file}\",\n        version: \"1\",\n    }},\n"
        )
    }

    fn sources(entries: &str) -> String {
        format!(
            "struct PinDef {{\n    url: &'static str,\n    sha256: &'static str,\n    \
             file: &'static str,\n}}\n\nconst PINS: &[PinDef] = &[\n{entries}];\n\n\
             #[cfg(test)]\nmod tests {{\n    const X: PinDef = PinDef {{ key: \"no\" }};\n}}\n"
        )
    }

    fn package(name: &str, sha256: &str) -> String {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"1.0.0+a\"\nsource = \"{REGISTRY}\"\n\
             checksum = \"{sha256}\"\ndependencies = [\n \"other\",\n]\n\n"
        )
    }

    fn lock(entries: &str) -> String {
        format!("version = 4\n\n[[package]]\nname = \"own\"\nversion = \"0.1.0\"\n\n{entries}")
    }

    fn hex(bytes: &[u8]) -> String {
        Id::Sha256(Sha256::digest(bytes)).to_string()
    }

    #[test]
    fn every_kind_of_list_yields_its_pins_and_says_which_it_cannot_read() {
        let pin = Pin::url("b.tar.xz", SHA, "https://up.test/b.tar.xz");
        assert!(pin.is_some());
        let text = sources(&(source("b.tar.xz", SHA) + &source("../b", SHA) + &source("c", "0")));
        assert_eq!(table(&text).collect::<Vec<_>>(), [pin, None, None]);
        // Not cut off by tests, and not by a missing field.
        assert_eq!(table(&sources("PinDef {\n key: K,\n},\n")).count(), 1);

        let text = format!(
            "# deb x\nimage debian\nlayer debian-root-layer b.tar.xz {SHA} 9 https://up.test/b.tar.xz\n\
             deb debian-root-x x.deb {SHA} 9 http://up.test/x.deb 1.0\ntree sha256:{SHA}\n"
        );
        assert_eq!(rows(&text).collect::<Vec<_>>(), [pin, None]);

        let text = lock(&(package("one", SHA) + &package("two", SHA).replace("index", "fork")));
        let one = Pin::package("one", "1.0.0+a", SHA);
        assert_eq!(packages(&text).collect::<Vec<_>>(), [one, None]);
        let mut buf = [0; URL];
        let url = one.and_then(|pin| pin.address(&mut buf).map(str::to_owned).ok());
        assert_eq!(
            url.as_deref(),
            Some("https://static.crates.io/crates/one/one-1.0.0+a.crate")
        );
        for name in ["../x", "-x", "", "a/b", "a b"] {
            assert_eq!(Pin::package(name, "1", SHA), None);
        }
        for url in [
            "http://up.test/x",
            "https://up.test/{a,b}",
            "https://up.test/[1-2]",
        ] {
            assert!(Pin::url("x", SHA, url).is_none(), "{url}");
        }
        for file in ["crates", "crate-vendor", ".x", "a/b", "a b", ""] {
            assert!(Pin::url(file, SHA, "https://up.test/x").is_none());
        }
    }

    #[test]
    fn the_notes_end_where_they_are_full() {
        let mut notes = Notes {
            text: [0; NOTE_BYTES],
            used: 0,
            full: false,
        };
        notes.add(format_args!("first"));
        for _ in 0..200 {
            notes.add(format_args!("{SHA}"));
        }
        assert!(notes.text().starts_with(b"td-forge: first\ntd-forge: aaa"));
        assert!(notes.text().ends_with(b"a\ntd-forge: and more\n"));
    }

    /// A commit, the snapshot of an older one, and a `curl` that serves
    /// the files of `web` by name and writes down what it is asked.
    struct Fixture {
        dir: td_fs::TempDir,
        base: String,
        tip: String,
    }

    impl Fixture {
        fn new(files: &[(&str, &str)]) -> io::Result<Self> {
            let dir = td_fs::TempDir::new("forge-pins")?;
            for name in ["work", "sources", "scratch", "web"] {
                td_fs::private_dir(&dir.join(name))?;
            }
            let mut fixture = Self {
                dir,
                base: String::new(),
                tip: String::new(),
            };
            fixture.git(&["init", "-q", "-b", "main"])?;
            fixture.git(&["commit", "-q", "--allow-empty", "-m", "base"])?;
            fixture.base = fixture.git(&["rev-parse", "HEAD"])?;
            fixture.git(&["clone", "-q", "--bare", ".", "../main.git"])?;
            for (name, text) in files {
                let path = fixture.dir.join("work").join(name);
                fs::create_dir_all(path.parent().ok_or_else(invalid)?)?;
                fs::write(path, text)?;
            }
            fixture.git(&["add", "-A"])?;
            fixture.git(&["commit", "-q", "--allow-empty", "-m", "tip"])?;
            fixture.tip = fixture.git(&["rev-parse", "HEAD"])?;
            // A child writes it: a descriptor open for writing here would
            // reach a sibling test's child and fail the run with ETXTBSY.
            let script =
                "#!/bin/sh\nwhile [ $# -gt 1 ]; do\n[ \"$1\" = -o ] && out=$2\n\
                 [ \"$1\" = -H ] && auth=$2\n\
                 case $1 in -*) echo \"$1\" >> \"${0%/*}/web.options\";; esac\nshift\ndone\n\
                 web=${0%/*}/web\necho \"$1\" >> \"$web.log\"\n\
                 case $1 in https://releases.*) echo 'no mirror' >&2; exit 22;; esac\n\
                 [ -e \"$web/full\" ] && exit 23\n\
                 case $1 in https://auth.docker.io/*:library/debian:pull) cp \"$web/token\" \"$out\"; exit;; esac\n\
                 case $1 in https://registry-1.docker.io/*) [ \"$auth\" = 'Authorization: Bearer t.o-k' ] || exit 22;; esac\n\
                 [ -e \"$web/slow\" ] && exec sleep 30\n\
                 [ -e \"$web/${1##*/}\" ] || { echo 'no such host' >&2; exit 6; }\n\
                 cp \"$web/${1##*/}\" \"$out\"\n";
            let written = Command::new("/bin/sh")
                .args([
                    "-c",
                    "printf '%s' \"$2\" > \"$1\" && chmod 700 \"$1\"",
                    "sh",
                ])
                .arg(fixture.dir.join("curl"))
                .arg(script)
                .status()?;
            assert!(written.success());
            Ok(fixture)
        }

        fn git(&self, args: &[&str]) -> io::Result<String> {
            let out = Command::new("git")
                .current_dir(self.dir.join("work"))
                .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()?;
            assert!(out.status.success(), "{args:?} {out:?}");
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        }

        fn run(&self) -> io::Result<(Vec<String>, String, String)> {
            self.job(false).map_err(|e| match e {
                Failure::Io(e) => e,
                _ => invalid(),
            })
        }

        /// One job. Its files by name, its notes and what curl was asked.
        fn job(&self, ended: bool) -> Result<(Vec<String>, String, String), Failure> {
            let _ = fs::remove_file(self.dir.join("web.log"));
            let job = td_fs::TempDir::new_in(&self.dir.join("scratch"), "job")?;
            let bundle = job.join("candidate.bundle");
            let bundle = bundle.to_str().ok_or_else(invalid)?;
            let range = format!("{}..HEAD", self.base);
            self.git(&["bundle", "create", "-q", bundle, &range])?;
            let (base, tip) = (&self.base, &self.tip);
            let line = format!(
                "{SHA} full {SHA} refs/heads/work/x 1:{tip} {base} {tip} {base} {tip} {tip} split {SHA} {SHA} 1 0 -"
            );
            let curl = self.dir.join("curl");
            let stage = Stage {
                sources: &self.dir.join("sources"),
                objects: &self.dir.join("main.git/objects"),
                scratch: &self.dir.join("scratch"),
                dir: job.path(),
                curl: curl.to_str().ok_or_else(invalid)?,
            };
            let mut live = Vec::new();
            let result = stage.run(
                &td_alloc::Alloc::UNLIMITED,
                &Request::parse(&line)?,
                &mut Relay {
                    progress: &mut |bytes| live.extend_from_slice(bytes),
                    ended: &mut || ended,
                    contradicted: 0,
                },
            );
            let td_curl = concat!(env!("CARGO_MANIFEST_DIR"), "/../net/src/td_curl.rs");
            let td_curl = fs::read_to_string(td_curl)?;
            // td-curl, a td worker's curl, refuses an option it does not list.
            let options = fs::read_to_string(self.dir.join("web.options")).unwrap_or_default();
            for option in options.lines() {
                let long = format!("      {option} ");
                let short = format!("\n  {option}, --");
                assert!(
                    td_curl.contains(&long) || td_curl.contains(&short),
                    "td-curl has no {option}"
                );
            }
            result?;
            let notes = fs::read(job.join(NOTES))?;
            let _ = fs::remove_dir_all(self.dir.join("kept"));
            assert_eq!(live, notes);
            let mut files = Vec::new();
            for (dir, prefix) in [(FILES, ""), ("pinned/crates", "crates/")] {
                for entry in fs::read_dir(job.join(dir)).into_iter().flatten() {
                    let entry = entry?;
                    if entry.metadata()?.is_file() {
                        let text = fs::read_to_string(entry.path())?;
                        files.push(format!(
                            "{prefix}{}={text}",
                            entry.file_name().to_string_lossy()
                        ));
                    }
                }
            }
            files.sort();
            fs::rename(job.join(FILES), self.dir.join("kept"))?;
            let asked = fs::read_to_string(self.dir.join("web.log")).unwrap_or_default();
            Ok((files, String::from_utf8_lossy(&notes).into_owned(), asked))
        }
    }

    #[test]
    #[ignore = "requires host Git"]
    fn a_job_gets_the_files_its_commit_pins_and_the_snapshot_lacks() -> io::Result<()> {
        let held = lock(&package("held", SHA));
        let moved = lock(&(package("new", &hex(b"new crate")) + &package("old", &hex(b"old"))));
        let table = ["same", "moved", "added", "gone", "wrong"]
            .map(|name| source(name, &hex(name.as_bytes())))
            .concat();
        let root = format!(
            "layer debian-root-layer layer {} 5 https://up.test/layer\n",
            hex(b"layer")
        );
        let f = Fixture::new(&[
            (TABLE, &sources(&table)),
            (ROOT, &root),
            ("held/Cargo.lock", &held),
            ("moved/Cargo.lock", &moved),
            ("again/Cargo.lock", &moved),
            ("plain/Cargo.lock", &lock("")),
        ])?;
        let sources = f.dir.join("sources");
        let vendor = sources.join("crate-vendor/set/vendor");
        fs::create_dir_all(&vendor)?;
        fs::write(
            vendor.join(".warm-complete"),
            hex(held.as_bytes()) + "\n1\n",
        )?;
        fs::write(vendor.join("old-1.0.0+a.crate"), "old")?;
        fs::write(sources.join("crate-vendor/.set.feed-lock"), "")?;
        // The snapshot has other bytes under the moved pin's name.
        for (name, text) in [("same", "same"), ("moved", "before")] {
            fs::write(sources.join(name), text)?;
        }
        for (name, text) in [
            ("moved", "moved"),
            ("added", "added"),
            ("layer", "layer"),
            ("wrong", "bytes"),
            ("new-1.0.0+a.crate", "new crate"),
        ] {
            fs::write(f.dir.join("web").join(name), text)?;
        }
        let want = [
            "added=added",
            "crates/new-1.0.0+a.crate=new crate",
            "crates/old-1.0.0+a.crate=old",
            "layer=layer",
            "moved=moved",
        ];
        let (files, notes, asked) = f.run()?;
        assert_eq!(files, want, "{notes}");
        let missing = |name: &str, why: &str| {
            let sha = hex(name.as_bytes());
            format!(
                "td-forge: cannot get {name} (sha256 {sha}) from https://up.test/{name}: {why}\n"
            )
        };
        let missing = missing("gone", "no such host") + &missing("wrong", "it has another SHA-256");
        assert_eq!(
            notes,
            missing.clone()
                + "td-forge: downloaded 4 pinned files, 1 MiB, that this machine did not hold\n"
        );
        // The mirror by digest first, and nothing the snapshot holds.
        let mirrored = format!("{MIRROR}/{}\nhttps://up.test/added\n", hex(b"added"));
        assert!(asked.contains(&mirrored), "{asked}");
        assert!(!asked.contains("same") && !asked.contains("held") && !asked.contains("old"));

        // The store serves the next job; a damaged file is fetched again.
        let stored = f.dir.join("scratch").join(STORE).join(hex(b"added"));
        fs::write(&stored, "damaged")?;
        let (files, notes, asked) = f.run()?;
        assert_eq!(files, want, "{notes}");
        assert!(notes.contains("downloaded 1 pinned files"), "{notes}");
        assert!(asked.contains("/added") && !asked.contains("/layer"));

        // A month unused.
        let old = f.dir.join("scratch").join(STORE).join("0");
        File::create(&old)?.set_modified(std::time::SystemTime::now() - KEEP * 2)?;
        f.run()?;
        assert!(!old.exists() && stored.exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires host Git"]
    fn a_moved_lock_of_a_recipe_gets_a_whole_vendored_set() -> io::Result<()> {
        let tool = "[[package]]\nname = \"tool-cli\"\nversion = \"2.0.0\"\n\n";
        let own = |name: &str, sha: &str| {
            format!(
                "version = 4\n\n{}{tool}",
                package(name, &hex(sha.as_bytes()))
            )
        };
        let good = own("dep", "dep");
        let f = Fixture::new(&[
            (
                TABLE,
                &sources(&source("tool-cli-2.0.0.crate", &hex(b"tool"))),
            ),
            ("recipes/locks/tool/Cargo.lock", &good),
            ("recipes/locks/short/Cargo.lock", &own("lost", "lost")),
            ("elsewhere/tool/Cargo.lock", &own("dep", "dep")),
        ])?;
        for (name, text) in [
            ("tool-cli-2.0.0.crate", "tool"),
            ("dep-1.0.0+a.crate", "dep"),
        ] {
            fs::write(f.dir.join("web").join(name), text)?;
        }
        let (_, notes, _) = f.run()?;
        let set = f.dir.join("kept/crate-vendor");
        let read = |name: &str| fs::read_to_string(set.join("tool").join(name));
        assert_eq!(read("vendor/dep-1.0.0+a.crate")?, "dep");
        assert_eq!(
            read("vendor/.warm-complete")?,
            hex(good.as_bytes()) + "\n1\n"
        );
        assert_eq!(read("work/tool-cli-2.0.0.crate")?, "tool");
        assert_eq!(read("src/tool-cli-2.0.0/Cargo.lock")?, good);
        assert!(read("src/tool-cli-2.0.0/Cargo.toml")?.contains("[workspace]"));
        // A set with a hole would hide the reason behind a refusal.
        assert_eq!(fs::read_dir(&set)?.count(), 1);
        assert!(
            notes.contains("the crates of recipes/locks/short/Cargo.lock are not complete"),
            "{notes}"
        );

        // The snapshot's older archive is not the one the branch pins, and
        // another recipe's set of this lock is not this one's.
        fs::remove_file(f.dir.join("web/tool-cli-2.0.0.crate"))?;
        fs::remove_dir_all(f.dir.join("scratch/pinned"))?;
        fs::write(f.dir.join("sources/tool-cli-2.0.0.crate"), "stale")?;
        let other = f.dir.join("sources/crate-vendor/other/vendor");
        fs::create_dir_all(&other)?;
        fs::write(other.join(".warm-complete"), hex(good.as_bytes()) + "\n1\n")?;
        let (_, notes, _) = f.run()?;
        assert!(!set.exists());
        assert!(
            notes.contains("the crates of recipes/locks/tool/Cargo.lock are not complete"),
            "{notes}"
        );
        // Held as pinned, it serves.
        fs::write(f.dir.join("sources/tool-cli-2.0.0.crate"), "tool")?;
        f.run()?;
        assert_eq!(read("work/tool-cli-2.0.0.crate")?, "tool");

        assert_eq!(super::package(&good), Some(("tool-cli", "2.0.0")));
        assert_eq!(super::package(&(good + tool)), None);
        for path in [
            "recipes/locks/Cargo.lock",
            "recipes/locks/a/b/Cargo.lock",
            "Cargo.lock",
        ] {
            assert_eq!(recipe(path), None);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires host Git"]
    fn a_layer_on_docker_hub_is_asked_for_with_its_token() -> io::Result<()> {
        let hex = hex(b"layer");
        let url = format!("{HUB}library/debian/blobs/sha256:{hex}");
        let row = format!("layer debian-root-layer layer.tar.gz {hex} 5 {url}\n");
        let f = Fixture::new(&[(ROOT, &row)])?;
        let web = f.dir.join("web");
        fs::write(web.join(format!("sha256:{hex}")), "layer")?;
        fs::write(
            web.join("token"),
            "{\"token\": \"t.o-k\",\"expires_in\":300}",
        )?;
        let (files, notes, _) = f.run()?;
        assert_eq!(files, ["layer.tar.gz=layer"], "{notes}");

        fs::remove_dir_all(f.dir.join("scratch/pinned"))?;
        for (token, why) in [
            ("{}".to_owned(), "the registry gave no token"),
            ("x".repeat(TOKEN + 1), "it is too large"),
        ] {
            fs::write(web.join("token"), token)?;
            let (files, notes, _) = f.run()?;
            assert!(files.is_empty() && notes.contains(why), "{notes}");
        }
        for url in [
            "https://up.test/v2/a/blobs/b",
            "https://registry-1.docker.io/v2/a&b/blobs/c",
        ] {
            assert_eq!(repository(url), None);
        }
        assert_eq!(bearer(b"{\"token\":\"a\\nb\"}", &mut [0; 64]), None);
        let name = "a".repeat(256);
        assert_eq!(repository(&format!("{HUB}{name}/blobs/b")), None);
        Ok(())
    }

    #[test]
    #[ignore = "requires host Git"]
    fn a_full_disk_is_the_machines_fault_and_a_used_store_is_not_expired() -> io::Result<()> {
        let f = Fixture::new(&[(TABLE, &sources(&source("a", &hex(b"a"))))])?;
        fs::write(f.dir.join("web/a"), "a")?;
        fs::write(f.dir.join("web/full"), "")?;
        assert!(f.run().is_err());
        fs::remove_file(f.dir.join("web/full"))?;

        let store = f.dir.join("scratch").join(STORE);
        let old = store.join("0");
        File::create(&old)?.set_modified(std::time::SystemTime::now() - KEEP * 2)?;
        let other = File::open(&store)?;
        other.lock_shared()?;
        let other = td_fs::HeldLock::new(other);
        f.run()?;
        assert!(old.exists());
        drop(other);
        f.run()?;
        assert!(!old.exists() && store.join(hex(b"a")).exists());
        Ok(())
    }

    #[test]
    fn a_child_forked_meanwhile_does_not_keep_the_store_in_use() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-pinned")?;
        assert!(!expire(dir.path())?);
        fs::create_dir(dir.join(STORE))?;
        let old = dir.join(STORE).join("0");
        File::create(&old)?.set_modified(std::time::SystemTime::now() - KEEP * 2)?;
        let store = in_use(dir.path())?;
        // What a child has until it runs its program.
        let _copy = store.try_clone()?;
        assert!(!expire(dir.path())? && old.exists());
        drop(store);
        assert!(expire(dir.path())? && !old.exists());
        assert!(!expire(dir.path())?);
        // A stray directory is no reason to stop.
        fs::create_dir(&old)?;
        File::open(&old)?.set_modified(std::time::SystemTime::now() - KEEP * 2)?;
        assert!(expire(dir.path())? && !old.exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires host Git"]
    fn a_dead_network_or_an_ended_job_does_not_hold_the_machine() -> io::Result<()> {
        let names: Vec<_> = (0..9).map(|n| format!("f{n}")).collect();
        let table: String = names.iter().map(|name| source(name, SHA)).collect();
        let f = Fixture::new(&[(TABLE, &sources(&table))])?;
        let (files, notes, asked) = f.run()?;
        assert!(files.is_empty());
        assert_eq!(
            asked.matches("https://up.test/").count(),
            usize::from(SILENT)
        );
        assert_eq!(notes.matches("cannot get f").count(), usize::from(SILENT));
        assert_eq!(notes.matches("did not try to get f").count(), 4);

        fs::write(f.dir.join("web/slow"), "")?;
        let start = std::time::Instant::now();
        assert!(matches!(f.job(true), Err(Failure::CheckEnded(_))));
        assert!(start.elapsed() < Duration::from_secs(20));
        Ok(())
    }

    #[test]
    #[ignore = "requires host Git"]
    fn a_commit_that_pins_nothing_or_cannot_be_read_goes_on() -> io::Result<()> {
        let mut f = Fixture::new(&[("README", "sha256: \"x\"\n")])?;
        let (files, notes, _) = f.run()?;
        assert!(files.is_empty() && notes.is_empty(), "{notes}");
        // A lock under a path that is no text, and one that only ends so.
        let odd = std::ffi::OsStr::from_bytes(b"\xff");
        let work = f.dir.join("work");
        fs::create_dir(work.join(odd))?;
        fs::write(work.join(odd).join("Cargo.lock"), lock(&package("a", SHA)))?;
        fs::write(work.join("old-Cargo.lock"), lock(&package("b", SHA)))?;
        f.git(&["add", "-A"])?;
        f.git(&["commit", "-q", "-m", "odd"])?;
        f.tip = f.git(&["rev-parse", "HEAD"])?;
        let (_, notes, _) = f.run()?;
        assert_eq!(
            notes,
            "td-forge: cannot read a Cargo.lock: its path is no text\n"
        );
        f.tip = "b".repeat(40);
        let (files, notes, _) = f.run()?;
        assert!(files.is_empty());
        assert_eq!(
            notes,
            format!("td-forge: cannot read what {} pins\n", f.tip)
        );
        Ok(())
    }
}
