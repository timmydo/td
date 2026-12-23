//! Installed service bundles on disk (SERVICES.md, "Bundle layout and
//! identity", "Install and update"): each service's trees, pointers,
//! `selection`, config and state directories, and the bundle table td-svc
//! reads. Nothing here runs a program; `services` drives it.

use crate::allocation::{self, Alloc};
use crate::bundle_tree::{self, at, owned, text};
use crate::sha256::{self, Sha256};
use crate::{io, nar, present, service_bundle as bundle, Result, O_NOFOLLOW, O_NONBLOCK};
use bundle::{Command, DirectoryKind, Manifest};
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{
    fchown, symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::path::{Path, PathBuf};

pub(crate) static ADMISSION: Alloc = Alloc::UNLIMITED;

/// The largest bundle NAR and config file accepted.
pub(crate) const MAX_BUNDLE: u64 = 1 << 30;
pub(crate) const MAX_CONFIG: u64 = 64 * 1024;
/// The combined table's bound, td-svc's own.
const MAX_TABLE: usize = 1 << 20;
const MAX_PASSWD: u64 = 1 << 20;
const O_DIRECTORY: i32 = 0o200_000;
/// What `remove_tree` gives up at. An unpacked NAR nests 512 deep at most.
const MAX_REMOVED_DEPTH: usize = 600;
const MAX_REMOVED_ENTRIES: u64 = 1 << 24;
/// How long a unit may take to stop when its manifest does not say, and the
/// slack td-svc gets past that for the KILL and the leaf to empty.
const STOP_SECONDS: u32 = 30;
const STOP_SLACK: u32 = 60;

pub(crate) const CURRENT: &str = "current";
pub(crate) const PREVIOUS: &str = "previous";
const SELECTION: &str = "selection";
const BUNDLES: &str = "bundles";
const BACKUPS: &str = "backups";
const CONFIG: &str = "config";
const STATE: &str = "state";

/// The names an image that runs bundles uses under `/run`, for files too,
/// one a line. What makes one may not have run yet, so what is there does
/// not say which are free. A test in `recipes/src/recipes/system-x86-64.rs`
/// holds the list to every name such an image is built with.
const IMAGE_RUNTIME: &str = include_str!("image-runtime.txt");

/// Where everything lives, and who owns it: root, except in tests.
pub(crate) struct Places {
    /// `/var/opt`.
    pub(crate) services: PathBuf,
    /// The bundle table td-svc reads.
    pub(crate) table: PathBuf,
    /// Root-private staging.
    pub(crate) work: PathBuf,
    pub(crate) passwd: PathBuf,
    /// The bundle interface this image supports.
    pub(crate) interface: PathBuf,
    /// td-svc's log directory.
    pub(crate) logs: PathBuf,
    /// Where `services-prepare` makes the runtime directories.
    pub(crate) run: PathBuf,
    pub(crate) owner: u32,
}

impl Places {
    pub(crate) fn live() -> Self {
        Self {
            services: bundle::SERVICE_ROOT.into(),
            table: bundle::TABLE_PATH.into(),
            work: "/var/lib/td-admin/services".into(),
            passwd: "/etc/passwd".into(),
            interface: "/etc/td-service-interface".into(),
            logs: bundle::LOG_DIR.into(),
            run: "/run".into(),

            owner: 0,
        }
    }

    pub(crate) fn service(&self, name: &str) -> Result<PathBuf> {
        at(&ADMISSION, &self.services, name)
    }
}

/// An error message. A refused reservation leaves it empty, not lost.
pub(crate) fn say(args: fmt::Arguments<'_>) -> String {
    text(&ADMISSION, args)
}

/// Text a decision or a file rests on: a refused reservation is an error.
pub(crate) fn make(args: fmt::Arguments<'_>) -> Result<String> {
    owned(&ADMISSION, args)
}

pub(crate) fn push<T>(list: &mut Vec<T>, value: T) -> Result<()> {
    allocation::push_in(&ADMISSION, list, value).map_err(|_| "allocation refused".into())
}

pub(crate) fn append(out: &mut String, args: fmt::Arguments<'_>) -> Result<()> {
    allocation::write_fmt_in(&ADMISSION, out, args).map_err(|_| "allocation refused".into())
}

/// `path` as a directory of ours that no one else may write, made when
/// absent. Its parent is already one, so nothing else can replace it.
pub(crate) fn directory(path: &Path, owner: u32, mode: u32) -> Result<()> {
    match DirBuilder::new().mode(mode).create(path) {
        Ok(()) => io(
            fs::set_permissions(path, Permissions::from_mode(mode)),
            "protect a service directory",
        )?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(say(format_args!("create {}: {e}", path.display()))),
    }
    let found = io(fs::symlink_metadata(path), "inspect a service directory")?;
    if !found.is_dir() || found.uid() != owner || found.mode() & 0o022 != 0 {
        return Err(say(format_args!(
            "{} is not a directory only its owner may write",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn sync(path: &Path) -> Result<()> {
    io(
        File::open(path).and_then(|file| file.sync_all()),
        "sync a service directory",
    )
}

/// `path`'s bytes, a regular file of at most `limit`, not through a link.
pub(crate) fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(|e| say(format_args!("read {}: {e}", path.display())))
        .and_then(|file| read_open(file, path, limit))
}

/// The same, already open.
pub(crate) fn read_open(file: File, path: &Path, limit: u64) -> Result<Vec<u8>> {
    let failed = |e: &dyn fmt::Display| say(format_args!("read {}: {e}", path.display()));
    let metadata = file.metadata().map_err(|e| failed(&e))?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(failed(&"not a bounded regular file"));
    }
    let size = usize::try_from(metadata.len()).map_err(|e| failed(&e))?;
    let mut bytes =
        allocation::with_capacity_in(&ADMISSION, size.saturating_add(1)).map_err(|e| failed(&e))?;
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| failed(&e))?;
    if bytes.len() as u64 > limit {
        return Err(failed(&"it grew past its bound"));
    }
    Ok(bytes)
}

pub(crate) fn read_text(path: &Path, limit: u64) -> Result<String> {
    String::from_utf8(read(path, limit)?)
        .map_err(|_| say(format_args!("{} is not UTF-8", path.display())))
}

/// `bytes` at `parent/name`, whole or not at all: written beside it,
/// synced, renamed and the directory synced.
pub(crate) fn write(parent: &Path, name: &str, bytes: &[u8], mode: u32) -> Result<()> {
    let next = at(&ADMISSION, parent, &make(format_args!(".{name}.next"))?)?;
    remove_file(&next)?;
    let mut file = io(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&next),
        "create a service record",
    )?;
    io(
        file.write_all(bytes)
            .and_then(|()| file.set_permissions(Permissions::from_mode(mode)))
            .and_then(|()| file.sync_all()),
        "write a service record",
    )?;
    io(
        fs::rename(&next, at(&ADMISSION, parent, name)?),
        "publish a service record",
    )?;
    sync(parent)
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(say(format_args!("remove {}: {e}", path.display())))
        }
        _ => Ok(()),
    }
}

/// Remove whatever `path` names, if anything, where `path`'s parent is ours.
/// A backup is its service account's to change meanwhile, so nothing below
/// `path` is reached but through the descriptor of the directory holding
/// it, no link is followed, and depth and entries are bounded.
pub(crate) fn remove_tree(path: &Path) -> Result<()> {
    if !present(path)? {
        return Ok(());
    }
    remove_entry(path, 0, &mut 0).map_err(|e| say(format_args!("remove {}: {e}", path.display())))
}

/// `result`, but for what is not there: a backup's account may have removed
/// it first.
fn gone<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

/// `path` is a name in a directory of ours or in one held open. A depth
/// costs one descriptor.
fn remove_entry(path: &Path, depth: usize, removed: &mut u64) -> std::io::Result<()> {
    let refuse = |why| Err(std::io::Error::other(why));
    let directory = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_DIRECTORY)
        .open(path)
    {
        Ok(directory) => directory,
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
            return gone(fs::remove_file(path)).map(drop)
        }
        Err(e) => return gone(Err(e)).map(|_: Option<()>| ()),
    };
    if depth >= MAX_REMOVED_DEPTH {
        return refuse(say(format_args!(
            "it is deeper than {MAX_REMOVED_DEPTH} directories"
        )));
    }
    // A sealed tree's directories stop an owner that is not root.
    directory.set_permissions(Permissions::from_mode(0o700))?;
    let inside: PathBuf = make(format_args!("/proc/self/fd/{}", directory.as_raw_fd()))
        .map_err(std::io::Error::other)?
        .into();
    // Each pass empties the directory up to the next one below it, so that
    // no listing stays open on the way down.
    loop {
        let mut below = None;
        let Some(entries) = gone(fs::read_dir(&inside))? else {
            break;
        };
        for entry in entries {
            let Some(entry) = gone(entry)? else { break };
            *removed = removed.saturating_add(1);
            if *removed > MAX_REMOVED_ENTRIES {
                return refuse(say(format_args!(
                    "it holds more than {MAX_REMOVED_ENTRIES} entries"
                )));
            }
            if gone(entry.file_type())?.is_some_and(|kind| kind.is_dir()) {
                below = Some(entry.path());
                break;
            }
            gone(fs::remove_file(entry.path()))?;
        }
        match below {
            Some(below) => remove_entry(&below, depth.saturating_add(1), removed)?,
            None => break,
        }
    }
    gone(fs::remove_dir(path)).map(drop)
}

/// `current` and `previous`, each a digest whose tree it names.
#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct Pointers {
    pub(crate) current: Option<String>,
    pub(crate) previous: Option<String>,
}

impl Pointers {
    pub(crate) fn read(service: &Path) -> Result<Self> {
        Ok(Self {
            current: pointer(service, CURRENT)?,
            previous: pointer(service, PREVIOUS)?,
        })
    }
}

fn pointer(service: &Path, name: &str) -> Result<Option<String>> {
    let path = at(&ADMISSION, service, name)?;
    let target = match fs::read_link(&path) {
        Ok(target) => target,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(say(format_args!("read {}: {e}", path.display()))),
    };
    target
        .to_str()
        .and_then(|target| target.strip_prefix("bundles/"))
        .filter(|digest| bundle::is_digest(digest))
        .map(|digest| make(format_args!("{digest}")))
        .transpose()?
        .ok_or_else(|| say(format_args!("{} names no bundle", path.display())))
        .map(Some)
}

/// Point `name` at `digest`'s tree, or remove it.
pub(crate) fn point(service: &Path, name: &str, digest: Option<&str>) -> Result<()> {
    let path = at(&ADMISSION, service, name)?;
    match digest {
        Some(digest) => {
            let next = at(&ADMISSION, service, &make(format_args!("{name}.new"))?)?;
            remove_file(&next)?;
            io(
                symlink(make(format_args!("{BUNDLES}/{digest}"))?, &next),
                "create a bundle pointer",
            )?;
            io(fs::rename(&next, &path), "move a bundle pointer")?;
        }
        None => remove_file(&path)?,
    }
    sync(service)
}

/// What the last change did: `current NEW previous OLD` once it finished,
/// `pending NEW after OLD` until then, with `none` for no bundle.
pub(crate) fn select(service: &Path, pending: bool, new: &str, old: Option<&str>) -> Result<()> {
    let old = old.unwrap_or("none");
    let line = if pending {
        make(format_args!("pending {new} after {old}\n"))?
    } else {
        make(format_args!("current {new} previous {old}\n"))?
    };
    write(service, SELECTION, line.as_bytes(), 0o600)
}

pub(crate) fn unselect(service: &Path) -> Result<()> {
    remove_file(&at(&ADMISSION, service, SELECTION)?)?;
    sync(service)
}

/// The change `selection` records as begun and not finished, if any.
pub(crate) fn unfinished(service: &Path) -> Result<Option<String>> {
    let path = at(&ADMISSION, service, SELECTION)?;
    if !present(&path)? {
        return Ok(None);
    }
    let mut line = read_text(&path, 256)?;
    if !line.starts_with("pending ") {
        return Ok(None);
    }
    line.truncate(line.trim_end().len());
    Ok(Some(line))
}

/// What the installer needs of one bundle, once its manifest is parsed.
#[derive(Debug)]
pub(crate) struct Bundle {
    pub(crate) digest: String,
    pub(crate) commit: String,
    pub(crate) state_version: u64,
    pub(crate) install_timeout: u32,
    pub(crate) stop_timeout: u32,
    /// Each unit's name, one after everything it depends on.
    pub(crate) units: Vec<String>,
    /// Each unit with a `condition=`, and the config file it waits for.
    conditions: Vec<(String, PathBuf)>,
    /// td-login's command line for each, without its last argument, the
    /// backup's directory.
    pub(crate) backup: Option<Vec<String>>,
    pub(crate) restore: Option<Vec<String>>,
    /// The account both run as.
    pub(crate) first_account: String,
}

impl Bundle {
    /// Whether `unit` waits for a config file no one has put there, which
    /// is what td-svc then leaves it skipped for.
    pub(crate) fn waits(&self, unit: &str) -> Result<bool> {
        match self.conditions.iter().find(|(name, _)| name == unit) {
            Some((_, path)) => present(path).map(|present| !present),
            None => Ok(false),
        }
    }
}

/// The manifest of `tree`, for `with_manifest`.
pub(crate) fn manifest_bytes(tree: &Path) -> Result<Vec<u8>> {
    read(
        &at(&ADMISSION, tree, bundle::MANIFEST)?,
        bundle::MAX_BYTES as u64,
    )
}

pub(crate) fn with_manifest<T>(
    bytes: &[u8],
    use_it: impl FnOnce(&Manifest<'_, '_>) -> Result<T>,
) -> Result<T> {
    let mut storage = bundle::Storage::new();
    let manifest = bundle::parse(bytes, &mut storage)
        .map_err(|error| say(format_args!("manifest: {error}")))?;
    use_it(&manifest)
}

/// `service`'s installed tree for `digest`.
pub(crate) fn tree(service: &Path, digest: &str) -> Result<PathBuf> {
    at(
        &ADMISSION,
        service,
        &make(format_args!("{BUNDLES}/{digest}"))?,
    )
}

/// The bundle at `tree`, which `service`'s installer admitted as `digest`.
pub(crate) fn load(places: &Places, name: &str, digest: &str) -> Result<Bundle> {
    let tree = tree(&places.service(name)?, digest)?;
    let provenance = read(
        &at(&ADMISSION, &tree, bundle::PROVENANCE)?,
        bundle::MAX_BYTES as u64,
    )?;
    let commit = bundle::parse_provenance(&provenance)
        .map_err(|error| say(format_args!("{error}")))
        .and_then(|record| {
            make(format_args!(
                "{}{}",
                record.commit,
                if record.clean { "" } else { "-dirty" }
            ))
        })?;
    with_manifest(&manifest_bytes(&tree)?, |manifest| {
        let service = manifest.service();
        if service.name != name {
            return Err(say(format_args!(
                "bundle {digest} is service {}, not {name}",
                service.name
            )));
        }
        let first = manifest
            .accounts()
            .first()
            .ok_or("the manifest declares no account")?;
        let command = |command: Command<'_>| -> Result<Vec<String>> {
            let mut argv = Vec::new();
            let verb = if first.ssh.is_some() {
                bundle::EXEC_AS
            } else {
                bundle::EXEC_SERVICE_AS
            };
            for word in [bundle::LOGIN, verb, first.name, "--"] {
                push(&mut argv, make(format_args!("{word}"))?)?;
            }
            push(
                &mut argv,
                make(format_args!("{}/{}", tree.display(), command.program()))?,
            )?;
            for word in command.arguments() {
                push(&mut argv, make(format_args!("{word}"))?)?;
            }
            Ok(argv)
        };
        let mut conditions = Vec::new();
        for unit in manifest.units() {
            if let Some(file) = unit.condition {
                let path = make(format_args!("{CONFIG}/{file}"))?;
                let path = at(&ADMISSION, &places.service(name)?, &path)?;
                push(
                    &mut conditions,
                    (make(format_args!("{}", unit.name))?, path),
                )?;
            }
        }
        Ok(Bundle {
            conditions,
            digest: make(format_args!("{digest}"))?,
            commit,
            state_version: service.state_version,
            install_timeout: service.install_timeout,
            stop_timeout: manifest
                .units()
                .iter()
                .filter_map(|unit| unit.stop_timeout)
                .fold(STOP_SECONDS, u32::max)
                .saturating_add(STOP_SLACK),
            units: ordered(manifest)?,
            backup: service.backup.map(command).transpose()?,
            restore: service.restore.map(command).transpose()?,
            first_account: make(format_args!("{}", first.name))?,
        })
    })
}

/// The manifest's units, each after the units of its own it depends on. The
/// manifest has no cycle, so every pass places one.
fn ordered(manifest: &Manifest<'_, '_>) -> Result<Vec<String>> {
    let mut placed: Vec<String> = Vec::new();
    let units = manifest.units();
    let held = |placed: &[String], name: &str| placed.iter().any(|unit| unit == name);
    while placed.len() < units.len() {
        let next = units
            .iter()
            .find(|unit| {
                !held(&placed, unit.name)
                    && unit.dependencies().all(|name| {
                        held(&placed, name) || !units.iter().any(|other| other.name == name)
                    })
            })
            .ok_or("the manifest's units depend on each other")?;
        push(&mut placed, make(format_args!("{}", next.name))?)?;
    }
    Ok(placed)
}

/// Copy at most `limit` bytes of `from` into the file `to`, and return
/// their SHA-256.
pub(crate) fn copy_hashed(from: &mut impl Read, to: &mut File, limit: u64) -> Result<String> {
    let mut hash = Sha256::new();
    let mut from = from.take(limit.saturating_add(1));
    let mut copied = 0u64;
    let mut buffer = [0u8; 65536];
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(say(format_args!("read the input: {e}"))),
        };
        copied = copied.saturating_add(read as u64);
        if copied > limit {
            return Err(say(format_args!("the input exceeds {limit} bytes")));
        }
        let bytes = buffer.get(..read).unwrap_or_default();
        hash.update(bytes);
        io(to.write_all(bytes), "stage the input")?;
    }
    Ok(sha256::to_base16(&hash.finalize()))
}

/// The file the client staged, copied where only root reads it. The digest
/// is the request's, so the client's copy is never read twice. The copy has
/// no name, so no end of the job leaves it behind.
pub(crate) fn admit(
    places: &Places,
    staged: &mut impl Read,
    digest: &str,
    limit: u64,
) -> Result<File> {
    directory(&places.work, places.owner, 0o700)?;
    let path = at(&ADMISSION, &places.work, "input")?;
    remove_file(&path)?;
    let mut file = io(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path),
        "stage the input for root",
    )?;
    remove_file(&path)?;
    let found = copy_hashed(staged, &mut file, limit)?;
    if found != digest {
        return Err(say(format_args!(
            "refused: the bytes received are {found}, not {digest}"
        )));
    }
    io(file.rewind(), "rewind the staged input")?;
    Ok(file)
}

struct Hashing(Sha256);

impl Write for Hashing {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn tree_digest(tree: &Path) -> Result<String> {
    let mut hash = BufWriter::new(Hashing(Sha256::new()));
    io(
        nar::write_nar_in(&ADMISSION, &mut hash, tree),
        "hash a bundle tree",
    )?;
    let hash = hash
        .into_inner()
        .map_err(|e| say(format_args!("hash a bundle tree: {e}")))?;
    Ok(sha256::to_base16(&hash.0.finalize()))
}

/// Make every node read-only and durable.
fn seal(path: &Path) -> Result<()> {
    let metadata = io(fs::symlink_metadata(path), "inspect a bundle tree")?;
    if metadata.is_symlink() {
        return Err("a bundle holds no symlink".into());
    }
    if metadata.is_dir() {
        for entry in io(fs::read_dir(path), "read a bundle tree")? {
            seal(&io(entry, "read a bundle tree")?.path())?;
        }
    }
    let mode = if metadata.is_dir() || metadata.mode() & 0o100 != 0 {
        0o555
    } else {
        0o444
    };
    let file = io(File::open(path), "open a bundle tree")?;
    io(
        file.set_permissions(Permissions::from_mode(mode))
            .and_then(|()| file.sync_all()),
        "seal a bundle tree",
    )
}

/// Unpack the admitted NAR at `input` as `name`'s bundle `digest`, checked
/// and in place, and say whether it was not there before. Nothing uses it
/// until a pointer names it.
pub(crate) fn unpack(
    places: &Places,
    name: &str,
    digest: &str,
    input: File,
    image_tool: impl Fn(&str) -> bool,
) -> Result<bool> {
    let service = places.service(name)?;
    for path in [&places.services, &service] {
        directory(path, places.owner, 0o755)?;
    }
    let bundles = at(&ADMISSION, &service, BUNDLES)?;
    directory(&bundles, places.owner, 0o755)?;
    let destination = at(&ADMISSION, &bundles, digest)?;
    if present(&destination)? {
        // The previous bundle, installed again.
        if tree_digest(&destination)? != digest {
            return Err(say(format_args!(
                "the installed tree {digest} no longer matches its digest"
            )));
        }
        supported(places, &destination, &image_tool)?;
        return Ok(false);
    }
    let partial = at(
        &ADMISSION,
        &bundles,
        &make(format_args!(".{digest}.partial"))?,
    )?;
    remove_tree(&partial)?;
    let unpacked = (|| {
        io(
            nar::read_nar_in(&ADMISSION, &mut BufReader::new(input), &partial),
            "unpack the bundle",
        )?;
        seal(&partial)?;
        if tree_digest(&partial)? != digest {
            return Err("the unpacked tree does not hash to the bundle's digest".into());
        }
        bundle_tree::check(
            &ADMISSION,
            &partial,
            bundle_tree::Expect {
                service: name,
                state_schema: None,
            },
            bundle_tree::Stage::Export,
            // The builder compared each program with its companion; the
            // digest binds what it compared.
            |_, _| Ok(()),
        )?;
        supported(places, &partial, &image_tool)?;
        io(fs::rename(&partial, &destination), "publish the bundle")?;
        sync(&bundles)
    })();
    if let Err(error) = unpacked {
        remove_tree(&partial)?;
        return Err(error);
    }
    Ok(true)
}

/// The bundle interface this image supports; only one that runs bundles
/// states any.
pub(crate) fn interface(places: &Places) -> Result<u32> {
    if !present(&places.interface)? {
        return Err("this image runs no service bundles".into());
    }
    read_text(&places.interface, 16)?
        .trim_end()
        .parse()
        .map_err(|_| "this image states no service interface".into())
}

/// Whether this image implements the bundle's interface, holds the image
/// tools it names and leaves it its runtime directories' names. td-svc's own
/// check of the table admits the rest.
pub(crate) fn supported(
    places: &Places,
    tree: &Path,
    image_tool: &impl Fn(&str) -> bool,
) -> Result<()> {
    let interface = interface(places)?;
    let mut held = Vec::new();
    for name in IMAGE_RUNTIME.lines() {
        push(&mut held, name)?;
    }
    with_manifest(&manifest_bytes(tree)?, |manifest| {
        manifest
            .admit(&bundle::Machine {
                interface,
                image_accounts: &[],
                held_accounts: &[],
                held_units: &[],
                held_ports: &[],
                held_runtime_dirs: &held,
            })
            .map_err(|error| say(format_args!("manifest: {error}")))?;
        match manifest
            .service()
            .image_tools
            .iter()
            .find(|tool| !image_tool(tool))
        {
            Some(tool) => Err(say(format_args!("this image has no {tool}"))),
            None => Ok(()),
        }
    })
}

/// Remove every tree of `service` that no digest in `keep` names, and any
/// partial one.
pub(crate) fn prune(service: &Path, keep: &[Option<&str>]) -> Result<()> {
    prune_in(&at(&ADMISSION, service, BUNDLES)?, keep)
}

fn prune_in(directory: &Path, keep: &[Option<&str>]) -> Result<()> {
    if !present(directory)? {
        return Ok(());
    }
    for entry in io(fs::read_dir(directory), "read installed bundles")? {
        let entry = io(entry, "read installed bundles")?;
        let name = entry.file_name();
        if !keep
            .iter()
            .flatten()
            .any(|kept| name.to_str() == Some(kept))
        {
            remove_tree(&entry.path())?;
        }
    }
    sync(directory)
}

/// An account of the bundle being installed, as td-firstboot recorded it.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Account {
    pub(crate) name: String,
    pub(crate) uid: u32,
    /// Boot has yet to publish it, so nothing can run as it.
    pub(crate) pending: bool,
}

/// td-firstboot's report of the accounts it recorded.
pub(crate) fn accounts(report: &str) -> Result<Vec<Account>> {
    let mut accounts = Vec::new();
    for line in report.lines() {
        let mut fields = line.split('\t');
        let (Some("TD-SERVICE-ACCOUNT"), Some(name), Some(uid), Some(state), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err("td-firstboot reported its accounts in an unknown form".into());
        };
        let pending = match state {
            "published" => false,
            "pending" => true,
            _ => return Err("td-firstboot reported an account in an unknown state".into()),
        };
        push(
            &mut accounts,
            Account {
                name: make(format_args!("{name}"))?,
                uid: uid
                    .parse()
                    .map_err(|_| "td-firstboot reported an invalid UID")?,
                pending,
            },
        )?;
    }
    Ok(accounts)
}

fn recorded(accounts: &[Account], name: &str) -> Result<u32> {
    accounts
        .iter()
        .find(|held| held.name == name)
        .map(|held| held.uid)
        .ok_or_else(|| say(format_args!("no UID was recorded for {name}")))
}

/// Refuse a runtime directory that `services-prepare` would, for what holds
/// its name already: it makes a missing one, and takes only exactly what it
/// would have made.
pub(crate) fn runtime_directories(
    places: &Places,
    tree: &Path,
    accounts: &[Account],
) -> Result<()> {
    with_manifest(&manifest_bytes(tree)?, |manifest| {
        for directory in manifest.directories() {
            if directory.kind != DirectoryKind::Runtime {
                continue;
            }
            let path = at(&ADMISSION, &places.run, directory.name)?;
            let owner = recorded(accounts, directory.owner)?;
            let group = recorded(accounts, directory.group.unwrap_or(directory.owner))?;
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(held)
                    if held.is_dir()
                        && (held.uid(), held.gid()) == (owner, group)
                        && held.mode() & 0o7777 == u32::from(directory.mode) => {}
                Ok(_) => {
                    return Err(say(format_args!(
                        "{} is there already and not as the bundle declares it; if an earlier \
                         bundle of the service made it, service-remove and a reboot clear it",
                        path.display()
                    )))
                }
                Err(e) => return Err(say(format_args!("inspect {}: {e}", path.display()))),
            }
        }
        Ok(())
    })
}

/// Create the state directories the manifest declares. One that exists must
/// be its owner's, and keeps its contents. Without `make`, only refuse what
/// could not become one.
pub(crate) fn state_directories(
    places: &Places,
    name: &str,
    tree: &Path,
    accounts: &[Account],
    make: bool,
) -> Result<()> {
    let state = at(&ADMISSION, &places.service(name)?, STATE)?;
    if make {
        directory(&state, places.owner, 0o755)?;
    }
    with_manifest(&manifest_bytes(tree)?, |manifest| {
        for directory in manifest.directories() {
            if directory.kind != DirectoryKind::State {
                continue;
            }
            let owner = recorded(accounts, directory.owner)?;
            let group = recorded(accounts, directory.group.unwrap_or(directory.owner))?;
            own(
                &at(&ADMISSION, &state, directory.name)?,
                places.owner,
                (owner, group),
                u32::from(directory.mode),
                make,
            )?;
        }
        Ok(())
    })?;
    if make {
        sync(&state)?;
    }
    Ok(())
}

/// `path` as `owner`'s directory of `mode`, changed only through its own
/// descriptor. A directory left by an interrupted creation is still ours.
/// Without `make` it is only looked at.
fn own(path: &Path, ours: u32, (owner, group): (u32, u32), mode: u32, make: bool) -> Result<()> {
    if make {
        match DirBuilder::new().mode(0o700).create(path) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(say(format_args!("create {}: {e}", path.display())));
            }
            _ => {}
        }
    } else if !present(path)? {
        return Ok(());
    }
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_DIRECTORY)
        .open(path)
        .map_err(|e| say(format_args!("open {}: {e}", path.display())))?;
    let found = io(directory.metadata(), "inspect a state directory")?;
    if found.uid() != owner && found.uid() != ours {
        return Err(say(format_args!(
            "{} belongs to UID {}, not {owner}",
            path.display(),
            found.uid()
        )));
    }
    if !make {
        return Ok(());
    }
    io(
        fchown(&directory, Some(owner), Some(group))
            .and_then(|()| directory.set_permissions(Permissions::from_mode(mode)))
            .and_then(|()| directory.sync_all()),
        "own a state directory",
    )
}

/// Every directory below `services` with a service's name, sorted. One a
/// removal left, or `service-config` made, has no pointers.
pub(crate) fn services(places: &Places) -> Result<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    if !present(&places.services)? {
        return Ok(names);
    }
    for entry in io(fs::read_dir(&places.services), "read installed services")? {
        let entry = io(entry, "read installed services")?;
        if !io(entry.file_type(), "read installed services")?.is_dir() {
            continue;
        }
        if let Some(name) = entry
            .file_name()
            .to_str()
            .filter(|name| bundle::is_service_name(name))
        {
            push(&mut names, make(format_args!("{name}"))?)?;
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// The bundle table of every installed service, with `name` at `digest` or
/// left out.
pub(crate) fn render(places: &Places, name: &str, digest: Option<&str>) -> Result<String> {
    let mut table = String::new();
    for service in services(places)? {
        let path = places.service(&service)?;
        let chosen = if service == name {
            digest
                .map(|digest| make(format_args!("{digest}")))
                .transpose()?
        } else {
            pointer(&path, CURRENT)?
        };
        let Some(chosen) = chosen else { continue };
        if !table.is_empty() {
            append(&mut table, format_args!("\n"))?;
        }
        with_manifest(&manifest_bytes(&tree(&path, &chosen)?)?, |manifest| {
            manifest
                .render(&chosen, &mut Table(&mut table))
                .map_err(|error| say(format_args!("render {service}: {error}")))
        })
        .map_err(|error| say(format_args!("{service}: {error}")))?;
    }
    Ok(table)
}

/// The passwd line boot publishes for `account` at `uid`.
fn passwd_line(
    manifest: &Manifest<'_, '_>,
    account: &bundle::Account<'_>,
    uid: u32,
) -> Result<String> {
    let (name, service) = (account.name, manifest.service().name);
    match account.ssh {
        Some(_) => make(format_args!(
            "{}:{}:{uid}:{uid}:{service}:/home/{name}:{}/{service}/{CURRENT}/{}",
            name,
            bundle::KEY_ONLY_MARKER,
            bundle::SERVICE_ROOT,
            manifest.ssh_shell()
        )),
        None => make(format_args!(
            "{}:{}:{uid}:{uid}:{service}:/home/{name}:{}",
            name,
            bundle::SERVICE_ONLY_MARKER,
            bundle::NO_SHELL
        )),
    }
}

struct Table<'a>(&'a mut String);

impl fmt::Write for Table<'_> {
    fn write_str(&mut self, part: &str) -> fmt::Result {
        if self.0.len().saturating_add(part.len()) > MAX_TABLE {
            return Err(fmt::Error);
        }
        allocation::push_str_in(&ADMISSION, self.0, part).map_err(|_| fmt::Error)
    }
}

/// Publish `table`; one naming no service is no file, which is what td-svc
/// reads as no bundles.
pub(crate) fn publish_table(places: &Places, table: &str) -> Result<()> {
    let parent = places.table.parent().ok_or("the table has no directory")?;
    let name = places
        .table
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("the table has no name")?;
    directory(parent, places.owner, 0o755)?;
    if table.is_empty() {
        remove_file(&places.table)?;
        return sync(parent);
    }
    write(parent, name, table.as_bytes(), 0o644)
}

/// `table`, and passwd as it will stand once boot has published `accounts`,
/// written where td-svc may check one against the other.
pub(crate) fn candidate(
    places: &Places,
    tree: &Path,
    accounts: &[Account],
    table: &str,
) -> Result<(PathBuf, PathBuf)> {
    let live = read_text(&places.passwd, MAX_PASSWD)?;
    let mut passwd = String::new();
    let pending = |name: &str| accounts.iter().find(|row| row.pending && row.name == name);
    for line in live.lines() {
        if pending(line.split(':').next().unwrap_or_default()).is_none() {
            append(&mut passwd, format_args!("{line}\n"))?;
        }
    }
    with_manifest(&manifest_bytes(tree)?, |manifest| {
        for account in manifest.accounts() {
            let Some(row) = pending(account.name) else {
                continue;
            };
            let line = passwd_line(manifest, account, row.uid)?;
            append(&mut passwd, format_args!("{line}\n"))?;
        }
        Ok(())
    })?;
    directory(&places.work, places.owner, 0o700)?;
    write(&places.work, "bundles.conf", table.as_bytes(), 0o644)?;
    write(&places.work, "passwd", passwd.as_bytes(), 0o644)?;
    Ok((
        at(&ADMISSION, &places.work, "bundles.conf")?,
        at(&ADMISSION, &places.work, "passwd")?,
    ))
}

/// The UID passwd publishes for `account`.
pub(crate) fn published_uid(places: &Places, account: &str) -> Result<u32> {
    read_text(&places.passwd, MAX_PASSWD)?
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            (fields.next() == Some(account)).then(|| fields.nth(1)?.parse().ok())
        })
        .flatten()
        .ok_or_else(|| say(format_args!("{account} is not published in passwd")))
}

/// Where the state of `digest` is backed up.
pub(crate) fn backup_path(service: &Path, digest: &str) -> Result<PathBuf> {
    at(
        &ADMISSION,
        service,
        &make(format_args!("{BACKUPS}/{digest}"))?,
    )
}

/// An empty directory for the state of `digest`, `account`'s alone.
pub(crate) fn fresh_backup(
    places: &Places,
    service: &Path,
    digest: &str,
    uid: u32,
) -> Result<PathBuf> {
    directory(&at(&ADMISSION, service, BACKUPS)?, places.owner, 0o755)?;
    let path = backup_path(service, digest)?;
    remove_tree(&path)?;
    own(&path, places.owner, (uid, uid), 0o700, true)?;
    Ok(path)
}

/// Remove the backup of `digest`, if there is one.
pub(crate) fn drop_backup(service: &Path, digest: &str) -> Result<()> {
    let backups = at(&ADMISSION, service, BACKUPS)?;
    if !present(&backups)? {
        return Ok(());
    }
    remove_tree(&backup_path(service, digest)?)?;
    sync(&backups)
}

/// Keep only the backup of `digest`.
pub(crate) fn keep_backup(service: &Path, digest: &str) -> Result<()> {
    prune_in(&at(&ADMISSION, service, BACKUPS)?, &[Some(digest)])
}

/// Replace the config file `file`. An installed service's manifest must
/// declare it; before an install there is no manifest to ask.
pub(crate) fn configure(places: &Places, name: &str, file: &str, bytes: &[u8]) -> Result<()> {
    if !bundle::is_service_name(file) {
        return Err(say(format_args!("{file:?} is not a config file name")));
    }
    let service = places.service(name)?;
    if let Some(current) = pointer(&service, CURRENT)? {
        with_manifest(&manifest_bytes(&tree(&service, &current)?)?, |manifest| {
            if manifest.service().config.contains(file) {
                Ok(())
            } else {
                Err(say(format_args!("{name} declares no config file {file}")))
            }
        })?;
    }
    for path in [&places.services, &service] {
        directory(path, places.owner, 0o755)?;
    }
    let config = at(&ADMISSION, &service, CONFIG)?;
    directory(&config, places.owner, 0o755)?;
    write(&config, file, bytes, 0o644)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// Its account may remove a backup's entries while root does.
    #[test]
    fn an_entry_that_went_away_is_removed() {
        let dir = crate::test_temp::TempDir::new("td-service-gone").unwrap();
        remove_entry(&dir.path().join("gone"), 1, &mut 0).unwrap();
        gone(fs::remove_file(dir.path().join("gone"))).unwrap();
        gone(fs::remove_file(dir.path())).unwrap_err();
    }
}
