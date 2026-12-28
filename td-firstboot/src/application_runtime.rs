//! Root preparation of application runtimes and workload account cgroups:
//! at sysinit for every active application, and for an account allocated
//! while the human's session runs (`ensure`), an application's at its
//! install or a sandbox's.

use crate::workload_accounts::{
    delegation, Kind, APPLICATION_DELEGATION_PREFIX, APPLICATION_UIDS, WORKLOAD_DELEGATION_PREFIX,
    WORKLOAD_UIDS,
};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const CGROUP: &str = "/sys/fs/cgroup";
const NOFOLLOW: i32 = 0x20000;
const DIRECTORY: i32 = 0x10000;
const NONBLOCK: i32 = 0x800;
const CONTROLLERS: &[&str] = &["cpu", "memory", "pids"];
const CONTROL_LIMIT: u64 = 4096;
const MOUNT_LIMIT: u64 = 1024 * 1024;
/// `ESRCH`, for a process that ended while its status was read.
const NO_SUCH_PROCESS: i32 = 3;

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn at(parent: &File, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{name}", parent.as_raw_fd()))
}

fn directory(path: &Path, owners: &[u32]) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | DIRECTORY)
        .open(path)?;
    let metadata = file.metadata()?;
    if !owners.contains(&metadata.uid())
        || metadata.gid() != metadata.uid()
        || metadata.mode() & 0o7022 != 0
    {
        return Err(invalid(
            "application cgroup directory has untrusted ownership or permissions",
        ));
    }
    Ok(file)
}

fn bounded(file: File, limit: u64) -> io::Result<String> {
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(invalid("application cgroup record exceeds its limit"));
    }
    Ok(text)
}

fn control(parent: &File, name: &str, write: bool, owner: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(!write)
        .write(write)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(at(parent, name))?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.dev() != parent.metadata()?.dev()
        || ![(0, 0), (owner, owner)].contains(&(metadata.uid(), metadata.gid()))
        || metadata.mode() & 0o7022 != 0
    {
        return Err(invalid("application cgroup control has untrusted metadata"));
    }
    Ok(file)
}

fn read(parent: &File, name: &str, owner: u32) -> io::Result<String> {
    bounded(control(parent, name, false, owner)?, CONTROL_LIMIT).map(|text| text.trim().to_string())
}

fn write(parent: &File, name: &str, value: &str, owner: u32) -> io::Result<()> {
    let mut file = control(parent, name, true, owner)?;
    let count = file.write(value.as_bytes())?;
    if count != value.len() {
        return Err(invalid("application cgroup control write was incomplete"));
    }
    Ok(())
}

fn require_controllers(text: &str) -> io::Result<()> {
    if CONTROLLERS
        .iter()
        .all(|required| text.split_ascii_whitespace().any(|word| word == *required))
    {
        Ok(())
    } else {
        Err(invalid(
            "application cgroup lacks cpu, memory or pids controller",
        ))
    }
}

fn require_mount(text: &str, device: u64) -> io::Result<()> {
    let (major, minor) = td_fs::device_numbers(device);
    let expected_device = format!("{major}:{minor}");
    let mut matched = false;
    for line in text.lines() {
        let (before, after) = line
            .split_once(" - ")
            .ok_or_else(|| invalid("malformed application cgroup mount record"))?;
        let fields: Vec<_> = before.split_ascii_whitespace().collect();
        if fields.get(4) == Some(&CGROUP) {
            if matched
                || fields.get(2).copied() != Some(expected_device.as_str())
                || fields.get(3) != Some(&"/")
                || after.split_ascii_whitespace().next() != Some("cgroup2")
                || !fields
                    .get(5)
                    .is_some_and(|options| options.split(',').any(|x| x == "rw"))
            {
                return Err(invalid(
                    "application cgroup requires one writable unified hierarchy root",
                ));
            }
            matched = true;
        }
    }
    if !matched {
        return Err(invalid("application cgroup hierarchy is not mounted"));
    }
    Ok(())
}

fn create(parent: &File, name: &str, uid: u32) -> io::Result<File> {
    let path = at(parent, name);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    // Existing app ownership is valid only where nothing of the account's
    // runs: at sysinit, or for an install's delegation, which `ensure`
    // makes only when none is published to the account.
    let file = directory(&path, &[0, uid])?;
    if file.metadata()?.dev() != parent.metadata()?.dev() {
        return Err(invalid("application cgroup directory crosses a mount"));
    }
    Ok(file)
}

fn assign(file: &File, uid: u32) -> io::Result<()> {
    std::os::unix::fs::fchown(file, Some(uid), Some(uid))?;
    let metadata = file.metadata()?;
    if metadata.uid() != uid || metadata.gid() != uid {
        return Err(invalid("application cgroup ownership did not read back"));
    }
    Ok(())
}

/// The account td-app's runtime verbs run as (`flathub_app::RUNTIME_UID`),
/// and the delegation td-login places it in; the recipes hold the crates
/// to one value.
const RUNTIME_UID: u32 = 998;
const RUNTIME_DELEGATION: &str = "td-runtimes";

/// The immutable account and durable reservation must already be validated.
/// Startup precedes every human/app process; this never repairs a live tree.
pub(crate) fn prepare(admission: &crate::allocation::Alloc, uid: u32) -> Result<(), String> {
    if !APPLICATION_UIDS.contains(&uid) {
        return Err(
            crate::allocation::string_in(admission, "invalid application runtime uid")
                .unwrap_or_default(),
        );
    }
    let name = delegation(uid).ok_or_else(|| {
        crate::allocation::string_in(admission, "invalid application runtime uid")
            .unwrap_or_default()
    })?;
    let mut storage = [0; 32];
    let name = crate::account_component(&mut storage, name).map_err(|error| {
        crate::allocation::format_in(admission, format_args!("format cgroup name: {error}"))
            .unwrap_or_default()
    })?;
    delegate(name, uid, "application", false).map_err(|error| {
        crate::allocation::format_in(
            admission,
            format_args!("prepare application uid {uid} cgroup: {error}"),
        )
        .unwrap_or_default()
    })?;
    crate::principal_store::prepare_application_runtime(uid).map_err(|error| {
        crate::allocation::format_in(
            admission,
            format_args!("prepare application uid {uid} runtime: {error}"),
        )
        .unwrap_or_default()
    })
}

/// An account allocated while the session runs, an application's at its
/// install or a sandbox's when root asks for it: its delegation
/// (`td-app-UID` or `td-workload-UID`) only when absent (or an interrupted
/// root-owned creation), never again over a delegated one, which a running
/// instance populates and `delegate` would refuse; then an application's
/// runtime directory, which `prepare` already completes or accepts. A
/// sandbox gets none: td-login sets no `XDG_RUNTIME_DIR` and a workspace jail
/// binds nothing of `/run`. A `fresh` account, whose ledger row this
/// allocation added, refuses a cgroup or runtime directory it already owns,
/// as a defence: allocation avoided every uid with either. A retry, the row
/// already published, completes root's interrupted creation. The caller
/// holds the principal lock.
pub(crate) fn ensure(
    admission: &crate::allocation::Alloc,
    uid: u32,
    fresh: bool,
    kind: Kind,
) -> Result<(), String> {
    let name = delegation(uid).ok_or_else(|| {
        crate::allocation::string_in(admission, "invalid workload account uid").unwrap_or_default()
    })?;
    let mut storage = [0; 32];
    let name = crate::account_component(&mut storage, name).map_err(|error| {
        crate::allocation::format_in(admission, format_args!("format cgroup name: {error}"))
            .unwrap_or_default()
    })?;
    let found = delegated(name).map_err(|error| {
        crate::allocation::format_in(admission, format_args!("inspect {name}: {error}"))
            .unwrap_or_default()
    })?;
    let runtime = crate::principal_store::application_runtime_owner(uid)?;
    let steps = ensure_steps(admission, uid, fresh, found, runtime)?;
    let label = steps.label;
    let sandbox = kind == Kind::Sandbox;
    let delegated = if steps.delegate {
        delegate(name, uid, label, sandbox)
    } else {
        hierarchy()
            .and_then(|hierarchy| directory(&at(&hierarchy, name), &[uid]))
            .and_then(|app| {
                complete(&at(&app, "."), uid, sandbox, |leaf| {
                    prepare_leaf(&app, leaf, uid)
                })
            })
    };
    delegated.map_err(|error| {
        crate::allocation::format_in(
            admission,
            format_args!("prepare {label} uid {uid} cgroup: {error}"),
        )
        .unwrap_or_default()
    })?;
    if steps.runtime {
        crate::principal_store::prepare_application_runtime(uid).map_err(|error| {
            crate::allocation::format_in(
                admission,
                format_args!("prepare {label} uid {uid} runtime: {error}"),
            )
            .unwrap_or_default()
        })?;
    }
    Ok(())
}

/// What `ensure` does for one account.
#[derive(Debug, PartialEq, Eq)]
struct Steps {
    /// The account's kind as errors name it.
    label: &'static str,
    /// Whether its delegation is still to be made.
    delegate: bool,
    /// Whether its `/run/user/UID` is made or completed: an application's
    /// only.
    runtime: bool,
}

/// `ensure`'s decision for `uid`, from the owners of its delegation and its
/// `/run/user/UID` as found. A delegation published to `uid` is not made
/// again, since `delegate` assigns the cgroup to the account only as its
/// last step; `ensure` gives it the leaves it lacks. The runtime directory is judged for a sandbox's account too, though
/// none is made for it, as a defence: a fresh account refuses one it owns,
/// and any account one of another owner, which allocation avoided.
fn ensure_steps(
    admission: &crate::allocation::Alloc,
    uid: u32,
    fresh: bool,
    delegation: Option<(u32, u32)>,
    runtime: Option<(u32, u32)>,
) -> Result<Steps, String> {
    let label = if APPLICATION_UIDS.contains(&uid) {
        "application"
    } else if WORKLOAD_UIDS.contains(&uid) {
        "workload account"
    } else {
        return Err(
            crate::allocation::string_in(admission, "invalid workload account uid")
                .unwrap_or_default(),
        );
    };
    pending(runtime, uid, fresh).map_err(|error| {
        crate::allocation::format_in(admission, format_args!("/run/user/{uid}: {error}"))
            .unwrap_or_default()
    })?;
    let delegate = pending(delegation, uid, fresh).map_err(|error| {
        crate::allocation::format_in(admission, format_args!("{label} cgroup: {error}"))
            .unwrap_or_default()
    })?;
    Ok(Steps {
        label,
        delegate,
        runtime: label == "application",
    })
}

/// Whether `found`, the owner of an account's existing directory, still
/// needs preparing: an absent one or root's interrupted creation does; one
/// already published to `uid` does not, unless the account is `fresh`,
/// whose leftover it refuses; any other owner refuses.
fn pending(found: Option<(u32, u32)>, uid: u32, fresh: bool) -> Result<bool, &'static str> {
    match found {
        None | Some((0, 0)) => Ok(true),
        Some(owner) if owner == (uid, uid) && !fresh => Ok(false),
        Some(owner) if owner == (uid, uid) => Err("a new account's directory already exists"),
        Some(_) => Err("belongs to another account"),
    }
}

/// The uid of every `td-app-UID` and `td-workload-UID` cgroup at the
/// unified root, whoever owns it: an allocation's new row avoids each.
pub(crate) fn delegated_uids() -> Result<BTreeSet<u32>, String> {
    let hierarchy = hierarchy().map_err(|error| format!("open the cgroup hierarchy: {error}"))?;
    delegations_in(&at(&hierarchy, "."))
}

/// The uids `delegated_uids` reads from the hierarchy `root`.
fn delegations_in(root: &Path) -> Result<BTreeSet<u32>, String> {
    let mut uids = BTreeSet::new();
    for prefix in [APPLICATION_DELEGATION_PREFIX, WORKLOAD_DELEGATION_PREFIX] {
        crate::principal_store::uid_entries(root, prefix, &mut uids)?;
    }
    Ok(uids)
}

/// Whether nothing of a deleted sandbox's account is alive: no process
/// runs as it, no mount names it and it has no runtime directory. Its
/// cgroup, empty since the deletion, is then removed, which the kernel
/// refuses while it holds a process. The processes and mounts are read
/// once, at the first account asked for.
pub(crate) fn idle_accounts() -> impl FnMut(u32) -> Result<bool, String> {
    let read = || -> Result<(BTreeSet<u32>, String), String> {
        Ok((
            process_uids(Path::new("/proc"))
                .map_err(|error| format!("list the running accounts: {error}"))?,
            File::open("/proc/self/mountinfo")
                .and_then(|file| bounded(file, MOUNT_LIMIT))
                .map_err(|error| format!("read the mounts: {error}"))?,
        ))
    };
    let mut alive = None;
    move |uid| {
        let (running, mounts) = alive
            .get_or_insert_with(read)
            .as_ref()
            .map_err(String::clone)?;
        let name = delegation(uid).ok_or("invalid workload account uid")?;
        let name = name.to_string();
        if running.contains(&uid)
            || mounts_name(mounts, uid, &name)
            || crate::principal_store::application_runtime_owner(uid)?.is_some()
        {
            return Ok(false);
        }
        let hierarchy =
            hierarchy().map_err(|error| format!("open the cgroup hierarchy: {error}"))?;
        Ok(remove_empty(&at(&hierarchy, &name)))
    }
}

/// Every uid, real, effective, saved and filesystem, a process holds.
fn process_uids(proc: &Path) -> io::Result<BTreeSet<u32>> {
    let mut uids = BTreeSet::new();
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name
            .as_encoded_bytes()
            .iter()
            .all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        let status = match File::open(entry.path().join("status")) {
            Ok(file) => bounded(file, 64 * 1024),
            Err(error) => Err(error),
        };
        // One that ended meanwhile holds nothing.
        let status = match status {
            Ok(status) => status,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(NO_SUCH_PROCESS) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        let held = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .ok_or_else(|| invalid("a process names no uid"))?;
        for uid in held.split_ascii_whitespace() {
            uids.insert(uid.parse().map_err(|_| invalid("a process's uid"))?);
        }
    }
    Ok(uids)
}

/// Whether a mount's source or mount point has the account's uid or
/// delegation among its names.
fn mounts_name(mountinfo: &str, uid: u32, delegation: &str) -> bool {
    let uid = uid.to_string();
    mountinfo.lines().any(|line| {
        line.split_ascii_whitespace().any(|field| {
            field
                .split('/')
                .skip(1)
                .any(|name| name == uid || name == delegation)
        })
    })
}

/// The leaves of a delegation.
fn leaves(sandbox: bool) -> &'static [&'static str] {
    if sandbox {
        &["session", "builders"]
    } else {
        &["session"]
    }
}

/// Removes the cgroup at `path` with the leaves a delegation has. False
/// when it stays, whole: a process or another cgroup is in it.
fn remove_empty(path: &Path) -> bool {
    let absent = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    if fs::symlink_metadata(path).is_err_and(|error| absent(&error)) {
        return true;
    }
    if !holds_nothing(path).unwrap_or(false) {
        return false;
    }
    for leaf in leaves(true) {
        if fs::remove_dir(path.join(leaf)).is_err_and(|error| !absent(&error)) {
            return false;
        }
    }
    fs::remove_dir(path).is_ok()
}

/// Whether the cgroup at `path` has no process below it and no cgroup but
/// its own leaves, themselves without one.
fn holds_nothing(path: &Path) -> io::Result<bool> {
    match File::open(path.join("cgroup.events")) {
        Ok(events) => {
            if !bounded(events, CONTROL_LIMIT)?
                .lines()
                .any(|line| line == "populated 0")
            {
                return Ok(false);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if !leaves(true).iter().any(|leaf| entry.file_name() == *leaf) {
            return Ok(false);
        }
        for below in fs::read_dir(entry.path())? {
            if below?.file_type()?.is_dir() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Makes again, by `make`, each leaf of the published delegation `app` that
/// is absent or whose preparation stopped: `prepare_leaf` gives `uid` its
/// `cgroup.procs` last. A leaf in use is whole.
fn complete(
    app: &Path,
    uid: u32,
    sandbox: bool,
    mut make: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    for leaf in leaves(sandbox) {
        match fs::symlink_metadata(app.join(leaf).join("cgroup.procs")) {
            Ok(procs) if procs.uid() == uid => {}
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => make(leaf)?,
        }
    }
    Ok(())
}

/// The owner of the unified hierarchy's child `name`, if there is one.
fn delegated(name: &str) -> io::Result<Option<(u32, u32)>> {
    child_owner(&hierarchy()?, name)
}

/// The owner of `parent`'s child directory `name`, unfollowed and on
/// `parent`'s filesystem, if there is one.
fn child_owner(parent: &File, name: &str) -> io::Result<Option<(u32, u32)>> {
    match fs::symlink_metadata(at(parent, name)) {
        Ok(metadata) if metadata.is_dir() && metadata.dev() == parent.metadata()?.dev() => {
            Ok(Some((metadata.uid(), metadata.gid())))
        }
        Ok(_) => Err(invalid(
            "application cgroup is not a directory of the hierarchy",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The runtime account's delegation, so td-app fetching a runtime runs in
/// a cgroup of its own rather than in root's request's. Like an
/// application's, it is prepared at sysinit, before anything runs as the
/// account.
pub(crate) fn prepare_runtime_account() -> Result<(), String> {
    delegate(RUNTIME_DELEGATION, RUNTIME_UID, "runtime account", false)
        .map_err(|error| format!("prepare runtime account cgroup: {error}"))
}

/// The root-owned unified hierarchy at `/sys/fs/cgroup`, once mountinfo
/// shows it is the one writable cgroup2 root.
fn hierarchy() -> io::Result<File> {
    let mut hierarchy = directory(Path::new("/"), &[0])?;
    for component in ["sys", "fs", "cgroup"] {
        hierarchy = directory(&at(&hierarchy, component), &[0])?;
    }
    require_mount(
        &bounded(File::open("/proc/self/mountinfo")?, MOUNT_LIMIT)?,
        hierarchy.metadata()?.dev(),
    )?;
    Ok(hierarchy)
}

/// An empty domain cgroup `name` below the root, delegated to `uid`, with
/// a root-owned `session` leaf whose membership files `uid` writes.
fn delegate(name: &str, uid: u32, kind: &str, sandbox: bool) -> io::Result<()> {
    let hierarchy = hierarchy()?;
    require_controllers(&read(&hierarchy, "cgroup.controllers", 0)?)?;
    // td-svc enables these before firstboot. Failure withholds enrollment;
    // this preparation never alters the system's top-level delegation.
    require_controllers(&read(&hierarchy, "cgroup.subtree_control", 0)?)?;
    let app = create(&hierarchy, name, uid)?;
    if read(&app, "cgroup.type", uid)? != "domain"
        || !read(&app, "cgroup.procs", uid)?.is_empty()
        || !read(&app, "cgroup.threads", uid)?.is_empty()
    {
        return Err(invalid(&format!(
            "{kind} delegation must be an empty domain cgroup"
        )));
    }
    if !read(&app, "cgroup.events", uid)?
        .lines()
        .any(|line| line == "populated 0")
    {
        return Err(invalid(&format!(
            "{kind} delegation has live descendant processes"
        )));
    }
    let available = read(&app, "cgroup.controllers", uid)?;
    require_controllers(&available)?;
    let io = sandbox && has_io(&available);
    let request = if io {
        "+cpu +memory +pids +io\n"
    } else {
        "+cpu +memory +pids\n"
    };
    write(&app, "cgroup.subtree_control", request, uid)?;
    let active = read(&app, "cgroup.subtree_control", uid)?;
    require_controllers(&active)?;
    if io && !has_io(&active) {
        return Err(invalid("sandbox io controller did not read back"));
    }
    for leaf in leaves(sandbox) {
        prepare_leaf(&app, leaf, uid)?;
    }
    for name in ["cgroup.procs", "cgroup.subtree_control", "cgroup.threads"] {
        assign(&control(&app, name, false, uid)?, uid)?;
    }
    // Delegate the directory only after controllers and ownership read back.
    assign(&app, uid)
}

fn has_io(controllers: &str) -> bool {
    controllers
        .split_ascii_whitespace()
        .any(|word| word == "io")
}

fn prepare_leaf(app: &File, name: &str, uid: u32) -> io::Result<()> {
    let leaf = create(app, name, 0)?;
    if read(&leaf, "cgroup.type", 0)? != "domain"
        || !read(&leaf, "cgroup.procs", uid)?.is_empty()
        || !read(&leaf, "cgroup.threads", uid)?.is_empty()
        || !read(&leaf, "cgroup.subtree_control", 0)?.is_empty()
    {
        return Err(invalid(&format!(
            "{name} must be an empty domain leaf before startup"
        )));
    }
    assign(&leaf, 0)?;
    if name == "session" {
        assign(&control(&leaf, "cgroup.threads", false, uid)?, uid)?;
    }
    // Last: `complete` takes it for the sign of a whole leaf.
    assign(&control(&leaf, "cgroup.procs", false, uid)?, uid)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn a_live_account_is_found_by_its_processes_mounts_and_cgroup() {
        let temp = td_fs::TempDir::new("td-idle-account").unwrap();
        let proc = temp.path().join("proc");
        for (name, status) in [
            ("1", "Name:\tinit\nUid:\t0\t0\t0\t0\n"),
            ("77", "Name:\tsh\nUid:\t1000\t98304\t98305\t98306\n"),
            ("self", "no process\n"),
        ] {
            fs::create_dir_all(proc.join(name)).unwrap();
            fs::write(proc.join(name).join("status"), status).unwrap();
        }
        // One that ended after the listing.
        fs::create_dir(proc.join("78")).unwrap();
        assert_eq!(
            process_uids(&proc).unwrap(),
            BTreeSet::from([0, 1000, 98304, 98305, 98306])
        );
        fs::write(proc.join("78").join("status"), "Name:\tsh\n").unwrap();
        assert!(process_uids(&proc).is_err());

        let mounts = "98304 1 0:98304 / /var rw - btrfs /dev/x rw\n40 1 0:5 / /var/lib/td/grant-views/98305/0 rw - btrfs /dev/x rw\n41 1 0:6 /td-workload-98306/session /mnt rw - cgroup2 c rw\n";
        for (uid, named) in [(98304, false), (98305, true), (98306, true), (9830, false)] {
            let name = delegation(98304.max(uid)).unwrap().to_string();
            assert_eq!(mounts_name(mounts, uid, &name), named, "{uid}");
        }

        let cgroup = temp.path().join("cgroup");
        assert!(remove_empty(&cgroup), "none is nothing left");
        for leaf in ["session", "builders"] {
            fs::create_dir_all(cgroup.join(leaf)).unwrap();
        }
        assert!(remove_empty(&cgroup) && !cgroup.exists());
        temp.cleanup().unwrap();
    }

    /// A delegation that stays keeps its leaves, whatever keeps it, so the
    /// account can still start.
    #[test]
    fn a_delegation_is_removed_whole_or_not_at_all() {
        let temp = td_fs::TempDir::new("td-idle-delegation").unwrap();
        let cgroup = temp.path().join("cgroup");
        for leaf in leaves(true) {
            fs::create_dir_all(cgroup.join(leaf)).unwrap();
        }
        let whole = || leaves(true).iter().all(|leaf| cgroup.join(leaf).is_dir());
        for nested in ["nested", "session/nested", "builders/nested"] {
            fs::create_dir(cgroup.join(nested)).unwrap();
            assert!(!remove_empty(&cgroup) && whole(), "{nested}");
            fs::remove_dir(cgroup.join(nested)).unwrap();
        }
        let events = cgroup.join("cgroup.events");
        for text in ["populated 1\nfrozen 0\n", ""] {
            fs::write(&events, text).unwrap();
            assert!(!remove_empty(&cgroup) && whole(), "{text}");
        }
        fs::remove_file(events).unwrap();
        assert!(remove_empty(&cgroup) && !cgroup.exists());
        temp.cleanup().unwrap();
    }

    /// Whatever took a leaf of a published delegation away, or stopped its
    /// preparation, the next preparation makes that leaf and no other.
    #[test]
    fn a_published_delegation_gets_its_missing_leaves_again() {
        let temp = td_fs::TempDir::new("td-delegation-leaves").unwrap();
        let app = temp.path();
        let uid = fs::metadata(app).unwrap().uid();
        let completed = |uid, sandbox| {
            let mut made = Vec::new();
            complete(app, uid, sandbox, |leaf| {
                made.push(leaf.to_string());
                fs::create_dir_all(app.join(leaf))?;
                fs::write(app.join(leaf).join("cgroup.procs"), "")
            })
            .unwrap();
            made
        };
        assert_eq!(completed(uid, false), ["session"]);
        assert_eq!(completed(uid, true), ["builders"]);
        assert!(completed(uid, true).is_empty());
        for leaf in leaves(true) {
            fs::remove_dir_all(app.join(leaf)).unwrap();
            assert_eq!(completed(uid, true), [*leaf]);
            // Made, but its membership file not yet the account's.
            fs::remove_file(app.join(leaf).join("cgroup.procs")).unwrap();
            assert_eq!(completed(uid, true), [*leaf]);
        }
        assert_eq!(completed(uid + 1, true), leaves(true));
        temp.cleanup().unwrap();
    }

    #[test]
    fn optional_io_is_a_whole_controller_name() {
        assert!(has_io("cpu io memory pids\n"));
        assert!(!has_io("cpu blkio memory pids"));
        assert!(!has_io("cpu memory pids"));
    }

    #[test]
    fn mount_admission_requires_one_writable_unified_root() {
        let valid = "42 10 0:21 / /sys/fs/cgroup rw,nosuid,nodev,noexec - cgroup2 cgroup rw\n";
        require_mount(valid, 21).unwrap();
        assert!(require_mount(valid, 22).is_err());
        // Linux's noncontiguous dev_t layout includes high major/minor bits.
        let high = valid.replace("0:21", "703710:305419896");
        require_mount(&high, 0xab123456cde78).unwrap();
        for wrong in [
            valid.replace(" - cgroup2 ", " - tmpfs "),
            valid.replace(" / /sys", " /delegated /sys"),
            valid.replace(" rw,nosuid", " ro,nosuid"),
            format!("{valid}{valid}"),
            String::new(),
            "malformed".into(),
        ] {
            assert!(require_mount(&wrong, 21).is_err(), "{wrong}");
        }
    }

    #[test]
    fn controllers_are_whole_words_and_all_three_are_required() {
        require_controllers("memory pids cpu io").unwrap();
        for wrong in [
            "",
            "cpu memory",
            "cpuset memory pids",
            "cpu memory pids_extra",
        ] {
            assert!(require_controllers(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn invalid_runtime_requests_and_owner_conflicts_use_the_operation_allowance() {
        (|| {
            for attempts in 0..16 {
                let policy = || crate::allocation::Alloc::new(attempts);
                let wrong_uid = prepare(&policy(), 0).unwrap_err();
                let wrong_account = ensure(&policy(), 0, true, Kind::Application).unwrap_err();
                let foreign = Some((1000, 1000));
                let cgroup = ensure_steps(&policy(), 98304, false, foreign, None).unwrap_err();
                let runtime = ensure_steps(&policy(), 66560, false, None, foreign).unwrap_err();
                assert!(ensure_steps(&policy(), 98304, false, None, None).is_ok());
                let values = [
                    (wrong_uid, "invalid application runtime uid"),
                    (wrong_account, "invalid workload account uid"),
                    (
                        cgroup,
                        "workload account cgroup: belongs to another account",
                    ),
                    (runtime, "/run/user/66560: belongs to another account"),
                ];
                for (error, expected) in &values {
                    assert!(error.is_empty() || error == expected);
                    if attempts == 0 {
                        assert!(error.is_empty());
                    }
                }
                if values.iter().all(|(error, _)| !error.is_empty()) {
                    return;
                }
            }
            panic!("runtime diagnostics never admitted");
        })();
    }

    /// Boot prepares only applications; an allocation prepares an
    /// application's or a sandbox's, nothing outside the ledger's ranges.
    #[test]
    fn non_application_ids_refuse_before_any_filesystem_access() {
        for uid in [0, 991, 1000, 65533, 65534, 65535, 2147483648, u32::MAX] {
            assert_eq!(
                prepare(&crate::TEST_ADMISSION, uid).unwrap_err(),
                "invalid application runtime uid"
            );
            for fresh in [false, true] {
                assert_eq!(
                    ensure(&crate::TEST_ADMISSION, uid, fresh, Kind::Sandbox).unwrap_err(),
                    "invalid workload account uid"
                );
            }
        }
        for uid in [98304, 131071, 131072, 163839] {
            assert_eq!(
                prepare(&crate::TEST_ADMISSION, uid).unwrap_err(),
                "invalid application runtime uid"
            );
        }
        assert!(ensure(&crate::TEST_ADMISSION, 163840, true, Kind::Sandbox).is_err());
    }

    /// A sandbox's account is delegated as an application's is, under the
    /// same fresh and owner rules, but never given a `/run/user/UID`; one
    /// it owns still refuses a fresh account, and another's any account.
    #[test]
    fn a_workload_account_is_delegated_but_gets_no_runtime_directory() {
        let (app, sandbox) = (66560, 98304);
        let mine = |uid: u32| Some((uid, uid));
        for fresh in [false, true] {
            assert_eq!(
                ensure_steps(
                    &crate::allocation::Alloc::UNLIMITED,
                    sandbox,
                    fresh,
                    None,
                    None
                )
                .unwrap(),
                Steps {
                    label: "workload account",
                    delegate: true,
                    runtime: false
                }
            );
            assert_eq!(
                ensure_steps(&crate::allocation::Alloc::UNLIMITED, app, fresh, None, None).unwrap(),
                Steps {
                    label: "application",
                    delegate: true,
                    runtime: true
                }
            );
            for uid in [app, sandbox] {
                // Root's interrupted creation is completed.
                assert!(
                    ensure_steps(
                        &crate::allocation::Alloc::UNLIMITED,
                        uid,
                        fresh,
                        Some((0, 0)),
                        Some((0, 0))
                    )
                    .unwrap()
                    .delegate
                );
                // Another account's directory refuses.
                assert!(ensure_steps(
                    &crate::allocation::Alloc::UNLIMITED,
                    uid,
                    fresh,
                    Some((1000, 1000)),
                    None
                )
                .is_err());
                assert!(ensure_steps(
                    &crate::allocation::Alloc::UNLIMITED,
                    uid,
                    fresh,
                    None,
                    Some((1000, 1000))
                )
                .is_err());
            }
        }
        // A published delegation is kept on a retry, and refused as a new
        // account's leftover, as is a runtime directory it owns.
        assert!(
            !ensure_steps(
                &crate::allocation::Alloc::UNLIMITED,
                sandbox,
                false,
                mine(sandbox),
                mine(sandbox)
            )
            .unwrap()
            .delegate
        );
        assert!(ensure_steps(
            &crate::allocation::Alloc::UNLIMITED,
            sandbox,
            true,
            mine(sandbox),
            None
        )
        .is_err());
        assert!(ensure_steps(
            &crate::allocation::Alloc::UNLIMITED,
            sandbox,
            true,
            None,
            mine(sandbox)
        )
        .is_err());
        for uid in [0, 1000, 65535, 163840, u32::MAX] {
            assert!(
                ensure_steps(&crate::allocation::Alloc::UNLIMITED, uid, false, None, None).is_err(),
                "{uid}"
            );
        }
    }

    /// An allocation avoids every leftover delegation, an application's or
    /// a sandbox's or workspace's, named canonically after its prefix.
    #[test]
    fn leftover_delegations_of_either_kind_are_listed() {
        let temp = td_fs::TempDir::new("td-account-cgroups").unwrap();
        for name in [
            "td-app-66560",
            "td-workload-98304",
            "td-workload-098305",
            "td-workload-",
            "td-workloads-98306",
            "td-user-1000",
            "td-runtimes",
            "98307",
        ] {
            fs::create_dir(temp.path().join(name)).unwrap();
        }
        assert_eq!(
            delegations_in(temp.path()).unwrap(),
            BTreeSet::from([66560, 98304])
        );
    }

    /// An install while the application runs must not delegate its
    /// populated cgroup again: a published delegation is kept as it is. A
    /// new row's account refuses one it already owns; a retry completes
    /// root's interrupted creation.
    #[test]
    fn an_install_prepares_only_an_absent_or_interrupted_directory() {
        for fresh in [false, true] {
            assert!(pending(None, 66560, fresh).unwrap());
            assert!(pending(Some((0, 0)), 66560, fresh).unwrap());
            for owner in [(65536, 65536), (66560, 0), (0, 66560), (1000, 1000)] {
                assert!(pending(Some(owner), 66560, fresh).is_err(), "{owner:?}");
            }
        }
        assert!(!pending(Some((66560, 66560)), 66560, false).unwrap());
        assert!(pending(Some((66560, 66560)), 66560, true).is_err());
    }

    /// The owner `ensure` decides on is read without following a link.
    #[test]
    fn a_childs_owner_is_read_unfollowed() {
        let temp = td_fs::TempDir::new("td-app-cgroup").unwrap();
        let parent = OpenOptions::new()
            .read(true)
            .custom_flags(NOFOLLOW | DIRECTORY)
            .open(temp.path())
            .unwrap();
        assert_eq!(child_owner(&parent, "td-app-66560").unwrap(), None);
        fs::create_dir(temp.path().join("td-app-66560")).unwrap();
        let metadata = fs::metadata(temp.path().join("td-app-66560")).unwrap();
        assert_eq!(
            child_owner(&parent, "td-app-66560").unwrap(),
            Some((metadata.uid(), metadata.gid()))
        );
        std::os::unix::fs::symlink("td-app-66560", temp.path().join("td-app-66561")).unwrap();
        fs::write(temp.path().join("td-app-66562"), b"").unwrap();
        for name in ["td-app-66561", "td-app-66562"] {
            assert!(child_owner(&parent, name).is_err(), "{name}");
        }
    }
}
