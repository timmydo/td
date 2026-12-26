//! Private td-db export plus the objects selected by that export.
mod pull;
use crate::Result;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use td_alloc::{format_into, push_in, Alloc};

pub(super) const USAGE: &str = "\
td-infra backup --apply DB RUN OBJECTS VAULT [--every SECONDS] [--prune [--daily COUNT] [--weekly COUNT]]
td-infra backup --apply DB ssh:ALIAS STORE VAULT [--every SECONDS] [--prune [--daily COUNT] [--weekly COUNT]]
td-infra backup verify DB COPY
td-infra backup restore --apply DB COPY NEW SIZE";

const BAD: &str = "invalid backup arguments, see td-infra/BACKUP.md";
const IO: &str = "cannot access private backup storage";
const INVALID: &str = "invalid backup or unexpected inventory";
const FAILED: &str = "td-db-server failed, check backup and source";
const PUBLICATION: &str = "publication uncertain, inspect vault before retry";
const AHEAD: &str = "the newest copy is dated later than this clock, see td-infra/BACKUP.md";
const MAX: usize = 4096;
const STAGE: &str = ".td-infra-export";
const RETIRED: &str = ".td-infra-retired";

fn join<'b>(root: &str, leaf: &str, buf: &'b mut [u8]) -> Result<&'b str> {
    format_into(buf, format_args!("{root}/{leaf}")).map_err(|_| BAD)
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}

fn absolute(path: &str) -> bool {
    path.starts_with('/')
        && !path
            .split('/')
            .skip(1)
            .any(|s| matches!(s, "" | "." | ".."))
}

fn positive(value: &str) -> Result<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|_| !value.starts_with(['+', '0']))
        .ok_or(BAD)
}

fn private(path: &str) -> Result<()> {
    td_fs::check_private_dir(Path::new(path)).map_err(|_| IO)
}

fn root(path: &str) -> Result<td_fs::HeldLock> {
    private(path)?;
    let dir = File::open(path).map_err(|_| IO)?;
    let uid = dir.metadata().map_err(|_| IO)?.uid();
    td_fs::check_server_ancestors(Path::new(path), uid).map_err(|_| IO)?;
    dir.try_lock()
        .map_err(|_| "backup vault busy or lock unavailable")?;
    Ok(td_fs::HeldLock::new(dir))
}

fn private_file(meta: &fs::Metadata) -> Result<()> {
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return Err(INVALID);
    }
    Ok(())
}

// Include the three separators, a SHA-256 basename and the Linux path terminator.
fn object_path_fits(vault: &str, name: &str, objects: &str) -> Result<()> {
    let remaining = 4096usize
        .checked_sub(3 + 64 + 1)
        .and_then(|n| n.checked_sub(vault.len()))
        .and_then(|n| n.checked_sub(name.len()))
        .and_then(|n| n.checked_sub(objects.len()));
    remaining
        .map(|_| ())
        .ok_or("published object path too long")
}

/// td-db-server, whose every process holds the vault's lock as its input: one
/// that outlives a killed run still keeps the next run out.
struct Database<'a>(&'a str, File);

impl Database<'_> {
    fn report<'b>(&self, args: &[&str], buf: &'b mut [u8]) -> Result<&'b str> {
        let mut child = Command::new(self.0)
            .env_clear()
            .args(args)
            .stdin(self.1.try_clone().map_err(|_| IO)?)
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| "cannot start td-db-server")?;
        let read = child
            .stdout
            .take()
            .and_then(|mut pipe| io::copy(&mut pipe, &mut &mut *buf).ok());
        if read.is_none() {
            let _ = child.kill();
        }
        if !child.wait().map_err(|_| FAILED)?.success() {
            return Err(FAILED);
        }
        let n = read.ok_or(FAILED)? as usize;
        std::str::from_utf8(buf.get(..n).ok_or(FAILED)?)
            .ok()
            .and_then(|s| s.strip_suffix('\n'))
            .and_then(|s| {
                // Import lists the verified trees before its receipt.
                if args.first() == Some(&"import") {
                    s.rsplit('\n').next()
                } else {
                    (!s.contains('\n')).then_some(s)
                }
            })
            .ok_or(FAILED)
    }

    fn metadata(&self, input: &str, store: &str) -> Result<Receipt> {
        // verify-export opens its input directly. Refuse a FIFO before open.
        private_file(&fs::symlink_metadata(input).map_err(|_| IO)?)?;
        let mut buf = [0; 1024];
        let line = self.report(&["verify-export", "--in", input], &mut buf)?;
        let (source, info) = line
            .strip_prefix("export of store ")
            .and_then(|s| s.split_once(" at commit "))
            .ok_or(INVALID)?;
        if store != source {
            return Err("export and object store differ");
        }
        let (commit, rest) = info.split_once(" version ").ok_or(INVALID)?;
        let (_, digest) = rest.rsplit_once(", sha256 ").ok_or(INVALID)?;
        Ok(Receipt {
            commit: commit.parse().map_err(|_| INVALID)?,
            digest: digest_bytes(digest)?,
        })
    }
}

fn digest_bytes(digest: &str) -> Result<[u8; 64]> {
    if !hex(digest, 64) {
        return Err(INVALID);
    }
    digest.as_bytes().try_into().map_err(|_| INVALID)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Receipt {
    commit: u64,
    digest: [u8; 64],
}

#[derive(Clone, Copy)]
struct CopyId {
    ms: u64,
    digest: [u8; 64],
}

impl CopyId {
    fn parse(name: &str) -> Result<(&str, Self)> {
        let tail = name.strip_prefix("td-forge-").ok_or(INVALID)?;
        let (store, rest) = tail
            .split_once('-')
            .filter(|(id, _)| hex(id, 32))
            .ok_or(INVALID)?;
        let (ms, digest) = rest.split_once('-').ok_or(INVALID)?;
        Ok((
            store,
            Self {
                ms: positive(ms)?,
                digest: digest_bytes(digest)?,
            },
        ))
    }

    fn name<'b>(&self, store: &str, buf: &'b mut [u8]) -> Result<&'b str> {
        let digest = std::str::from_utf8(&self.digest).map_err(|_| INVALID)?;
        format_into(buf, format_args!("td-forge-{store}-{}-{digest}", self.ms)).map_err(|_| INVALID)
    }

    fn emit(
        &self,
        store: &str,
        status: &str,
        pruned: usize,
        transfer: Option<pull::Transfer>,
        out: &mut impl Write,
    ) -> Result<()> {
        let mut buf = [0; 160];
        let name = self.name(store, &mut buf)?;
        let mut fields = [0; 128];
        let traffic = match transfer {
            Some(pull::Transfer { received, reused }) => format_into(
                &mut fields,
                format_args!(
                    r#","object_bytes_received":{received},"object_bytes_reused":{reused}"#
                ),
            )
            .map_err(|_| INVALID)?,
            None => "",
        };
        writeln!(
            out,
            r#"{{"type":"backup","status":"{status}","copy":"{name}","pruned":{pruned}{traffic}}}"#
        )
        .map_err(|_| "output failed")
    }
}

fn inventory(dir: &str, store: &str, items: &mut Vec<CopyId>) -> Result<()> {
    let admission = Alloc::UNLIMITED;
    for entry in fs::read_dir(dir).map_err(|_| IO)? {
        let entry = entry.map_err(|_| IO)?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|s| s.starts_with("td-forge-")) else {
            continue;
        };
        let (source, id) = CopyId::parse(name)?;
        if source != store || !entry.file_type().map_err(|_| IO)?.is_dir() {
            return Err(INVALID);
        }
        if items.len() == MAX {
            return Err("backup inventory full");
        }
        push_in(&admission, items, id).map_err(|_| "inventory storage refused")?;
    }
    items.sort_unstable_by_key(|id| id.ms);
    Ok(())
}

// td-db deliberately ignores extra files. A retention policy must not delete them.
fn files(dir: &str, objects: &str, count: u64) -> Result<()> {
    let contents = fs::read_dir(dir).map_err(|_| IO)?;
    let mut n = 0;
    for entry in contents {
        let entry = entry.map_err(|_| IO)?;
        if entry.file_name() == "metadata.export" {
            private_file(&entry.metadata().map_err(|_| IO)?)?;
        } else if entry.file_name() != objects {
            return Err(INVALID);
        }
        n += 1;
    }
    if n != 2 {
        return Err(INVALID);
    }
    let mut buf = [0; 4096];
    let directory = join(dir, objects, &mut buf)?;
    let mut left = count;
    for entry in fs::read_dir(directory).map_err(|_| IO)? {
        let entry = entry.map_err(|_| IO)?;
        private_file(&entry.metadata().map_err(|_| IO)?)?;
        if !entry.file_name().to_str().is_some_and(|s| hex(s, 64)) {
            return Err(INVALID);
        }
        left = left.checked_sub(1).ok_or(INVALID)?;
    }
    if left != 0 {
        return Err(INVALID);
    }
    Ok(())
}

enum Source<'a> {
    Local { run: &'a str, objects: &'a str },
    Remote(&'a str),
}

fn source<'a>(run: &'a str, objects: &'a str, path: &str) -> Result<(&'a str, Source<'a>)> {
    if let Some(host) = run.strip_prefix("ssh:") {
        if crate::admin::valid_host(host) && hex(objects, 32) {
            return Ok((objects, Source::Remote(host)));
        }
        return Err(BAD);
    }
    let store = objects
        .rsplit('/')
        .next()
        .and_then(|s| s.strip_prefix("objects-"))
        .filter(|s| hex(s, 32))
        .ok_or(BAD)?;
    for input in [run, objects] {
        if !absolute(input)
            || Path::new(path).starts_with(input)
            || Path::new(input).starts_with(path)
        {
            return Err(BAD);
        }
    }
    private(objects)?;
    Ok((store, Source::Local { run, objects }))
}

struct Vault<'a> {
    db: Database<'a>,
    path: &'a str,
    store: &'a str,
    dir: td_fs::HeldLock,
}

impl<'a> Vault<'a> {
    fn open(db: &'a str, path: &'a str, store: &'a str) -> Result<Self> {
        let dir = root(path)?;
        Ok(Self {
            db: Database(db, dir.try_clone().map_err(|_| IO)?),
            path,
            store,
            dir,
        })
    }

    /// Removes what a run that was cut short left behind: a copy never
    /// published, or one whose deletion had begun. The lock proves that the
    /// run and its helpers are gone.
    fn clear(&self) -> Result<()> {
        for name in [STAGE, RETIRED] {
            let mut path = [0; 4096];
            let path = Path::new(join(self.path, name, &mut path)?);
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(INVALID),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(IO),
            }
            td_fs::remove_owned_tree(path)
                .and_then(|()| self.dir.sync_all())
                .map_err(|_| "cannot clear an interrupted run, inspect vault")?;
        }
        Ok(())
    }

    fn verify(&self, name: &str, digest: &[u8; 64]) -> Result<Receipt> {
        let mut path = [0; 4096];
        let dir = join(self.path, name, &mut path)?;
        private(dir)?;
        let mut input = [0; 4096];
        let input = join(dir, "metadata.export", &mut input)?;
        let receipt = self.db.metadata(input, self.store)?;
        if &receipt.digest != digest {
            return Err(INVALID);
        }
        let mut leaf = [0; 64];
        let leaf =
            format_into(&mut leaf, format_args!("objects-{}", self.store)).map_err(|_| BAD)?;
        let mut obj = [0; 4096];
        let obj = join(dir, leaf, &mut obj)?;
        private(obj)?;
        let mut buf = [0; 128];
        let n = self
            .db
            .report(&["verify-objects", "--in", input, "--dir", obj], &mut buf)?
            .strip_suffix(" external objects verified")
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or(INVALID)?;
        files(dir, leaf, n)?;
        Ok(receipt)
    }

    fn check(&self, copy: CopyId) -> Result<Receipt> {
        self.verify(copy.name(self.store, &mut [0; 160])?, &copy.digest)
    }

    fn publish(
        &self,
        source: Source<'_>,
        ms: u64,
        previous: Option<(CopyId, Receipt)>,
    ) -> Result<(CopyId, Option<pull::Transfer>)> {
        let mut stage = [0; 4096];
        let stage = join(self.path, STAGE, &mut stage)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(stage)
            .map_err(|_| "cannot create staging directory, inspect vault")?;
        let ready = (|| {
            let mut input = [0; 4096];
            let input = join(stage, "metadata.export", &mut input)?;
            let mut buf = [0; 1024];
            let mut leaf = [0; 64];
            let leaf =
                format_into(&mut leaf, format_args!("objects-{}", self.store)).map_err(|_| BAD)?;
            let mut dest = [0; 4096];
            let dest = join(stage, leaf, &mut dest)?;
            let mut transfer = None;
            let receipt = match source {
                Source::Local { run, .. } => {
                    self.db
                        .report(&["export", "--run", run, "--out", input], &mut buf)?;
                    self.db.metadata(input, self.store)?
                }
                Source::Remote(host) => {
                    let mut path = [0; 4096];
                    let mut prior = [0; 4096];
                    let existing = if let Some((last, _)) = previous {
                        let dir =
                            join(self.path, last.name(self.store, &mut [0; 160])?, &mut path)?;
                        Some(join(dir, leaf, &mut prior)?)
                    } else {
                        None
                    };
                    let (digest, stats) = pull::run(host, self.store, input, dest, existing)?;
                    transfer = Some(stats);
                    self.verify(STAGE, &digest)?
                }
            };
            if previous.is_some_and(|(_, p)| {
                p.commit > receipt.commit || p.commit == receipt.commit && p != receipt
            }) {
                return Err("store history changed, use a fresh vault");
            }
            let copy = CopyId {
                ms,
                digest: receipt.digest,
            };
            let mut name = [0; 160];
            let name = copy.name(self.store, &mut name)?;
            object_path_fits(self.path, name, leaf)?;
            if let Source::Local { objects, .. } = source {
                self.db.report(
                    &[
                        "copy-objects",
                        "--in",
                        input,
                        "--dir",
                        objects,
                        "--out",
                        dest,
                    ],
                    &mut buf,
                )?;
                self.verify(STAGE, &receipt.digest)?;
            }
            File::open(stage)
                .and_then(|d| d.sync_all())
                .map_err(|_| IO)?;
            td_fs::rename_entry(&self.dir, STAGE.as_ref(), &self.dir, name.as_ref())
                .map_err(|_| PUBLICATION)?;
            Ok((copy, transfer))
        })();
        if ready.is_err() {
            let _ = fs::remove_dir_all(stage);
        }
        let (copy, transfer) = ready?;
        self.dir.sync_all().map_err(|_| PUBLICATION)?;
        self.check(copy)?;
        Ok((copy, transfer))
    }

    fn restore(&self, copy: &str, id: CopyId, new: &str, size: &str) -> Result<Receipt> {
        const STAGED: &str = ".td-infra-restore";
        let (parent, name) = new.rsplit_once('/').ok_or(BAD)?;
        let mib = size.strip_suffix('M').ok_or(BAD)?;
        positive(mib)?.checked_mul(1 << 20).ok_or(BAD)?;
        if name == STAGED
            || Path::new(new).starts_with(self.path)
            || Path::new(self.path).starts_with(new)
        {
            return Err(BAD);
        }
        let dir = root(parent)?;
        if Path::new(new).try_exists().map_err(|_| IO)? {
            return Err("replacement destination exists");
        }
        let receipt = self.check(id)?;
        let mut stage = [0; 4096];
        let stage = join(parent, STAGED, &mut stage)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(stage)
            .map_err(|_| "cannot create restore stage, inspect destination parent")?;
        let ready = (|| {
            let mut export = [0; 4096];
            let export = join(copy, "metadata.export", &mut export)?;
            let mut leaf = [0; 64];
            let leaf =
                format_into(&mut leaf, format_args!("objects-{}", self.store)).map_err(|_| BAD)?;
            object_path_fits(new, "repo", leaf)?;
            let mut input = [0; 4096];
            let input = join(copy, leaf, &mut input)?;
            let mut repo = [0; 4096];
            let repo = join(stage, "repo", &mut repo)?;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(repo)
                .map_err(|_| IO)?;
            let mut objects = [0; 4096];
            let objects = join(repo, leaf, &mut objects)?;
            let mut store = [0; 4096];
            let store = join(stage, "db", &mut store)?;
            let mut buf = [0; 1024];
            self.db.report(
                &[
                    "copy-objects",
                    "--in",
                    export,
                    "--dir",
                    input,
                    "--out",
                    objects,
                ],
                &mut buf,
            )?;
            self.db.report(
                &["verify-objects", "--in", export, "--dir", objects],
                &mut buf,
            )?;
            let mut report = [0; 65536];
            let response = self.db.report(
                &["import", "--in", export, "--store", store, "--size", size],
                &mut report,
            )?;
            let mut expected = [0; 128];
            let expected = format_into(
                &mut expected,
                format_args!(
                    "imported commit {} of store {}:",
                    receipt.commit, self.store
                ),
            )
            .map_err(|_| INVALID)?;
            if !response.starts_with(expected) || !response.ends_with("; the barrier is set") {
                return Err(INVALID);
            }
            File::open(stage)
                .and_then(|f| f.sync_all())
                .map_err(|_| IO)?;
            td_fs::rename_entry(&dir, STAGED.as_ref(), &dir, name.as_ref())
                .map_err(|_| "restore publication uncertain")
        })();
        if ready.is_err() {
            let _ = fs::remove_dir_all(stage);
        }
        ready?;
        dir.sync_all().map_err(|_| "restore durability uncertain")?;
        Ok(receipt)
    }

    fn retire(&self, copy: CopyId) -> Result<()> {
        self.check(copy)?;
        let mut name = [0; 160];
        let name = copy.name(self.store, &mut name)?;
        let mut dest = [0; 4096];
        let dest = join(self.path, RETIRED, &mut dest)?;
        td_fs::rename_entry(&self.dir, name.as_ref(), &self.dir, RETIRED.as_ref())
            .map_err(|_| IO)?;
        self.dir
            .sync_all()
            .and_then(|()| fs::remove_dir_all(dest))
            .and_then(|()| self.dir.sync_all())
            .map_err(|_| IO)
    }
}

/// How many copies a vault keeps: the newest of each of the latest `daily`
/// days that have one, then the newest of each of the latest `weekly` weeks
/// that have another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Retention {
    daily: usize,
    weekly: usize,
}

impl Retention {
    const DEFAULT: Self = Self {
        daily: 7,
        weekly: 8,
    };

    fn total(self) -> usize {
        self.daily.saturating_add(self.weekly)
    }

    /// Which of `items`, oldest first, to delete. Only their number decides
    /// how many: a clock that was wrong can shift which day or week a copy
    /// counts for, never bring the vault under `total` copies or remove one
    /// of the newest two.
    fn surplus(self, items: &[CopyId], out: &mut Vec<CopyId>) -> Result<()> {
        const DAY: u64 = 86_400_000;
        let mut left = items.len().saturating_sub(self.total());
        if left == 0 {
            return Ok(());
        }
        let admission = Alloc::UNLIMITED;
        let mut chosen = Vec::new();
        let (mut days, mut weeks) = (self.daily, self.weekly);
        let mut last = None;
        for (i, item) in items.iter().rev().enumerate() {
            let day = item.ms / DAY;
            let keep = days > 0 && (i < 2 || last != Some(day));
            days -= usize::from(keep);
            last = Some(day);
            push_in(&admission, &mut chosen, keep).map_err(|_| "inventory storage refused")?;
        }
        last = None;
        for (item, keep) in items.iter().rev().zip(&mut chosen) {
            // Weeks start on Monday, and 1970 began on a Thursday.
            let week = (item.ms / DAY + 3) / 7;
            if last == Some(week) {
                continue;
            }
            last = Some(week);
            if !*keep && weeks > 0 {
                *keep = true;
                weeks -= 1;
            }
        }
        for (item, keep) in items.iter().zip(chosen.iter().rev()) {
            if left > 0 && !keep {
                push_in(&admission, out, *item).map_err(|_| "inventory storage refused")?;
                left -= 1;
            }
        }
        Ok(())
    }
}

fn policy(options: &[&str]) -> Result<(u64, Option<Retention>)> {
    let (every, rest) = match options {
        ["--every", seconds, rest @ ..] => (positive(seconds)?.checked_mul(1000).ok_or(BAD)?, rest),
        _ => (0, options),
    };
    let ["--prune", rest @ ..] = rest else {
        return if rest.is_empty() {
            Ok((every, None))
        } else {
            Err(BAD)
        };
    };
    let mut keep = Retention::DEFAULT;
    let count = |value: &str| match value {
        "0" => Ok(0),
        _ => usize::try_from(positive(value)?).map_err(|_| BAD),
    };
    let rest = match rest {
        ["--daily", value, rest @ ..] => {
            keep.daily = count(value)?;
            rest
        }
        _ => rest,
    };
    match rest {
        [] => {}
        ["--weekly", value] => keep.weekly = count(value)?,
        _ => return Err(BAD),
    }
    if keep.daily < 2 || keep.total() >= MAX {
        return Err(BAD);
    }
    Ok((every, Some(keep)))
}

pub(super) fn run(args: &[&str], out: &mut impl Write) -> Result<()> {
    match args {
        ["restore", "--apply", db, path, destination, size]
            if [db, path, destination].iter().all(|p| absolute(p)) =>
        {
            let start = std::time::Instant::now();
            let (dir, name) = path.rsplit_once('/').ok_or(BAD)?;
            let (store, id) = CopyId::parse(name)?;
            let vault = Vault::open(db, dir, store)?;
            let receipt = vault.restore(path, id, destination, size)?;
            writeln!(out,r#"{{"type":"restore","copy":"{name}","commit":{},"barrier":true,"elapsed_ms":{}}}"#,receipt.commit,start.elapsed().as_millis()).map_err(|_|"output failed")
        }
        ["verify", db, path] if absolute(db) && absolute(path) => {
            let (dir, name) = path.rsplit_once('/').ok_or(BAD)?;
            let (store, id) = CopyId::parse(name)?;
            let vault = Vault::open(db, dir, store)?;
            vault.check(id)?;
            id.emit(store, "verified", 0, None, out)
        }
        ["--apply", db, run, objects, path, options @ ..] if absolute(db) && absolute(path) => {
            let (every, keep) = policy(options)?;
            let (store, source) = source(run, objects, path)?;
            let vault = Vault::open(db, path, store)?;
            let mut items = Vec::new();
            inventory(path, store, &mut items)?;
            let now = u64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| BAD)?
                    .as_millis(),
            )
            .map_err(|_| BAD)?;
            let previous = if let Some(&last) = items.last() {
                let elapsed = now.checked_sub(last.ms).ok_or(AHEAD)?;
                if elapsed < every {
                    return last.emit(store, "current", 0, None, out);
                }
                if elapsed == 0 {
                    return Err("backup already exists at this instant");
                }
                Some((last, vault.check(last)?))
            } else {
                None
            };
            if items.len() == MAX {
                return Err("backup inventory full, archive older copies first");
            }
            vault.clear()?;
            let (copy, transfer) = vault.publish(source, now, previous)?;
            let mut surplus = Vec::new();
            if let Some(keep) = keep {
                let admission = Alloc::UNLIMITED;
                push_in(&admission, &mut items, copy).map_err(|_| "inventory storage refused")?;
                keep.surplus(&items, &mut surplus)?;
            }
            for &item in &surplus {
                vault
                    .retire(item)
                    .map_err(|_| "copy verified but retention incomplete, inspect vault")?;
            }
            copy.emit(store, "published", surplus.len(), transfer, out)
        }
        _ => Err(BAD),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    #[test]
    fn unambiguous_policy_and_copy_names() {
        let kept = |daily, weekly| Some(Retention { daily, weekly });
        assert_eq!(policy(&[]), Ok((0, None)));
        for (args, expected) in [
            (&["--every", "120"][..], (120000, None)),
            (&["--prune"], (0, kept(7, 8))),
            (&["--every", "120", "--prune"], (120000, kept(7, 8))),
            (&["--prune", "--daily", "2"], (0, kept(2, 8))),
            (&["--prune", "--weekly", "0"], (0, kept(7, 0))),
            (
                &["--prune", "--daily", "95", "--weekly", "4000"],
                (0, kept(95, 4000)),
            ),
        ] {
            assert_eq!(policy(args), Ok(expected), "{args:?}");
        }
        for args in [
            &["--keep", "7"][..],
            &["--daily", "7"],
            &["--prune", "--daily"],
            &["--prune", "--daily", "1"],
            &["--prune", "--daily", "+7"],
            &["--prune", "--daily", "96", "--weekly", "4000"],
            &["--prune", "--daily", "65537"],
            &["--prune", "--weekly", "4", "--daily", "7"],
            &["--prune", "--every", "60"],
            &["--every", "0"],
            &["--every", "18446744073709551615"],
            &["--every", "10", "--every", "2"],
        ] {
            assert!(policy(args).is_err());
        }
        let store = "b".repeat(32);
        let digest = "1".repeat(64);
        let name = format!("td-forge-{store}-123-{digest}");
        let (src, item) = CopyId::parse(&name).unwrap();
        assert_eq!(src, store);
        assert_eq!(item.ms, 123);
        assert_eq!(item.name(src, &mut [0; 160]).unwrap(), name);
        for bad in [
            name.replace("123", "00123"),
            name.to_uppercase(),
            name.replace("123", "+123"),
            format!("{name}-"),
        ] {
            assert!(CopyId::parse(&bad).is_err());
        }
    }

    #[test]
    fn longest_published_path_includes_terminator() {
        let name = "n".repeat(120);
        let objects = "o".repeat(40);
        let mut vault = "v".repeat(4095 - 3 - 64 - name.len() - objects.len());
        assert!(object_path_fits(&vault, &name, &objects).is_ok());
        vault.push('v');
        assert!(object_path_fits(&vault, &name, &objects).is_err());
        assert!(object_path_fits(&vault, STAGE, &objects).is_ok());
    }

    #[test]
    fn refuse_nonregular_or_shared_metadata_before_launch() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = td_fs::TempDir::new("td-export-entry").unwrap();
        let file = dir.join("metadata.export");
        let db = Database("/nonexistent/td-db-server", File::open(&dir).unwrap());
        let check = || db.metadata(file.to_str().unwrap(), "").err();
        let listener = std::os::unix::net::UnixListener::bind(&file).unwrap();
        assert_eq!(check(), Some(INVALID));
        drop(listener);
        fs::remove_file(&file).unwrap();
        let target = dir.join("file");
        fs::write(&target, "data").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &file).unwrap();
        assert_eq!(check(), Some(INVALID));
        fs::remove_file(&file).unwrap();
        fs::hard_link(&target, &file).unwrap();
        assert_eq!(check(), Some(INVALID));
        fs::remove_file(target).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(check(), Some(INVALID));
    }

    #[test]
    fn retention_refuses_unknown_contents() {
        use std::os::unix::fs::PermissionsExt;
        let dir = td_fs::TempDir::new("td-infra-pair").unwrap();
        let export = dir.join("metadata.export");
        let objects = dir.join("objects");
        fs::write(&export, "b").unwrap();
        fs::set_permissions(export, fs::Permissions::from_mode(0o600)).unwrap();
        fs::create_dir(&objects).unwrap();
        let check = || files(dir.to_str().unwrap(), "objects", 0);
        assert!(check().is_ok());
        let extra = objects.join("a".repeat(64));
        fs::write(&extra, "extra").unwrap();
        assert!(check().is_err());
        fs::remove_file(extra).unwrap();
        fs::write(dir.join("notes"), "keep").unwrap();
        assert!(check().is_err());
    }

    const DAY: u64 = 86_400_000;
    // Monday, 4 January 2027.
    const MONDAY: u64 = 20_822 * DAY;

    /// One copy after the other, pruned after each: what is left, and the
    /// most that one run deleted.
    fn vault(keep: Retention, stamps: impl Iterator<Item = u64>) -> (Vec<u64>, usize) {
        let mut items = Vec::new();
        let mut most = 0;
        for ms in stamps {
            items.push(CopyId {
                ms,
                digest: [b'0'; 64],
            });
            let newest: Vec<_> = items.iter().rev().take(2).map(|c| c.ms).collect();
            let before = items.len();
            let mut gone = Vec::new();
            keep.surplus(&items, &mut gone).unwrap();
            items.retain(|c| gone.iter().all(|g| g.ms != c.ms));
            assert_eq!(items.len(), before - gone.len());
            assert_eq!(items.len(), before.min(keep.total()));
            assert!(newest.iter().all(|ms| items.iter().any(|c| c.ms == *ms)));
            most = most.max(gone.len());
        }
        (items.iter().map(|c| c.ms).collect(), most)
    }

    #[test]
    fn a_daily_copy_leaves_seven_days_and_eight_weeks() {
        // Taken at four in the morning for 200 days, the last a Thursday.
        let four = 4 * 3_600_000;
        let (left, most) = vault(
            Retention::DEFAULT,
            (0..200).map(|day| MONDAY + day * DAY + four),
        );
        let days: Vec<_> = left.iter().map(|ms| (ms - MONDAY) / DAY).collect();
        // Sundays, then the last seven days, whose Sunday is one of them.
        assert_eq!(
            days,
            [139, 146, 153, 160, 167, 174, 181, 188, 193, 194, 195, 196, 197, 198, 199]
        );
        assert_eq!(most, 1);
    }

    #[test]
    fn copies_of_one_day_share_its_place() {
        let hourly = (0..24 * 30).map(|hour| MONDAY + hour * 3_600_000);
        let (left, _) = vault(
            Retention {
                daily: 3,
                weekly: 2,
            },
            hourly,
        );
        let hours: Vec<_> = left.iter().map(|ms| (ms - MONDAY) / 3_600_000).collect();
        // The newest two, the day before, and the last hour of two Sundays.
        assert_eq!(hours, [20 * 24 + 23, 27 * 24 + 23, 28 * 24 + 23, 718, 719]);
    }

    #[test]
    fn no_clock_brings_a_vault_under_its_number_of_copies() {
        // `vault` holds each run to the number, the newest two and the count.
        let year = 365 * DAY;
        let jumps: &[&[u64]] = &[
            // The clock stands still, or creeps.
            &[1],
            // It jumps a year ahead once, on every run, or now and then.
            &[DAY, DAY, DAY, DAY, DAY, DAY, DAY, DAY, year],
            &[year],
            &[1, DAY, 7 * DAY, 3_600_000, 40 * year, 2],
        ];
        for steps in jumps {
            for keep in [
                Retention::DEFAULT,
                Retention {
                    daily: 2,
                    weekly: 0,
                },
                Retention {
                    daily: 2,
                    weekly: 5,
                },
            ] {
                let mut now = MONDAY;
                let stamps = (0..60).map(|i| {
                    now += steps[i % steps.len()];
                    now
                });
                let (left, most) = vault(keep, stamps);
                assert_eq!((left.len(), most), (keep.total(), 1), "{steps:?}");
            }
        }
    }

    #[test]
    fn lower_counts_delete_the_oldest_unneeded_copies() {
        let items: Vec<_> = (0..30)
            .map(|day| CopyId {
                ms: MONDAY + day * DAY,
                digest: [b'0'; 64],
            })
            .collect();
        let keep = Retention {
            daily: 2,
            weekly: 1,
        };
        let mut gone = Vec::new();
        keep.surplus(&items, &mut gone).unwrap();
        let gone: Vec<_> = gone.iter().map(|c| (c.ms - MONDAY) / DAY).collect();
        assert_eq!(gone, (0..27).collect::<Vec<_>>());
    }
}
