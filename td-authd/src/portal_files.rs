//! Root preparation of the portal's read-only home and Downloads views
//! and its writable view of each file handler's handoff directory.

use crate::mount_sys::ViewAccess;
use crate::workload_accounts::Kind;
use crate::{application, grant_views, launch, mount_sys};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const HUMAN: u32 = 1000;
const PORTAL: u32 = 991;
const VIEW: &str = "/var/td-portal-files/1000/Downloads";
/// The application FileChooser serves by URI, whose `/home/td/Downloads` the
/// portal's view pairs with, and the grant the pairing needs: its account's
/// row for the human's `Downloads`.
pub(crate) const FILE_CHOOSER_APPLICATION: &str = "firefox";
const FILE_CHOOSER_DIRECTORY: &str = "Downloads";
/// The directory in a handler's application home the portal writes the
/// files OpenURI.OpenFile hands it into: its read-only `~/Opened` grant.
const HANDOFF: &str = "Opened";
/// The handler whose view is prepared whatever the image's registry says:
/// Firefox, the one every image ships and the portal's default.
const ALWAYS_HANDED: &str = "firefox";
/// Each handler's application, its view's entry in the portal's session
/// directory, and that view: Firefox's, and td-pdf-view's (`pdf`).
const HANDOFFS: &[(&str, &str, &str)] = &[
    ("firefox", "Opened", "/var/td-portal-files/1000/Opened"),
    ("pdf", "Opened-pdf", "/var/td-portal-files/1000/Opened-pdf"),
];
const DEADLINE: Duration = Duration::from_secs(5);
const PORTAL_LOCK: &str = "portal-1000-downloads";
const MAX_MOUNTINFO: u64 = 1024 * 1024;
const DIRECTORY_FLAGS: i32 = 0x10000 | 0x20000;

pub(crate) fn pinned(parent: &File, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{}", parent.as_raw_fd(), name))
}

pub(crate) fn directory(path: &Path, owner: u32, trusted: bool) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY_FLAGS)
        .open(path)
        .map_err(|e| format!("open file-grant directory: {e}"))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_dir()
        || metadata.uid() != owner
        || metadata.gid() != owner
        || (trusted && metadata.mode() & 0o022 != 0)
    {
        return Err(format!(
            "file-grant directory {} has uid/gid {}/{} mode {:04o}; expected {owner}/{owner}{}",
            path.display(),
            metadata.uid(),
            metadata.gid(),
            metadata.mode() & 0o7777,
            if trusted {
                " without other writers"
            } else {
                ""
            },
        ));
    }
    Ok(file)
}

pub(crate) fn child(parent: &File, name: &str, owner: u32, trusted: bool) -> Result<File, String> {
    directory(&pinned(parent, name), owner, trusted)
}

pub(crate) fn ensure_root_child(parent: &File, name: &str) -> Result<File, String> {
    let created = match fs::DirBuilder::new()
        .mode(0o755)
        .create(pinned(parent, name))
    {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(format!("create file-grant directory: {e}")),
    };
    let directory = child(parent, name, 0, true)?;
    if created {
        directory
            .set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    if directory.metadata().map_err(|e| e.to_string())?.mode() & 0o7777 != 0o755 {
        return Err("file-grant directory must have mode 0755".into());
    }
    Ok(directory)
}

fn mount_options() -> Result<Option<String>, String> {
    mount_options_at(VIEW)
}

pub(crate) fn mount_options_at(view: &str) -> Result<Option<String>, String> {
    mount_options_for(&mount_table()?, view)
}

fn mount_table() -> Result<String, String> {
    let mut text = String::new();
    File::open("/proc/self/mountinfo")
        .map_err(|e| e.to_string())?
        .take(MAX_MOUNTINFO + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > MAX_MOUNTINFO {
        return Err("mount table exceeds file-grant bound".into());
    }
    Ok(text)
}

#[cfg(test)]
fn mount_options_from(text: &str) -> Result<Option<String>, String> {
    mount_options_for(text, VIEW)
}

fn mount_options_for(text: &str, view: &str) -> Result<Option<String>, String> {
    let mut result = None;
    for line in text.lines() {
        let Some((left, _)) = line.split_once(" - ") else {
            return Err("malformed file-grant mount table".into());
        };
        let mut fields = left.split_ascii_whitespace();
        if fields.nth(4) == Some(view) {
            if result.is_some() {
                return Err("file-grant has stacked mounts".into());
            }
            result = Some(fields.next().ok_or("missing mount options")?.to_string());
        }
    }
    Ok(result)
}

fn require_view(source: &File, parent: &File, options: &str) -> Result<(), String> {
    for required in ["ro", "nosuid", "nodev", "noexec"] {
        if !options.split(',').any(|option| option == required) {
            return Err(format!("file-grant mount lacks {required}"));
        }
    }
    let source = source.metadata().map_err(|e| e.to_string())?;
    let view = child(parent, "Downloads", PORTAL, false)?;
    let view = view.metadata().map_err(|e| e.to_string())?;
    if source.dev() != view.dev() || source.ino() != view.ino() {
        return Err("file-grant no longer names the configured Downloads directory".into());
    }
    Ok(())
}

struct NamespaceChild(Child);

impl Drop for NamespaceChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn namespace() -> Result<File, String> {
    namespace_for(PORTAL)
}

/// A user namespace mapping filesystem human UID/GID 1000 to `uid`.
pub(crate) fn namespace_for(uid: u32) -> Result<File, String> {
    namespace_mapping(HUMAN, uid)
}

/// A user namespace mapping filesystem UID/GID `stored` to `seen`, the one
/// entry an idmapped view applies.
fn namespace_mapping(stored: u32, seen: u32) -> Result<File, String> {
    let (mut parent, child) = UnixStream::pair().map_err(|e| e.to_string())?;
    parent
        .set_read_timeout(Some(DEADLINE))
        .map_err(|e| e.to_string())?;
    parent
        .set_write_timeout(Some(DEADLINE))
        .map_err(|e| e.to_string())?;
    let mut child = NamespaceChild(
        Command::new("/bin/td-authd")
            .arg("portal-file-namespace")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(child)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("start portal mapping helper: {e}"))?,
    );
    let mut ready = [0];
    parent
        .read_exact(&mut ready)
        .map_err(|e| format!("portal mapping helper: {e}"))?;
    if ready != [1] {
        return Err("invalid portal mapping helper greeting".into());
    }
    // The unreaped direct child cannot have its PID reassigned. It waits on
    // this private endpoint and never delegates it or executes another image.
    let process = PathBuf::from(format!("/proc/{}", child.0.id()));
    let mapping = format!("{stored} {seen} 1\n");
    fs::write(process.join("uid_map"), &mapping).map_err(|e| e.to_string())?;
    fs::write(process.join("setgroups"), "deny\n").map_err(|e| e.to_string())?;
    fs::write(process.join("gid_map"), &mapping).map_err(|e| e.to_string())?;
    let namespace = File::open(process.join("ns/user")).map_err(|e| e.to_string())?;
    parent.write_all(&[2]).map_err(|e| e.to_string())?;
    parent.read_exact(&mut ready).map_err(|e| e.to_string())?;
    if ready != [3] || !child.0.wait().map_err(|e| e.to_string())?.success() {
        return Err("portal mapping helper did not finish successfully".into());
    }
    Ok(namespace)
}

pub(crate) fn namespace_helper() -> Result<(), String> {
    launch::require_launch_startup()?;
    let endpoint = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| e.to_string())?;
    let mut endpoint = UnixStream::from(endpoint);
    endpoint
        .set_read_timeout(Some(DEADLINE))
        .map_err(|e| e.to_string())?;
    endpoint
        .set_write_timeout(Some(DEADLINE))
        .map_err(|e| e.to_string())?;
    mount_sys::new_user_namespace().map_err(|e| format!("create portal mapping namespace: {e}"))?;
    endpoint.write_all(&[1]).map_err(|e| e.to_string())?;
    let mut finish = [0];
    endpoint
        .read_exact(&mut finish)
        .map_err(|e| e.to_string())?;
    if finish != [2] {
        return Err("invalid portal mapping helper completion".into());
    }
    endpoint.write_all(&[3]).map_err(|e| e.to_string())
}

/// Only the Downloads view follows Firefox's grant. Attempt both views
/// even if one is unavailable.
pub(crate) fn prepare() -> Result<(), String> {
    launch::require_launch_startup()?;
    let downloads = grant_views::read_table().and_then(|table| sync_downloads(&table));
    let root = directory(Path::new("/"), 0, true)?;
    let var = child(&root, "var", 0, true)?;
    let _lock = lock_view(&var)?;
    downloads.and(home_view(&var, true))
}

/// Root's lock on the portal's Downloads view, which the boot's preparation
/// and each Firefox launch both bring in line: a private file in root's
/// private lock directory, waited for within a deadline.
fn lock_view(var: &File) -> Result<crate::held_lock::HeldLock, String> {
    let lib = child(var, "lib", 0, true)?;
    let td = child(&lib, "td", 0, true)?;
    let tree = ensure_root_child(&td, crate::workload_grants::VIEW_ROOT_NAME)?;
    let locks = grant_views::private_directory(&tree, grant_views::LOCKS, (0, 0))?;
    grant_views::lock(&locks, PORTAL_LOCK, (0, 0), DEADLINE)
}

/// Whether `table` grants FileChooser's application the human's
/// `Downloads`, which is what makes the portal's view and the
/// application's `/home/td/Downloads` the same directory.
fn downloads_granted(table: &crate::workload_grants::Table) -> bool {
    table
        .directories(Kind::Application, FILE_CHOOSER_APPLICATION)
        .iter()
        .any(|directory| directory.path == FILE_CHOOSER_DIRECTORY)
}

/// The read-only Downloads view as `table` has it: present, and showing
/// the human's present `Downloads`, while FileChooser's application holds
/// a grant of it; released otherwise, so FileChooser refuses. A view of a
/// renamed or replaced directory is released and published again, and a
/// directory on a mount stacked over the human's home is refused.
pub(crate) fn sync_downloads(table: &crate::workload_grants::Table) -> Result<(), String> {
    let root = directory(Path::new("/"), 0, true)?;
    let var = child(&root, "var", 0, true)?;
    let _lock = lock_view(&var)?;
    let home = child(&var, "home", 0, true)?;
    let account = crate::primary_account::load().map_err(|error| error.to_string())?;
    let human = child(&home, account.name(), HUMAN, true)?;
    let source = if downloads_granted(table) {
        grant_views::human_directory(&human, FILE_CHOOSER_DIRECTORY, (HUMAN, HUMAN))?
    } else {
        None
    };
    let Some(source) = source else {
        return release_view();
    };
    let grants = ensure_root_child(&var, "td-portal-files")?;
    let session = ensure_root_child(&grants, "1000")?;
    if let Ok(Some(options)) = mount_options() {
        if require_view(&source.file, &session, &options).is_ok() {
            return Ok(());
        }
    }
    // None, a stale one, or a stack of them: every one goes first.
    release_view()?;
    let target = ensure_root_child(&session, "Downloads")?;
    let namespace = namespace()?;
    let mount = mount_sys::clone_directory(source.file.as_fd()).map_err(|e| e.to_string())?;
    mount_sys::view_attributes(mount.as_fd(), namespace.as_fd(), ViewAccess::ReadOnly)
        .map_err(|e| e.to_string())?;
    mount_sys::publish(mount.as_fd(), target.as_fd()).map_err(|e| e.to_string())?;
    let options = mount_options()?.ok_or("published file-grant mount is missing")?;
    require_view(&source.file, &session, &options)
}

// Never expose the home before its covers are in place. Only root can
// enter the staging directory, even after an interrupted preparation.
const HOME: &str = "/var/td-portal-files/1000/home";
const STAGE: &str = "/var/td-portal-files/1000/.private/stage";
const RETIRED: &str = "/var/td-portal-files/1000/.private/retired";
/// What the covers' rows may take in the mount table. The bound is the
/// table's: every root program that reads one reads 1 MiB whole, and
/// `publish_home` leaves the other half. A cover is one row, its name escaped
/// to four bytes a byte at worst, so some 900 hidden directories fit, and 340
/// of the longest names there are; a home has some dozens.
const COVER_BYTES: usize = MAX_MOUNTINFO as usize / 2;
/// A cover's row without its name, some 300 bytes, rounded up.
const COVER_ROW: usize = 512;

fn home_error(error: impl std::fmt::Display) -> String {
    let admission = crate::allocation::Alloc::UNLIMITED;
    crate::message_in(&admission, format_args!("portal home: {error}"))
}

fn opened(parent: &File, name: &str) -> Result<File, String> {
    let mut storage = [0; 320];
    let path = crate::allocation::format_into(
        &mut storage,
        format_args!("/proc/self/fd/{}/{name}", parent.as_raw_fd()),
    )
    .map_err(|_| String::new())?;
    OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY_FLAGS)
        .open(path)
        .map_err(home_error)
}

fn cover_name(name: &str) -> bool {
    name.starts_with('.')
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name
            .chars()
            .any(|c| c.is_whitespace() && !matches!(c, ' ' | '\t' | '\n'))
}

fn cover_bytes(name: &str) -> usize {
    name.len().saturating_mul(4).saturating_add(COVER_ROW)
}

fn dot_directories(
    directory: &File,
    mut cover: impl FnMut(&File) -> Result<(), String>,
) -> Result<(), String> {
    let mount = grant_views::mount_id(directory)?;
    let mut left = COVER_BYTES;
    let mut storage = [0; 32];
    let path = crate::allocation::format_into(
        &mut storage,
        format_args!("/proc/self/fd/{}", directory.as_raw_fd()),
    )
    .map_err(|_| String::new())?;
    for entry in fs::read_dir(path).map_err(home_error)? {
        let entry = entry.map_err(home_error)?;
        let name = entry.file_name();
        if !name.as_encoded_bytes().starts_with(b".")
            || !entry.file_type().map_err(home_error)?.is_dir()
        {
            continue;
        }
        let name = name
            .to_str()
            .filter(|s| cover_name(s))
            .ok_or_else(|| home_error("unsupported hidden directory name"))?;
        left = left.checked_sub(cover_bytes(name)).ok_or_else(|| {
            home_error("the home folder has more hidden folders than the mount table holds: remove or move some, then restart")
        })?;
        let target = opened(directory, name)?;
        if grant_views::mount_id(&target)? != mount {
            return Err(home_error("unexpected mount below staged home"));
        }
        cover(&target)?;
    }
    Ok(())
}

fn read_only_view(source: &File, target: &File, ns: &File) -> Result<(), String> {
    let mount = mount_sys::clone_directory(source.as_fd()).map_err(home_error)?;
    mount_sys::view_attributes(mount.as_fd(), ns.as_fd(), ViewAccess::ReadOnly)
        .map_err(home_error)?;
    mount_sys::publish(mount.as_fd(), target.as_fd()).map_err(home_error)
}

fn move_view(source: &File, target: &File) -> Result<(), String> {
    mount_sys::publish(source.as_fd(), target.as_fd()).map_err(home_error)
}

// Unmount only fixed paths. Each cover moves there by its held descriptor,
// never by handing an entry from the person's home to the unmount applet.
fn release_stage(private: &File) -> Result<(), String> {
    grant_views::unmount_all(RETIRED)?;
    let text = mount_table()?;
    if mount_options_for(&text, STAGE)?.is_none() {
        return Ok(());
    }
    let staged = opened(private, "stage")?;
    let parent = grant_views::mount_id(&staged)?;
    let sink = ensure_root_child(private, "retired")?;
    for row in crate::mount_identity::mount_rows(&text).map_err(home_error)? {
        if row.parent != parent {
            continue;
        }
        let name = row
            .mountpoint
            .strip_prefix(STAGE)
            .ok()
            .and_then(Path::to_str)
            .filter(|name| cover_name(name))
            .ok_or_else(|| home_error("unexpected cover path"))?;
        let cover = opened(&staged, name)?;
        if grant_views::mount_id(&cover)? != row.id {
            return Err(home_error("unexpected home cover"));
        }
        move_view(&cover, &sink)?;
        drop(cover);
        unmount(RETIRED)?;
    }
    drop(staged);
    unmount(STAGE)?;
    Ok(())
}

fn release_home(session: &File, private: &File) -> Result<(), String> {
    release_stage(private)?;
    if mount_options_at(HOME)?.is_some() {
        let stage = ensure_root_child(private, "stage")?;
        move_view(&opened(session, "home")?, &stage)?;
        release_stage(private)?;
    }
    Ok(())
}

fn publish_home(var: &File, session: &File, private: &File) -> Result<(), String> {
    let homes = child(var, "home", 0, true)?;
    let account = crate::primary_account::load().map_err(home_error)?;
    let human = child(&homes, account.name(), HUMAN, true)?;
    let target = ensure_root_child(session, "home")?;
    let empty = ensure_root_child(private, "empty")?;
    if fs::read_dir(pinned(&empty, ""))
        .map_err(home_error)?
        .next()
        .is_some()
    {
        return Err(home_error("cover source is not empty"));
    }
    // Leave room in the bounded mount table for even escaped names.
    if mount_table()?.len() > (MAX_MOUNTINFO as usize).saturating_sub(COVER_BYTES) {
        return Err(home_error("insufficient mount table space"));
    }
    let stage = ensure_root_child(private, "stage")?;
    let ns = namespace()?;
    read_only_view(&human, &stage, &ns)?;
    let options = mount_options_at(STAGE)?.ok_or_else(|| home_error("staged mount is missing"))?;
    for flag in ["ro", "nodev", "nosuid", "noexec", "idmapped"] {
        if !options.split(',').any(|value| value == flag) {
            return Err(home_error("incomplete mount flags"));
        }
    }
    let staged = child(private, "stage", PORTAL, true)?;
    let source = human.metadata().map_err(home_error)?;
    let view = staged.metadata().map_err(home_error)?;
    if (source.dev(), source.ino()) != (view.dev(), view.ino()) {
        return Err(home_error("wrong staged source"));
    }
    dot_directories(&staged, |entry| read_only_view(&empty, entry, &ns))?;
    move_view(&staged, &target)
}

fn home_view(var: &File, prepare: bool) -> Result<(), String> {
    let grants = ensure_root_child(var, "td-portal-files")?;
    let session = ensure_root_child(&grants, "1000")?;
    let private = grant_views::private_directory(&session, ".private", (0, 0))?;
    release_home(&session, &private)?;
    if prepare {
        if let Err(error) = publish_home(var, &session, &private) {
            release_stage(&private)?;
            return Err(error);
        }
    }
    Ok(())
}

/// The supervisor calls this after all services stop and before unmounting /var.
pub(crate) fn release() -> Result<(), String> {
    launch::require_launch_startup()?;
    let root = directory(Path::new("/"), 0, true)?;
    let var = child(&root, "var", 0, true)?;
    let _lock = lock_view(&var)?;
    release_view().and(home_view(&var, false))
}

/// Unmounts every mount at the view, a stack included, until none remains.
fn release_view() -> Result<(), String> {
    grant_views::unmount_all(VIEW)
}

/// Unmounts the one mount at `path` through td-init's `/bin/umount` applet,
/// from `/`, with a cleared environment, null stdin and stdout and its
/// stderr tail quoted in a failure. No lazy detach or other fallback.
pub(crate) fn unmount(path: &str) -> Result<(), String> {
    let (status, mut umount) = crate::stderr_tail::status(
        Command::new("/bin/umount")
            .arg(path)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null()),
    )
    .map_err(|e| format!("start unmount of {path}: {e}"))?;
    if !status.success() {
        return Err(format!(
            "unmount of {path} failed: {status}{}",
            umount.said()
        ));
    }
    Ok(())
}

fn require_handoff_view(
    source: &File,
    parent: &File,
    target: &str,
    options: &str,
) -> Result<(), String> {
    for required in ["rw", "nosuid", "nodev", "noexec"] {
        if !options.split(',').any(|option| option == required) {
            return Err(format!("handoff mount lacks {required}"));
        }
    }
    let source = source.metadata().map_err(|e| e.to_string())?;
    let view = child(parent, target, PORTAL, false)?;
    let view = view.metadata().map_err(|e| e.to_string())?;
    if source.dev() != view.dev() || source.ino() != view.ino() {
        return Err("handoff view no longer names its application's handoff directory".into());
    }
    Ok(())
}

/// Exposes each handler's private `Opened` directory, created here at mode
/// 0700 under its application home, as the portal's writable view of it:
/// filesystem the application's UID/GID maps to portal 991, so what the
/// portal writes is the application's on disk and no other identity can
/// read it. `ALWAYS_HANDED`'s is always prepared, even when the image's
/// registry cannot be read; another handler's only once the registry
/// declares its application (td-pdf/DESIGN.md §8.5). Each handler is tried
/// whatever became of another's, and the first failure is returned.
pub(crate) fn prepare_handoff(
    admission: &dyn crate::allocation::Reservations,
) -> Result<(), String> {
    launch::require_launch_startup()?;
    let registry = crate::software::load_registry(admission);
    let handlers = prepared(registry.as_deref().unwrap_or_default());
    let views = each(handlers, |&(application, target, view)| {
        let uid = application::admitted_uid(admission, application)?;
        prepare_one(uid, target, view)
    });
    registry.and(views)
}

/// The handlers whose views are prepared, given the image's declared
/// applications: `ALWAYS_HANDED`'s always, another's once it is declared.
fn prepared(
    registry: &[String],
) -> impl Iterator<Item = &'static (&'static str, &'static str, &'static str)> + '_ {
    HANDOFFS.iter().filter(move |(application, _, _)| {
        *application == ALWAYS_HANDED || registry.iter().any(|name| name == application)
    })
}

/// Runs `step` on every item, one failing leaving the rest still tried,
/// and gives back the first failure.
fn each<T>(
    items: impl IntoIterator<Item = T>,
    mut step: impl FnMut(T) -> Result<(), String>,
) -> Result<(), String> {
    let mut first = Ok(());
    for item in items {
        let done = step(item);
        if first.is_ok() {
            first = done;
        }
    }
    first
}

/// Prepares one handler's handoff: `Opened` under the application home of
/// `uid`, published writable for the portal at `view`, the session
/// directory's entry `target`.
fn prepare_one(uid: u32, target: &str, view: &str) -> Result<(), String> {
    let root = directory(Path::new("/"), 0, true)?;
    let var = child(&root, "var", 0, true)?;
    let lib = child(&var, "lib", 0, true)?;
    let td = child(&lib, "td", 0, true)?;
    let applications = child(&td, "applications", 0, true)?;
    let home = child(&applications, &uid.to_string(), uid, true)?;
    if home.metadata().map_err(|e| e.to_string())?.mode() & 0o7777 != 0o700 {
        return Err("an application home must have mode 0700".into());
    }
    match fs::DirBuilder::new()
        .mode(0o700)
        .create(pinned(&home, HANDOFF))
    {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create handoff directory: {e}")),
    }
    // A root-owned directory is this operation's own creation, possibly
    // interrupted before its ownership changed: only an empty private one
    // is completed.
    let created = fs::symlink_metadata(pinned(&home, HANDOFF)).map_err(|e| e.to_string())?;
    if created.uid() == 0 {
        let created = child(&home, HANDOFF, 0, true)?;
        let mode = created.metadata().map_err(|e| e.to_string())?.mode() & 0o7777;
        if mode & !0o700 != 0
            || fs::read_dir(pinned(&created, ""))
                .map_err(|e| e.to_string())?
                .next()
                .is_some()
        {
            return Err("an interrupted handoff directory must be empty and private".into());
        }
        created
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        std::os::unix::fs::fchown(&created, Some(uid), Some(uid)).map_err(|e| e.to_string())?;
    }
    let source = child(&home, HANDOFF, uid, true)?;
    if source.metadata().map_err(|e| e.to_string())?.mode() & 0o7777 != 0o700 {
        return Err("a handoff directory must have mode 0700".into());
    }
    let grants = ensure_root_child(&var, "td-portal-files")?;
    let session = ensure_root_child(&grants, "1000")?;
    if let Some(options) = mount_options_at(view)? {
        return require_handoff_view(&source, &session, target, &options);
    }
    let destination = ensure_root_child(&session, target)?;
    let namespace = namespace_mapping(uid, PORTAL)?;
    let mount = mount_sys::clone_directory(source.as_fd()).map_err(|e| e.to_string())?;
    mount_sys::view_attributes(mount.as_fd(), namespace.as_fd(), ViewAccess::Writable)
        .map_err(|e| e.to_string())?;
    mount_sys::publish(mount.as_fd(), destination.as_fd()).map_err(|e| e.to_string())?;
    let options = mount_options_at(view)?.ok_or("published handoff mount is missing")?;
    require_handoff_view(&source, &session, target, &options)
}

/// The supervisor calls this after all services stop and before unmounting
/// /var: every handoff view prepared goes, each tried whatever became of
/// another's.
pub(crate) fn release_handoff() -> Result<(), String> {
    launch::require_launch_startup()?;
    each(HANDOFFS, |&(_, _, view)| release_handoff_view(view))
}

fn release_handoff_view(view: &str) -> Result<(), String> {
    if mount_options_at(view)?.is_none() {
        return Ok(());
    }
    unmount(view)?;
    if mount_options_at(view)?.is_some() {
        return Err("handoff mount remains after unmount".into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/portal_files.rs"]
mod tests;

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn application_mount_lookup_uses_its_exact_view_and_refuses_stacks() {
    let view = "/var/lib/td/grant-views/65537/0";
    let row = format!("7 1 0:1 / {view} rw,nosuid,nodev,noexec - btrfs none rw\n");
    assert_eq!(
        mount_options_for(&row, view).unwrap().as_deref(),
        Some("rw,nosuid,nodev,noexec")
    );
    assert!(mount_options_for(&row, "/var/lib/td/grant-views/65536/0")
        .unwrap()
        .is_none());
    assert!(mount_options_for(&format!("{row}{row}"), view).is_err());
}
