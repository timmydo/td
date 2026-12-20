#![forbid(unsafe_code)]

use std::env;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use td_vm::{
    sha256,
    template::{self, IMAGE, INITRD, KERNEL, MANIFEST},
};

#[allow(dead_code)]
#[path = "../term.rs"]
mod term;

#[path = "../vm_bridge.rs"]
mod vm_bridge;
#[path = "../vm_clipboard.rs"]
mod vm_clipboard;
#[path = "../../../td-compositor/src/vm_wire.rs"]
mod vm_wire;

#[path = "../vm_git_names.rs"]
mod vm_git_names;
#[path = "../vm_git_origin.rs"]
#[allow(dead_code)]
mod vm_git_origin;
#[path = "../vm_git_profile.rs"]
mod vm_git_profile;
#[path = "../vm_provision.rs"]
mod vm_provision;
#[path = "../vm_workspace.rs"]
mod vm_workspace;

type Result<T> = std::result::Result<T, String>;
const TABLE_HEADER: &str = "NAME                             STATE    ACCEL    TEMPLATE         CPU RAM MiB HOST MiB  CAP MiB";
const DISK_LEGEND: &str =
    "HOST: allocated disk; CAP: virtual capacity. Neither is guest free space.";
const HELP: &str = "td-vm: manage persistent graphical td instances

  td-vm                              open the TUI
  td-vm import TEMPLATE DIRECTORY     verify and copy a raw template
  td-vm templates
  td-vm remove-template TEMPLATE
  td-vm create-native NAME RAW_IMAGE     create a private copy for a headless KVM guest
  td-vm run-native NAME KERNEL INITRAMFS CMDLINE   run in foreground with serial on stdout
  td-vm create NAME TEMPLATE [CPUS MEMORY_MIB]
  td-vm create NAME TEMPLATE --branch BRANCH [CPUS MEMORY_MIB]
  td-vm list
  td-vm status NAME                  inspect guest execution and host space faults
  td-vm resume NAME                  resume a suspended or paused guest
  td-vm open NAME [--headless]         boot or reattach the Wayland viewer
  td-vm stop NAME                     request orderly guest poweroff
  td-vm stop NAME --force             cut power (guest work may be lost)
  td-vm delete NAME --yes             delete a stopped instance and its work
  td-vm logs NAME
  td-vm prune                        remove interrupted import/create staging
  td-vm clipboard put NAME            stdin text to guest selection
  td-vm clipboard get NAME            guest selection to stdout
  td-vm sharing NAME on|off           enable/disable explicit transfers
  td-vm feed NAME PORT|off            provision host feed endpoint
  td-vm bridge NAME                   query guest clipboard capability
  td-vm git-profile set FILE          save a host Git profile
  td-vm git-profile show              display configured profile
  td-vm git-profile check             authenticate registrar and verify origin
  td-vm workspace prepare NAME BRANCH save a private workspace plan
  td-vm workspace show NAME           inspect saved identity and Git profile
  td-vm workspace key NAME            request the guest-generated SSH public key
  td-vm workspace enroll NAME         enroll its Git key, branch and starting commit
  td-vm workspace clone NAME          provision its private guest clone and worktree
  td-vm workspace terminal NAME       open a terminal in its prepared task worktree

TD_VM_HOME defaults to ~/.local/share/td-vm. Launch requires KVM and td-vmm on PATH.
Use ./build-vm NAME to install a template from a clean checkout.
Open uses td-vmm-viewer on PATH unless --headless is given.
Clipboard and feed actions require a bridge-capable system image. Workspace
automatic provisioning on Open uses the updated image. Shut down from inside td;
Stop requests guest poweroff; --force explicitly cuts power.";

fn main() -> ExitCode {
    let result = td_alloc::Budget::new(usize::MAX)
        .map_err(|_| String::new())
        .and_then(|admission| run(admission, env::args().skip(1)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if e.is_empty() {
                eprintln!("td-vm: out of memory");
            } else {
                eprintln!("td-vm: {}", term::scrub_lines(&e));
            }
            ExitCode::FAILURE
        }
    }
}

fn run(admission: td_alloc::Budget, args: impl Iterator<Item = String>) -> Result<()> {
    let mut owned = Vec::new();
    for arg in args {
        td_alloc::push_in(&admission, &mut owned, arg).map_err(|_| String::new())?;
    }
    let args = owned;
    if matches!(
        args.first().map(String::as_str),
        Some("help" | "--help" | "-h")
    ) {
        println!("{HELP}");
        return Ok(());
    }
    let home = match env::var_os("TD_VM_HOME") {
        Some(path) => PathBuf::from(path),
        None => manager_path(
            &admission,
            Path::new(&env::var_os("HOME").ok_or("HOME is unset")?),
            &[".local/share/td-vm"],
        )?,
    };
    let mut words =
        td_alloc::with_capacity_in(&admission, args.len()).map_err(|_| String::new())?;
    for word in &args {
        td_alloc::push_in(&admission, &mut words, word.as_str()).map_err(|_| String::new())?;
    }
    let read_only = matches!(
        words.first(),
        Some(&"list" | &"templates" | &"logs" | &"status")
    ) || matches!(
        words.as_slice(),
        ["git-profile", "show" | "check"] | ["workspace", "show", _]
    );
    let manager = if read_only {
        if !home.exists() && matches!(words.as_slice(), ["list"] | ["templates"]) {
            println!("No managed instances or templates yet.");
            return Ok(());
        }
        Manager::existing(admission, &home)?
    } else {
        Manager::new(admission, &home)?
    };
    match words.as_slice() {
        [] => tui(&manager),
        ["git-profile", "set", file] => {
            let _lock = manager.lock("git-profile")?;
            vm_git_profile::configure(&manager.root, Path::new(file))?;
            println!("Git profile saved; run td-vm git-profile check to verify host setup");
            Ok(())
        }
        ["git-profile", "show"] => {
            let profile = vm_git_profile::load(&manager.root)?;
            println!("{}", term::scrub_lines(&profile.encode()));
            Ok(())
        }
        ["git-profile", "check"] => {
            let profile = vm_git_profile::load(&manager.root)?;
            let origin = profile.check()?;
            println!("Git profile {}: registrar authenticated; origin {} at main {}. Guest SSH and workspace readiness remain unverified.", profile.fingerprint(), origin.repository, origin.head);
            Ok(())
        }
        ["create-native", value, raw] => manager.create_native(value, Path::new(raw)),
        ["run-native", value, kernel, initrd, line] => {
            manager.run_native(value, kernel, initrd, line)
        }
        ["_prepare-home"] => io(
            td_fs::check_private_socket_parent(
                &manager.path(&manager.root, &["instances", "ctl"])?,
            ),
            "check VM socket directory",
        ),
        ["import", name, directory] => manager.import(name, Path::new(directory)),
        ["workspace", "prepare", name, branch] => {
            println!(
                "{}",
                term::scrub_lines(&manager.prepare_workspace(name, branch)?)
            );
            Ok(())
        }
        ["workspace", "enroll", name] => {
            println!("{}", term::scrub_lines(&manager.enroll_workspace(name)?));
            Ok(())
        }
        ["workspace", "clone", name] => {
            println!("{}", term::scrub_lines(&manager.clone_workspace(name)?));
            Ok(())
        }
        ["workspace", "terminal", name] => {
            println!("{}", term::scrub_lines(&manager.workspace_terminal(name)?));
            Ok(())
        }
        ["workspace", "key", name] => {
            println!("{}", manager.workspace_key(name)?);
            Ok(())
        }
        ["workspace", "show", name] => {
            println!("{}", term::scrub_lines(&manager.workspace(name)?));
            Ok(())
        }
        ["templates"] => manager.templates(),
        ["prune"] => manager.prune(),
        ["remove-template", name] => manager.remove_template(name),
        ["create", name, template] => manager.create(name, template, "4", "8192"),
        ["create", name, template, "--branch", branch, resources @ ..] => {
            let (cpus, memory) = match resources {
                [] => ("4", "8192"),
                [cpus, memory] => (*cpus, *memory),
                _ => {
                    return Err(
                        "create --branch needs either no resources or CPUS MEMORY_MIB".into(),
                    )
                }
            };
            manager.create_workspace(name, template, cpus, memory, Some(branch))
        }
        ["create", name, template, cpus, memory] => manager.create(name, template, cpus, memory),
        ["list"] => manager.list(),
        ["status", name] => {
            println!("{}", term::scrub_lines(&manager.status(name)?));
            Ok(())
        }
        ["resume", name] => {
            println!("{}", term::scrub_lines(&manager.resume(name)?));
            Ok(())
        }
        ["open" | "start", name] => manager.start(name, true),
        ["open" | "start", name, "--headless"] => manager.start(name, false),
        ["_supervise", name] => manager.supervise(name),
        ["stop", name] => {
            println!("{}", manager.poweroff(name)?);
            Ok(())
        }
        ["stop", name, "--force"] => manager.stop(name),
        ["clipboard", "put", name] => {
            let mut bytes = Vec::new();
            io(
                std::io::stdin()
                    .take((vm_wire::MAX_TEXT + 1) as u64)
                    .read_to_end(&mut bytes),
                "read clipboard input",
            )?;
            vm_wire::text(&bytes)?;
            manager.bridge(name, vm_wire::PUT, bytes).map(|_| ())
        }
        ["clipboard", "get", name] => {
            let bytes = manager.bridge(name, vm_wire::GET, Vec::new())?;
            vm_wire::text(&bytes)?;
            io(
                std::io::stdout().write_all(&bytes),
                "write clipboard output",
            )
        }
        ["sharing", name, mode @ ("on" | "off")] => manager.sharing(name, mode),
        ["feed", name, port] => manager.feed(name, port),
        ["bridge", name] => {
            let result = manager.bridge(name, vm_wire::SNAPSHOT, Vec::new())?;
            println!("{}", term::scrub_lines(&String::from_utf8_lossy(&result)));
            Ok(())
        }
        ["delete", name, "--yes"] => manager.delete(name),
        ["logs", name] => {
            println!("{}", term::scrub_lines(&manager.logs(name)?));
            Ok(())
        }
        _ => Err(format!("invalid arguments\n{HELP}")),
    }
}

fn name(value: &str) -> Result<&str> {
    if !template::valid_name(value) {
        return Err("names must be 1–32 lowercase letters, digits or hyphens, starting with a letter or digit".into());
    }
    Ok(value)
}

fn number(value: &str, low: u32, high: u32, label: &str) -> Result<u32> {
    let value = value
        .parse::<u32>()
        .map_err(|_| format!("invalid {label}"))?;
    if !(low..=high).contains(&value) {
        return Err(format!("{label} must be {low}–{high}"));
    }
    Ok(value)
}

fn io<T>(result: std::io::Result<T>, action: &str) -> Result<T> {
    result.map_err(|e| format!("{action}: {e}"))
}

const METADATA_LIMIT: usize = 65536;

fn metadata_file(path: &Path) -> Result<File> {
    if !io(fs::symlink_metadata(path), "inspect metadata file")?.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    File::open(path).map_err(|e| format!("open {}: {e}", path.display()))
}

fn text(admission: &impl td_alloc::Reservations, path: &Path) -> Result<String> {
    let file = metadata_file(path)?;
    let length = io(file.metadata(), "measure metadata")?.len();
    if length > METADATA_LIMIT as u64 {
        return Err("metadata exceeds 64 KiB".into());
    }
    let mut bytes =
        td_alloc::with_capacity_in(admission, length as usize).map_err(|_| String::new())?;
    let mut block = [0; 1024];
    let mut file = file.take(METADATA_LIMIT as u64 + 1);
    loop {
        let n = match file.read(&mut block) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => io(result, "read metadata")?,
        };
        if n == 0 {
            break;
        }
        if bytes.len() + n > METADATA_LIMIT {
            return Err("metadata exceeds 64 KiB".into());
        }
        td_alloc::extend_from_slice_in(
            admission,
            &mut bytes,
            block.get(..n).ok_or("invalid metadata read")?,
        )
        .map_err(|_| String::new())?;
    }
    String::from_utf8(bytes).map_err(|_| "metadata is not UTF-8".into())
}

fn write_new(path: &Path, value: &[u8]) -> Result<()> {
    let mut file = io(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path),
        "create metadata",
    )?;
    io(file.write_all(value), "write metadata")?;
    io(file.sync_all(), "sync metadata")
}

fn path_text(path: &Path) -> Result<&str> {
    let value = path.to_str().ok_or("paths must be UTF-8")?;
    if value.contains(['\n', '\r', ',', '"', '\\', '%']) {
        return Err(
            "VM paths must not contain commas, newlines, quotes, backslashes or percent signs"
                .into(),
        );
    }
    Ok(value)
}

fn private_dir(path: &Path) -> Result<()> {
    td_fs::private_dir(path).map_err(|e| e.to_string())
}

fn check_private_dir(path: &Path) -> Result<()> {
    td_fs::check_private_dir(path).map_err(|e| e.to_string())
}

struct Manager {
    admission: td_alloc::Budget,
    root: PathBuf,
}

fn refuse_legacy(dir: &Path, file: &str) -> Result<()> {
    match fs::symlink_metadata(dir.join(file)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => io(Err(e), "inspect old disk"),
        Ok(_) => Err("legacy qcow2 disk retained. Use the previous manager for that data and a fresh TD_VM_HOME for raw disks".into()),
    }
}

fn verify_digest(manifest: &str, file: &str, actual: &str) -> Result<()> {
    let mut matches = manifest
        .lines()
        .filter_map(|line| line.split_once("  "))
        .filter(|(_, name)| *name == file);
    let (expected, _) = matches
        .next()
        .ok_or_else(|| format!("manifest omits {file}"))?;
    if matches.next().is_some() {
        return Err(format!("duplicate digest for {file}"));
    }
    if expected != actual {
        return Err(format!("template checksum mismatch for {file}"));
    }
    Ok(())
}

fn image_hash(path: &Path) -> Result<String> {
    let digest = io(
        template::disk_digest(metadata_file(path)?),
        "fingerprint raw disk",
    )?;
    Ok(sha256::to_base16(&digest))
}

fn boot_hash(path: &Path) -> Result<String> {
    io(
        sha256::sha256_reader(metadata_file(path)?),
        "verify boot payload",
    )
}

fn verify_boot(admission: &impl td_alloc::Reservations, base: &Path) -> Result<()> {
    let manifest = text(admission, &manager_path(admission, base, &[MANIFEST])?)?;
    for file in [KERNEL, INITRD] {
        let path = manager_path(admission, base, &[file])?;
        verify_digest(&manifest, file, &boot_hash(&path)?)?;
    }
    Ok(())
}

fn private_log(path: &Path, append: bool) -> Result<File> {
    let file = io(
        OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(0x20000 | 0x800)
            .mode(0o600)
            .open(path),
        "open VM log",
    )?;
    if !io(file.metadata(), "inspect VM log")?.is_file() {
        return Err("expected a regular VM log file".into());
    }
    if !append {
        io(file.set_len(0), "reset VM log")?;
    }
    Ok(file)
}

/// A lock its holder lets go by an unlock, not by the close: td-vm's
/// reaper threads spawn while locks are held and let go, and a child forked
/// meanwhile shares the lock's open file description until it execs.
fn held_lock(path: &Path, key: &str, retry: bool) -> Result<td_fs::HeldLock> {
    optional_lock(path, key, retry)?.ok_or_else(|| format!("another operation holds {key}"))
}

/// `held_lock`, or None while another holder keeps the lock.
fn optional_lock(path: &Path, key: &str, retry: bool) -> Result<Option<td_fs::HeldLock>> {
    if path.is_symlink() {
        return Err("lock path is a symlink".into());
    }
    let file = io(
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path),
        "open lock",
    )?;
    // Another thread's fork can briefly retain a CLOEXEC lock descriptor
    // until exec. Bound that transient retry without waiting on a live VM.
    let deadline = Instant::now()
        + if retry {
            Duration::from_millis(100)
        } else {
            Duration::ZERO
        };
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(e) => return Err(format!("lock {key}: {e}")),
        }
    }
    Ok(Some(td_fs::HeldLock::new(file)))
}

/// Assemble a manager path with one reservation, including nested lock names.
fn manager_path(
    admission: &impl td_alloc::Reservations,
    directory: &Path,
    segments: &[&str],
) -> Result<PathBuf> {
    let base = path_text(directory)?;
    let size = segments
        .iter()
        .try_fold(base.len(), |size, part| {
            size.checked_add(1)?.checked_add(part.len())
        })
        .ok_or_else(String::new)?;
    let mut path = String::new();
    td_alloc::reserve_string_in(admission, &mut path, size).map_err(|_| String::new())?;
    td_alloc::push_str_in(admission, &mut path, base).map_err(|_| String::new())?;
    for segment in segments {
        if !path.is_empty() && !path.ends_with('/') {
            td_alloc::push_str_in(admission, &mut path, "/").map_err(|_| String::new())?;
        }
        td_alloc::push_str_in(admission, &mut path, segment).map_err(|_| String::new())?;
    }
    Ok(PathBuf::from(path))
}

impl Manager {
    fn load_workspace(&self, dir: &Path) -> Result<Option<vm_workspace::Workspace>> {
        vm_workspace::load_at(&self.path(dir, &[vm_workspace::FILE])?)
    }

    fn entries(&self, area: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in io(
            fs::read_dir(self.path(&self.root, &[area])?),
            "list VM state",
        )? {
            let entry = io(entry, "read directory entry")?;
            let value = entry
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 state entry")?;
            if name(&value).is_err() || !io(entry.file_type(), "inspect entry")?.is_dir() {
                continue;
            }
            td_alloc::push_in(&self.admission, &mut names, value).map_err(|_| String::new())?;
        }
        names.sort_unstable();
        Ok(names)
    }

    fn render(&self, args: std::fmt::Arguments<'_>) -> Result<String> {
        td_alloc::format_in(&self.admission, args).map_err(|_| String::new())
    }

    fn path(&self, directory: &Path, segments: &[&str]) -> Result<PathBuf> {
        manager_path(&self.admission, directory, segments)
    }

    fn lock_path(&self, key: &str) -> Result<PathBuf> {
        self.path(&self.root, &["locks", key])
    }

    fn instance_lock(&self, value: &str) -> Result<td_fs::HeldLock> {
        self.lock(&self.render(format_args!("instance-{value}"))?)
    }

    fn create_native(&self, value: &str, raw: &Path) -> Result<()> {
        self.publish_instance(
            value,
            |dir| {
                let disk = self.path(dir, &["disk.raw"])?;
                let config = self.path(dir, &["config"])?;
                io(td_vm::disk::copy_raw(raw, &disk), "copy native disk")?;
                write_new(&config, b"td-vm-native-v1\n")
            },
            |_| Ok(()),
        )
    }

    fn new(admission: td_alloc::Budget, root: &Path) -> Result<Self> {
        private_dir(root)?;
        Self::open(admission, root, private_dir)
    }

    fn existing(admission: td_alloc::Budget, root: &Path) -> Result<Self> {
        check_private_dir(root)?;
        Self::open(admission, root, check_private_dir)
    }

    fn open(
        admission: td_alloc::Budget,
        root: &Path,
        directory: fn(&Path) -> Result<()>,
    ) -> Result<Self> {
        let root = io(root.canonicalize(), "resolve VM state directory")?;
        path_text(&root)?;
        // Linux sockaddr_un has room for 107 pathname bytes plus its NUL.
        if root.as_os_str().len() + "/instances/".len() + 32 + "/bridge".len() > 107 {
            return Err("TD_VM_HOME is too long for Unix sockets; use a shorter path".into());
        }
        let manager = Self { admission, root };
        for path in [
            manager.path(&manager.root, &["templates"])?,
            manager.path(&manager.root, &["instances"])?,
            manager.path(&manager.root, &["locks"])?,
        ] {
            directory(&path)?;
        }
        Ok(manager)
    }

    fn lock(&self, key: &str) -> Result<td_fs::HeldLock> {
        // These reusable names retain their inodes across operations.
        held_lock(&self.lock_path(key)?, key, true)
    }

    fn native_control(
        path: &Path,
        query: bool,
    ) -> Result<Option<std::os::unix::net::UnixDatagram>> {
        use std::os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixDatagram},
        };
        let reply = || -> std::io::Result<UnixDatagram> {
            // A separate reply queue per query, without creating manager files.
            let mut name = *b"td-vmm-0000000000000000";
            File::open("/dev/urandom")?
                .read_exact(name.get_mut(7..).ok_or(std::io::ErrorKind::InvalidInput)?)?;
            UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name)?)
        };
        let socket = io(
            if query {
                reply()
            } else {
                UnixDatagram::unbound()
            },
            "open native control sender",
        )?;
        let result = (|| {
            fs::symlink_metadata(path)?;
            td_fs::check_private_socket(path)?;
            socket.connect(path)?;
            if query {
                let timeout = Some(Duration::from_secs(2));
                socket.set_write_timeout(timeout)?;
                socket.set_read_timeout(timeout)?;
            } else {
                socket.set_nonblocking(true)?;
            }
            Ok(socket)
        })();
        match result {
            Ok(socket) => Ok(Some(socket)),
            Err(e)
                if matches!(
                    std::io::Error::kind(&e),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(e) => io(Err(e), "inspect native control socket"),
        }
    }

    fn native_state(&self, value: &str, dir: &Path, resume: bool) -> Result<Option<String>> {
        let Some(socket) = Self::native_control(&self.path(dir, &["ctl"])?, true)? else {
            return Ok(None);
        };
        let peer = io(socket.peer_addr(), "inspect native monitor")?;
        let running = self.render(format_args!("{value}: live (KVM), running"))?;
        let suspended = (!resume)
            .then(|| self.render(format_args!("{value}: live (KVM), suspended")))
            .transpose()?;
        let nospace = (!resume)
            .then(|| {
                self.render(format_args!(
                    "{value}: live (KVM), nospace (free host space or quota, then resume)"
                ))
            })
            .transpose()?;
        let resuming = self.render(format_args!("{value}: live (KVM), resuming"))?;
        let command = if resume { b"resume" } else { b"status" };
        io(socket.send(command), "contact native monitor")?;
        let mut reply = [0; 10];
        let (n, from) = io(
            socket.recv_from(&mut reply),
            "native monitor reply unavailable",
        )?;
        // Reject a datagram queued between binding and connecting.
        Self::check_reply_peer(peer.as_pathname(), from.as_pathname())?;
        match (reply.get(..n), suspended, nospace) {
            (Some(b"running"), _, _) => Ok(Some(running)),
            (Some(b"resuming"), _, _) => Ok(Some(resuming)),
            (Some(b"suspended"), Some(message), _) | (Some(b"nospace"), _, Some(message)) => {
                Ok(Some(message))
            }
            _ => Err("invalid native monitor reply".into()),
        }
    }

    fn check_reply_peer(peer: Option<&Path>, from: Option<&Path>) -> Result<()> {
        if from.is_none() || from != peer {
            return Err("unexpected native monitor reply address".into());
        }
        Ok(())
    }

    fn active(&self, value: &str) -> Result<bool> {
        Self::active_at(&self.lifetime_path(value)?)
    }

    fn lifetime_path(&self, value: &str) -> Result<PathBuf> {
        self.lock_path(&self.render(format_args!("run-{}", name(value)?))?)
    }

    fn active_at(path: &Path) -> Result<bool> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("inspect lifetime lock: {e}")),
        };
        match file.try_lock() {
            // The probe took the lock: give it back by an unlock, since a
            // reaper thread's fork may share this description until exec.
            Ok(()) => {
                drop(td_fs::HeldLock::new(file));
                Ok(false)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(e) => Err(format!("inspect lifetime lock: {e}")),
        }
    }

    fn instance(&self, value: &str) -> Result<PathBuf> {
        let dir = self.path(&self.root, &["instances", name(value)?])?;
        check_private_dir(&dir)?;
        refuse_legacy(&dir, "disk.qcow2")?;
        Ok(dir)
    }

    fn enroll_workspace(&self, value: &str) -> Result<String> {
        name(value)?;
        let lock = self.instance_lock(value)?;
        self.enroll_locked(&self.instance(value)?, &lock)?.summary()
    }

    fn enroll_locked(&self, dir: &Path, lock: &File) -> Result<vm_workspace::Workspace> {
        let mut workspace = self
            .load_workspace(dir)?
            .ok_or("instance has no workspace plan")?;
        if workspace
            .enrollment
            .as_ref()
            .is_some_and(|state| state.phase == vm_workspace::Phase::Revoking)
        {
            return Err(
                "cannot enroll a revoking workspace; retry deletion, then create a fresh instance"
                    .into(),
            );
        }
        workspace.profile.check()?;
        let reply = vm_bridge::ask(dir, vm_wire::KEY, workspace.id.as_bytes().to_vec())?;
        let key = vm_wire::git_key::parse(&reply, &workspace.id)?;
        if let Some(state) = &workspace.enrollment {
            if state.key != key {
                return Err(
                    "guest key differs from the saved enrollment; refusing replacement".into(),
                );
            }
        }
        let phase = workspace
            .enrollment
            .as_ref()
            .map_or(vm_workspace::Phase::Pending, |state| state.phase);
        workspace.transition(dir, phase, &key)?;
        workspace
            .profile
            .enroll(&workspace.id, &workspace.branch, &key, lock)
            .map_err(|error| {
                format!("Git enrollment is unconfirmed; retry with this same instance: {error}")
            })?;
        workspace.transition(dir, vm_workspace::Phase::Enrolled, &key)?;
        let start = workspace
            .profile
            .start(
                &workspace.id,
                &workspace.branch,
                workspace.start.as_deref(),
                lock,
            )
            .map_err(|error| {
                format!("Git key enrolled; starting commit unconfirmed. Retry enrollment: {error}")
            })?;
        workspace.record_start(dir, &start)?;
        Ok(workspace)
    }

    fn clone_workspace(&self, value: &str) -> Result<String> {
        name(value)?;
        let lock = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        let workspace = self
            .load_workspace(&dir)?
            .ok_or("instance has no workspace plan")?;
        let enrollment = workspace
            .enrollment
            .as_ref()
            .filter(|state| state.phase == vm_workspace::Phase::Enrolled)
            .ok_or("enroll this workspace before cloning")?;
        let start = workspace
            .start
            .as_deref()
            .ok_or("enroll again to retain a starting commit")?;
        workspace.profile.check()?;
        workspace
            .profile
            .start(&workspace.id, &workspace.branch, Some(start), &lock)?;
        let plan = workspace.profile.clone_plan(
            &workspace.id,
            &workspace.branch,
            start,
            &enrollment.key,
        )?;
        let reply = vm_bridge::ask(&dir, vm_wire::WORKSPACE, plan.encode())?;
        vm_wire::workspace::parse_ready(&reply, &plan)?;
        Ok(format!("Guest workspace and private build state prepared on {} in the primary task worktree. Terminal launch and agent setup remain pending.", workspace.branch))
    }

    fn workspace_terminal(&self, value: &str) -> Result<String> {
        let name = name(value)?;
        let dir = self.instance(name)?;
        let lock = self.instance_lock(name)?;
        let workspace = self
            .load_workspace(&dir)?
            .ok_or("instance has no workspace plan")?;
        let enrollment = workspace
            .enrollment
            .as_ref()
            .filter(|state| state.phase == vm_workspace::Phase::Enrolled)
            .ok_or("enroll this workspace before opening its task terminal")?;
        let start = workspace
            .start
            .as_deref()
            .ok_or("enroll again to retain a starting commit")?;
        workspace.profile.check()?;
        workspace
            .profile
            .start(&workspace.id, &workspace.branch, Some(start), &lock)?;
        let plan = workspace.profile.clone_plan(
            &workspace.id,
            &workspace.branch,
            start,
            &enrollment.key,
        )?;
        let reply = vm_bridge::ask(&dir, vm_wire::WORKSPACE_TERMINAL, plan.encode())?;
        if reply != vm_wire::TASK_TERMINAL_QUEUED {
            return Err("guest did not confirm the task terminal launch".into());
        }
        Ok(format!(
            "Task terminal queued on {} in the primary task worktree.",
            workspace.branch
        ))
    }

    fn workspace_key(&self, value: &str) -> Result<String> {
        name(value)?;
        let _lock = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        let workspace = self
            .load_workspace(&dir)?
            .ok_or("instance has no workspace plan")?;
        let reply = vm_bridge::ask(&dir, vm_wire::KEY, workspace.id.as_bytes().to_vec())?;
        vm_wire::git_key::parse(&reply, &workspace.id)
    }

    fn bridge(&self, value: &str, verb: &str, data: Vec<u8>) -> Result<Vec<u8>> {
        name(value)?;
        let _lock = self.instance_lock(value)?;
        vm_bridge::ask(&self.instance(value)?, verb, data)
    }

    fn sharing(&self, value: &str, mode: &str) -> Result<()> {
        name(value)?;
        let _lock = self.instance_lock(value)?;
        vm_bridge::sharing(&self.instance(value)?, mode)
    }

    fn feed(&self, value: &str, port: &str) -> Result<()> {
        name(value)?;
        let _lock = self.instance_lock(value)?;
        vm_bridge::configure_feed(&self.instance(value)?, port)
    }

    fn template(&self, value: &str) -> Result<PathBuf> {
        let dir = self.root.join("templates").join(name(value)?);
        check_private_dir(&dir)?;
        refuse_legacy(&dir, "disk.qcow2")?;
        Ok(dir)
    }

    fn import(&self, value: &str, source: &Path) -> Result<()> {
        name(value)?;
        let _template = self.lock(&self.render(format_args!("template-{value}"))?)?;
        let dir = self.path(&self.root, &["templates", value])?;
        if io(dir.try_exists(), "inspect template destination")? {
            return Err("template already exists. Use a new name for a new version".into());
        }
        refuse_legacy(source, "td-system.qcow2")?;
        let sparse = io(source.join(MANIFEST).try_exists(), "inspect disk manifest")?;
        let sums = source.join("SHA256SUMS");
        if sparse && io(sums.try_exists(), "inspect checksums")? {
            return Err("ambiguous template manifests".into());
        }
        let manifest = text(
            &self.admission,
            &source.join(if sparse { MANIFEST } else { "SHA256SUMS" }),
        )?;
        let (scratch, lease, _staging) = self.staging("import")?;
        let result = (|| {
            let mut boot = String::new();
            for file in [KERNEL, INITRD] {
                let dest = self.path(&scratch, &[file])?;
                let mut input = metadata_file(&source.join(file))?;
                let mut output = io(File::create_new(&dest), "stage boot file")?;
                io(std::io::copy(&mut input, &mut output), "copy boot file")?;
                io(output.sync_all(), "sync boot file")?;
                let hash = boot_hash(&dest)?;
                verify_digest(&manifest, file, &hash)?;
                let line = self.render(format_args!("{hash}  {file}\n"))?;
                td_alloc::push_str_in(&self.admission, &mut boot, &line)
                    .map_err(|_| String::new())?;
            }
            println!("Copying and verifying the raw template...");
            let disk = self.path(&scratch, &["disk.raw"])?;
            io(
                td_vm::disk::copy_raw(&source.join(IMAGE), &disk),
                "copy template disk",
            )?;
            let mut magic = [0; 4];
            io(
                metadata_file(&disk)?.read_exact(&mut magic),
                "read disk header",
            )?;
            if &magic == b"QFI\xfb" {
                return Err("expected a raw image, found qcow2".into());
            }
            let hash = image_hash(&disk)?;
            if sparse {
                verify_digest(&manifest, IMAGE, &hash)?;
            } else {
                verify_digest(&manifest, IMAGE, &boot_hash(&disk)?)?;
            }
            let record = self.render(format_args!("{boot}{hash}  {IMAGE}\n"))?;
            write_new(&self.path(&scratch, &[MANIFEST])?, record.as_bytes())?;
            for file in [KERNEL, INITRD, "disk.raw", MANIFEST] {
                use std::os::unix::fs::PermissionsExt;
                io(
                    fs::set_permissions(
                        self.path(&scratch, &[file])?,
                        fs::Permissions::from_mode(0o400),
                    ),
                    "protect template",
                )?;
            }
            let _catalog = self.lock("catalog")?;
            io(fs::remove_file(&lease), "remove published staging lease")?;
            io(fs::rename(&scratch, &dir), "publish template")?;
            println!("imported {value}");
            Ok(())
        })();
        if scratch.exists() {
            let _ = fs::remove_dir_all(&scratch);
        }
        result
    }

    fn templates(&self) -> Result<()> {
        for value in self.entries("templates")? {
            println!("{value}");
        }
        Ok(())
    }

    fn remove_template(&self, value: &str) -> Result<()> {
        let _template = self.lock(&format!("template-{}", name(value)?))?;
        let _lock = self.lock("catalog")?;
        let dir = self.template(value)?;
        for instance in self.entries("instances")? {
            let config = Config::read(&self.admission, &self.instance(&instance)?)?;
            if config.template.as_deref() == Some(value) {
                return Err(format!("template is still used by {instance}"));
            }
        }
        io(fs::remove_dir_all(dir), "remove unused template")
    }

    fn create(&self, value: &str, template: &str, cpus: &str, memory: &str) -> Result<()> {
        self.create_workspace(value, template, cpus, memory, None)
    }

    fn create_workspace(
        &self,
        value: &str,
        template: &str,
        cpus: &str,
        memory: &str,
        branch: Option<&str>,
    ) -> Result<()> {
        name(value)?;
        let workspace = match vm_git_profile::optional(&self.root)? {
            Some(profile) => {
                if branch.is_none() && !vm_git_names::branch_valid(value) {
                    return Err("instance name is reserved as a task branch; select another with create NAME TEMPLATE --branch BRANCH".into());
                }
                Some(vm_workspace::Workspace::new(
                    branch.unwrap_or(value),
                    profile,
                )?)
            }
            None if branch.is_some() => {
                return Err("configure a Git profile before selecting a task branch".into())
            }
            None => None,
        };
        let config = Config {
            template: Some(name(template)?.into()),
            cpus: number(cpus, 1, 8, "vCPUs")?,
            memory: number(memory, 512, 16384, "memory MiB")?,
        };
        // Pin this template through publication without blocking unrelated
        // catalog operations during the sparse scan.
        let _template = self.lock(&self.render(format_args!("template-{template}"))?)?;
        let base = self.template(template)?;
        self.publish_instance(
            value,
            |scratch| {
                verify_boot(&self.admission, &base)?;
                let manifest = text(&self.admission, &self.path(&base, &[MANIFEST])?)?;
                let disk = self.path(scratch, &["disk.raw"])?;
                io(
                    td_vm::disk::copy_raw(&self.path(&base, &["disk.raw"])?, &disk),
                    "copy template disk",
                )?;
                verify_digest(&manifest, IMAGE, &image_hash(&disk)?)
            },
            |scratch| {
                if let Some(workspace) = &workspace {
                    self.check_workspace(value, workspace)?;
                }
                config.write(scratch)?;
                if let Some(workspace) = &workspace {
                    workspace.publish(scratch)?;
                }
                Ok(())
            },
        )?;
        println!("created {value}: {cpus} vCPUs, {memory} MiB");
        if let Some(workspace) = &workspace {
            println!("{}", term::scrub_lines(&workspace.summary()?));
        }
        Ok(())
    }

    fn publish_instance(
        &self,
        value: &str,
        prepare: impl FnOnce(&Path) -> Result<()>,
        finalize: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        name(value)?;
        let catalog = self.lock_path("catalog")?;
        let key = self.render(format_args!("instance-{value}"))?;
        let instance = self.lock_path(&key)?;
        let dest = self.path(&self.root, &["instances", value])?;
        let (scratch, lease, _staging) = self.staging("create")?;
        let result = (|| {
            // The staging lease protects long raw copies from concurrent pruning.
            prepare(&scratch)?;
            let _catalog = held_lock(&catalog, "catalog", true)?;
            let _instance = held_lock(&instance, &key, true)?;
            if io(dest.try_exists(), "inspect instance destination")? {
                return Err("instance already exists".into());
            }
            finalize(&scratch)?;
            io(fs::remove_file(&lease), "remove published staging lease")?;
            io(fs::rename(&scratch, dest), "publish instance")
        })();
        if scratch.exists() {
            let _ = fs::remove_dir_all(&scratch);
        }
        result
    }

    fn check_workspace(&self, value: &str, workspace: &vm_workspace::Workspace) -> Result<()> {
        for other in self.entries("instances")? {
            if other == value {
                continue;
            }
            if let Some(existing) =
                self.load_workspace(&self.instance(&other)?)
                    .map_err(|error| {
                        if error.is_empty() {
                            return error;
                        }
                        self.render(format_args!(
                            "cannot inspect workspace for instance {other}: {error}"
                        ))
                        .unwrap_or_default()
                    })?
            {
                if workspace.conflicts(&existing)? {
                    return Err(format!(
                        "workspace identity or task branch overlaps instance {other}"
                    ));
                }
            }
        }
        Ok(())
    }

    fn prepare_workspace(&self, value: &str, branch: &str) -> Result<String> {
        name(value)?;
        let _catalog = self.lock("catalog")?;
        let _instance = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        Config::read(&self.admission, &dir)?.graphical_template()?;
        if let Some(workspace) = self.load_workspace(&dir)? {
            if workspace.branch != branch {
                return Err(
                    "workspace is already bound to another task branch; create a new instance"
                        .into(),
                );
            }
            return workspace.summary();
        }
        let _lifetime = held_lock(
            &self.lock_path(&self.render(format_args!("run-{value}"))?)?,
            "workspace",
            false,
        )
        .map_err(|error| format!("stop the instance before preparing its workspace: {error}"))?;
        let _disk = io(
            td_vm::disk::lock_idle(&self.path(&dir, &["disk.raw"])?),
            "lock stopped disk",
        )?;
        let workspace = vm_workspace::Workspace::new(branch, vm_git_profile::load(&self.root)?)?;
        self.check_workspace(value, &workspace)?;
        workspace.publish(&dir)?;
        workspace.summary()
    }

    fn workspace(&self, value: &str) -> Result<String> {
        match self.load_workspace(&self.instance(value)?)? {
            Some(workspace) => Ok(format!(
                "{}\n\n{}\n\n{}",
                workspace.summary()?,
                workspace.profile.encode(),
                provisioning_observation(&self.instance(value)?)?
            )),
            None => {
                Ok("Workspace is unconfigured; prepare it while the instance is stopped.".into())
            }
        }
    }

    fn rows(&self) -> Result<Vec<(String, String)>> {
        let names = self.entries("instances")?;
        let mut rows =
            td_alloc::with_capacity_in(&self.admission, names.len()).map_err(|_| String::new())?;
        for value in names {
            let row = (|| {
                let dir = self.instance(&value)?;
                let config = Config::read(&self.admission, &dir)?;
                let meta = io(
                    fs::symlink_metadata(self.path(&dir, &["disk.raw"])?),
                    "inspect disk",
                )?;
                if !meta.is_file() || meta.len() == 0 || !meta.len().is_multiple_of(512) {
                    return Err("invalid raw disk".into());
                }
                let (host_mib, capacity_mib) = (meta.blocks() / 2048, meta.len() >> 20);
                let state = if !self.active(&value)? {
                    "stopped"
                } else if Self::native_control(&self.path(&dir, &["ctl"])?, false)?.is_some() {
                    "live"
                } else {
                    "starting"
                };
                self.render(format_args!(
                    "{value:<32} {state:<8} {:<8} {:<16} {:>3} {:>7} {host_mib:>8} {capacity_mib:>8}",
                    "KVM",
                    config.template.as_deref().unwrap_or("raw"),
                    config.cpus,
                    config.memory
                ))
            })();
            let row = match row {
                Ok(text) => text,
                Err(error) if error.is_empty() => return Err(error),
                Err(error) => self.render(format_args!("unavailable: {error}"))?,
            };
            td_alloc::push_in(&self.admission, &mut rows, (value, row))
                .map_err(|_| String::new())?;
        }
        Ok(rows)
    }

    fn list(&self) -> Result<()> {
        println!("{TABLE_HEADER}");
        for (_, row) in self.rows()? {
            println!("{}", term::scrub(&row));
        }
        println!("{DISK_LEGEND}");
        Ok(())
    }

    fn logs(&self, value: &str) -> Result<String> {
        use std::io::{Seek, SeekFrom};
        let dir = self.instance(value)?;
        let mut result = String::new();
        for name in ["supervisor.log", "serial.log"] {
            result.push_str(&format!("{name}:\n"));
            match File::open(dir.join(name)) {
                Ok(mut file) => {
                    let length = io(file.metadata(), "inspect log")?.len();
                    io(
                        file.seek(SeekFrom::Start(length.saturating_sub(16384))),
                        "seek log",
                    )?;
                    let mut bytes = Vec::new();
                    io(file.take(16384).read_to_end(&mut bytes), "read log")?;
                    result.push_str(&String::from_utf8_lossy(&bytes));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    result.push_str("no log yet\n")
                }
                Err(e) => return Err(format!("read log: {e}")),
            }
            result.push('\n');
        }
        Ok(result)
    }

    fn staging(&self, operation: &str) -> Result<(PathBuf, PathBuf, td_fs::HeldLock)> {
        let mut random = [0u8; 16];
        io(
            io(File::open("/dev/urandom"), "open host randomness")?.read_exact(&mut random),
            "read staging nonce",
        )?;
        let nonce = u128::from_be_bytes(random);
        let _catalog = self.lock("catalog")?;
        if operation == "create" {
            self.clear_staging()?;
        }
        let name = self.render(format_args!(
            "{operation}-{}-{nonce:032x}",
            std::process::id()
        ))?;
        let dir = self.path(&self.root, &[&name])?;
        let lease = self.path(&dir, &["lease"])?;
        io(
            DirBuilder::new().mode(0o700).create(&dir),
            "create staging directory",
        )?;
        let guard = match held_lock(&lease, "staging", false) {
            Ok(guard) => guard,
            Err(error) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(error);
            }
        };
        Ok((dir, lease, guard))
    }

    fn clear_staging(&self) -> Result<()> {
        // Each live operation holds its own staging lease.
        for entry in io(fs::read_dir(&self.root), "inspect staging")? {
            let entry = io(entry, "read staging entry")?;
            let value = entry.file_name();
            let Some(value) = value.to_str() else {
                continue;
            };
            let suffix = value
                .strip_prefix("import-")
                .or_else(|| value.strip_prefix("create-"));
            if !suffix
                .and_then(|v| v.split_once('-'))
                .is_some_and(|(pid, nonce)| {
                    !pid.is_empty()
                        && pid.bytes().all(|b| b.is_ascii_digit())
                        && nonce.len() == 32
                        && nonce
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
            {
                continue;
            }
            if !io(entry.file_type(), "inspect staging type")?.is_dir() {
                return Err(format!("reserved staging path {value} is not a directory"));
            }
            let path = self.path(&self.root, &[value])?;
            let lease = self.path(&path, &["lease"])?;
            let Ok(_stage) = held_lock(&lease, "staging", false) else {
                continue;
            };
            io(fs::remove_dir_all(path), "remove interrupted staging")?;
        }
        Ok(())
    }

    fn prune(&self) -> Result<()> {
        let _catalog = self.lock("catalog")?;
        self.clear_staging()
    }

    fn run_native(&self, value: &str, kernel: &str, initrd: &str, line: &str) -> Result<()> {
        name(value)?;
        let operation = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        if Config::read(&self.admission, &dir)?.template.is_some() {
            return Err("run-native requires a native raw instance".into());
        }
        let key = self.render(format_args!("run-{value}"))?;
        // Handed to td-vmm, which keeps it while the guest runs.
        let lifetime = self.lock(&key)?;
        let disk = self.path(&dir, &["disk.raw"])?;
        drop(io(td_vm::disk::lock_idle(&disk), "lock native disk")?);
        let control = self.path(&dir, &["ctl"])?;
        match fs::remove_file(&control) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return io(Err(e), "remove stopped control socket"),
        }
        let mut command = Command::new("td-vmm");
        command
            .args([kernel, initrd, line, "--acpi", "--disk-rw"])
            .arg(disk)
            .arg("--control")
            .arg(control)
            .arg("--pause-on-full");
        let mut child = spawn_locked(&mut command, &lifetime)?;
        // Keep no copy: td-vmm's exit alone releases the run lock.
        drop(command);
        lifetime.hand_off();
        drop(operation);
        if io(child.wait(), "wait for native guest")?.success() {
            Ok(())
        } else {
            Err("native guest failed".into())
        }
    }

    fn start(&self, value: &str, window: bool) -> Result<()> {
        name(value)?;
        let _operation = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        Config::read(&self.admission, &dir)?.graphical_template()?;
        let viewer = self.lock_path(&self.render(format_args!("viewer-{value}"))?)?;
        let control = self.path(&dir, &["ctl"])?;
        let consoles = [
            self.path(&dir, &["screen"])?,
            self.path(&dir, &["keys"])?,
            self.path(&dir, &["tablet"])?,
            self.path(&dir, &["guest"])?,
        ];
        let mut completion = None;
        if !self.active(value)? {
            let key = self.render(format_args!("run-{value}"))?;
            // Handed to the supervisor, which keeps it while the VM runs.
            let lifetime = self.lock(&key)?;
            if Self::active_at(&viewer)? {
                return Err("previous viewer is closing. Retry Open".into());
            }
            drop(io(
                td_vm::disk::lock_idle(&self.path(&dir, &["disk.raw"])?),
                "lock stopped disk",
            )?);
            cleanup_runtime(&dir)?;
            let log = private_log(&self.path(&dir, &["supervisor.log"])?, false)?;
            let mut command = Command::new(io(env::current_exe(), "resolve td-vm executable")?);
            command
                .args(["_supervise", value])
                .env("TD_VM_HOME", &self.root)
                .stdout(io(log.try_clone(), "duplicate log")?)
                .stderr(log)
                .process_group(0);
            // Hand off the same open description without a gap in exclusion.
            completion = Some(reap_command(command, Some(lifetime))?);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(rx) = &completion {
                match rx.try_recv() {
                    Ok(result) => {
                        return Err(format!(
                            "supervisor ended: {result:?}\n{}",
                            self.logs(value)?
                        ))
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        return Err("supervisor waiter disconnected. Check logs".into())
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => (),
                }
            }
            // A socket becomes visible at bind, before chmod makes it usable.
            if std::iter::once(&control)
                .chain(&consoles)
                .all(|path| td_fs::check_private_socket(path).is_ok())
                && Self::native_control(&control, false)?.is_some()
            {
                break;
            }
            if !self.active(value)? {
                return Err(format!(
                    "guest exited during startup\n{}",
                    self.logs(value)?
                ));
            }
            if Instant::now() >= deadline {
                return Err("monitor unavailable. Check logs and retry Open. The guest may still be starting".into());
            }
            thread::sleep(Duration::from_millis(50));
        }
        println!("{}", term::scrub_lines(&self.status(value)?));
        if !window {
            return Ok(());
        }
        let Some(lease) = optional_lock(&viewer, "viewer", true)? else {
            println!("Select the existing td-vm window for {value}");
            return Ok(());
        };
        let log = private_log(&self.path(&dir, &["supervisor.log"])?, true)?;
        let mut command = Command::new("td-vmm-viewer");
        let [screen, keys, tablet, _] = consoles;
        command.args([screen, keys, tablet]);
        command
            .env("TD_VM_INSTANCE", value)
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0);
        let result = reap_command(command, Some(lease))?;
        match result.recv_timeout(Duration::from_millis(400)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(()),
            Ok(Ok(status)) if status.success() => Ok(()),
            _ => Err(
                "could not open td-vmm-viewer. Check PATH, Wayland and the instance logs. \
                The guest was left running. Retry Open to attach"
                    .into(),
            ),
        }
    }

    fn desktop_command(&self, dir: &Path, base: &Path, config: &Config) -> Result<Command> {
        let mut command = Command::new("td-vmm");
        command
            .arg(self.path(base, &[KERNEL])?)
            .arg(self.path(base, &[INITRD])?)
            .arg("console=ttyS0 rdinit=/init")
            .arg("--memory-mib")
            .arg(self.render(format_args!("{}", config.memory))?)
            .arg("--cpus")
            .arg(self.render(format_args!("{}", config.cpus))?)
            .args([
                "--acpi",
                "--net",
                "user",
                "--sound",
                "silent",
                "--pause-on-full",
            ]);
        for (flag, file) in [
            ("--disk-rw", "disk.raw"),
            ("--control", "ctl"),
            ("--screen", "screen"),
            ("--keyboard", "keys"),
            ("--pointer", "tablet"),
            ("--vm-port", "guest"),
        ] {
            command.arg(flag).arg(self.path(dir, &[file])?);
        }
        Ok(command)
    }

    fn supervise(&self, value: &str) -> Result<()> {
        use std::os::fd::AsFd;
        let lifetime = File::from(io(
            std::io::stdin().as_fd().try_clone_to_owned(),
            "inherit run lock",
        )?);
        let actual = io(lifetime.metadata(), "inspect inherited run lock")?;
        let expected = io(
            fs::symlink_metadata(self.lifetime_path(value)?),
            "inspect run lock",
        )?;
        if !actual.is_file() || (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
            return Err("missing inherited run lock".into());
        }
        io(lifetime.try_lock().map_err(Into::into), "retain run lock")?;
        let dir = self.instance(value)?;
        let config = Config::read(&self.admission, &dir)?;
        let base = self.template(config.graphical_template()?)?;
        verify_boot(&self.admission, &base)?;
        let mut command = self.desktop_command(&dir, &base, &config)?;
        command.stdout(private_log(&self.path(&dir, &["serial.log"])?, false)?);
        let worker_admission = self.admission.try_clone().map_err(|_| String::new())?;
        let worker_root = self.path(&self.root, &[])?;
        let worker_name = td_alloc::string_in(&self.admission, value).map_err(|_| String::new())?;
        let worker_lifetime = io(lifetime.try_clone(), "retain provisioning lifetime lock")?;
        let bridge = vm_bridge::Supervisor::start(&dir)?;
        let mut child = spawn_locked(&mut command, &lifetime)?;
        let provision = vm_provision::Worker::start(
            worker_admission,
            worker_root,
            worker_name,
            worker_lifetime,
        );
        let status = child.wait();
        provision.cancel();
        // Closing the listener also releases a worker queued in connect.
        drop(bridge);
        drop(provision);
        let status = io(status, "wait for td-vmm")?;
        println!("td-vmm ended: {status}; disks retained");
        if status.success() {
            Ok(())
        } else {
            Err(format!("td-vmm exited {status}; inspect boot diagnostics"))
        }
    }

    fn status(&self, value: &str) -> Result<String> {
        let dir = self.instance(value)?;
        if !self.active(value)? {
            return self.render(format_args!("{value}: stopped"));
        }
        match self.native_state(value, &dir, false)? {
            Some(report) => Ok(report),
            None => self.render(format_args!("{value}: starting or finishing shutdown")),
        }
    }

    fn resume(&self, value: &str) -> Result<String> {
        name(value)?;
        let _lock = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        if !self.active(value)? {
            return Err("instance has no live guest to resume".into());
        }
        self.native_state(value, &dir, true)?
            .ok_or_else(|| "native monitor unavailable".into())
    }

    fn poweroff(&self, value: &str) -> Result<String> {
        name(value)?;
        let _lock = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        if !self.active(value)? || Config::read(&self.admission, &dir)?.template.is_none() {
            return Err("instance has no active desktop".into());
        }
        vm_bridge::ask(&dir, vm_wire::POWEROFF, Vec::new())
            .map_err(|e| format!("Guest poweroff confirmation unavailable: {e}. Inspect status; no forced stop was sent."))?;
        Ok(format!(
            "Orderly guest poweroff queued for {value}; refresh status to observe exit."
        ))
    }

    fn stop(&self, value: &str) -> Result<()> {
        name(value)?;
        let _lock = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        let lifetime = self.lifetime_path(value)?;
        if !Self::active_at(&lifetime)? {
            return Err("instance is stopped".into());
        }
        Config::read(&self.admission, &dir)?;
        let control = self.path(&dir, &["ctl"])?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(socket) = Self::native_control(&control, false)? {
                io(socket.send(b"stop"), "stop native guest")?;
                break;
            }
            if !Self::active_at(&lifetime)? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("native control endpoint unavailable; retain the disk".into());
            }
            thread::sleep(Duration::from_millis(20));
        }
        while Self::active_at(&lifetime)? {
            if Instant::now() >= deadline {
                return Err("native guest still holds its lifetime lock".into());
            }
            thread::sleep(Duration::from_millis(20));
        }
        println!("force-stopped {value}; the next boot may need filesystem recovery");
        Ok(())
    }

    fn delete(&self, value: &str) -> Result<()> {
        name(value)?;
        let _catalog = self.lock("catalog")?;
        let _lock = self.instance_lock(value)?;
        let dir = self.instance(value)?;
        let key = self.render(format_args!("run-{value}"))?;
        let path = self.lock_path(&key)?;
        let _lifetime = held_lock(&path, &key, true).map_err(|e| {
            self.render(format_args!(
                "{value} is active or finishing shutdown; stop it and wait before deleting: {e}"
            ))
            .unwrap_or_default()
        })?;
        let _viewer = self.lock(&self.render(format_args!("viewer-{value}"))?)?;
        Config::read(&self.admission, &dir)?;
        let _disk = io(
            td_vm::disk::lock_idle(&self.path(&dir, &["disk.raw"])?),
            "lock stopped disk",
        )?;
        // Future enrollment formats need their own revocation path. An older
        // manager must refuse unknown/corrupt state rather than erase its disk.
        if let Some(mut workspace) = self.load_workspace(&dir)? {
            if let Some(state) = &workspace.enrollment {
                let key = state.key.clone();
                workspace.transition(&dir, vm_workspace::Phase::Revoking, &key)?;
                workspace
                    .profile
                    .revoke(&workspace.id, &_lock)
                    .map_err(|error| {
                        format!(
                    "Git key revocation unconfirmed; disk retained. Retry deletion: {error}"
                )
                    })?;
            }
        }
        io(fs::remove_dir_all(dir), "delete stopped instance")?;
        println!("deleted {value}");
        Ok(())
    }
}

fn spawn_locked(command: &mut Command, lifetime: &File) -> Result<std::process::Child> {
    io(
        command
            .stdin(Stdio::from(io(
                lifetime.try_clone(),
                "inherit lifetime lock",
            )?))
            .spawn(),
        "launch VM",
    )
}

/// Spawns `command` from a reaper thread and reports its exit. A `lease`
/// becomes the child's stdin for the child to keep: the guard hands it off
/// once the child holds its copy and unlocks it if no child does.
fn reap_command(
    mut command: Command,
    lease: Option<td_fs::HeldLock>,
) -> Result<std::sync::mpsc::Receiver<std::io::Result<std::process::ExitStatus>>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    // Create the waiter before spawning anything: thread creation failure
    // cannot strand a child. Closing the TUI reparents its supervisors normally.
    io(
        thread::Builder::new()
            .name("td-vm-reaper".into())
            .spawn(move || {
                let stdin = match &lease {
                    Some(lease) => lease.try_clone().map(|file| {
                        command.stdin(file);
                    }),
                    None => Ok(()),
                };
                let spawned = stdin.and_then(|()| command.spawn());
                // Keep no copy of the child's lease or log while it runs.
                drop(command);
                let result = match spawned {
                    Ok(mut child) => {
                        if let Some(lease) = lease {
                            lease.hand_off();
                        }
                        child.wait()
                    }
                    Err(e) => {
                        // Unlocked before the caller hears that no child took it.
                        drop(lease);
                        Err(e)
                    }
                };
                let _ = sender.send(result);
            }),
        "start supervisor waiter",
    )?;
    Ok(receiver)
}

struct Config {
    template: Option<String>,
    cpus: u32,
    memory: u32,
}

impl Config {
    fn graphical_template(&self) -> Result<&str> {
        self.template
            .as_deref()
            .ok_or_else(|| "native instance requires run-native".into())
    }

    fn read(admission: &impl td_alloc::Reservations, dir: &Path) -> Result<Self> {
        let data = text(admission, &manager_path(admission, dir, &["config"])?)?;
        let mut fields = data.lines();
        match (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) {
            (Some("td-vm-native-v1"), None, None, None, None) => Ok(Self {
                template: None,
                cpus: 1,
                memory: 256,
            }),
            (Some("td-vm-graphical-v2"), Some(template), Some(cpus), Some(memory), None) => {
                Ok(Self {
                    template: Some(
                        td_alloc::string_in(admission, name(template)?)
                            .map_err(|_| String::new())?,
                    ),
                    cpus: number(cpus, 1, 8, "CPUs")?,
                    memory: number(memory, 512, 16384, "memory")?,
                })
            }
            _ => Err("invalid instance config".into()),
        }
    }
    fn write(&self, dir: &Path) -> Result<()> {
        write_new(
            &dir.join("config"),
            format!(
                "td-vm-graphical-v2\n{}\n{}\n{}\n",
                self.graphical_template()?,
                self.cpus,
                self.memory
            )
            .as_bytes(),
        )
    }
}

struct ProvisionHost<'a> {
    manager: &'a Manager,
    dir: &'a Path,
    lock: &'a File,
}
impl vm_provision::Host for ProvisionHost<'_> {
    fn key(&mut self) -> Result<()> {
        let workspace = self
            .manager
            .load_workspace(self.dir)?
            .ok_or("instance has no workspace plan")?;
        let reply = vm_bridge::ask(self.dir, vm_wire::KEY, workspace.id.as_bytes().to_vec())?;
        vm_wire::git_key::parse(&reply, &workspace.id).map(|_| ())
    }
    fn enroll(&mut self) -> Result<vm_wire::workspace::Plan> {
        let workspace = self.manager.enroll_locked(self.dir, self.lock)?;
        let enrollment = workspace
            .enrollment
            .as_ref()
            .filter(|state| state.phase == vm_workspace::Phase::Enrolled)
            .ok_or("workspace is not enrolled")?;
        workspace.profile.clone_plan(
            &workspace.id,
            &workspace.branch,
            workspace
                .start
                .as_deref()
                .ok_or("starting commit is not retained")?,
            &enrollment.key,
        )
    }
    fn ensure(&mut self, plan: &vm_wire::workspace::Plan) -> Result<vm_wire::workspace::Progress> {
        let reply = vm_bridge::ask(self.dir, vm_wire::WORKSPACE_ENSURE, plan.encode())?;
        vm_wire::workspace::progress(&reply, plan)
    }
    fn launch(&mut self, plan: &vm_wire::workspace::Plan) -> Result<()> {
        let reply = vm_bridge::ask(self.dir, vm_wire::WORKSPACE_TERMINAL, plan.encode())?;
        if reply != vm_wire::TASK_TERMINAL_QUEUED {
            return Err("guest did not confirm the task terminal launch".into());
        }
        Ok(())
    }
    fn report(&mut self, message: &str) {
        let message: String = term::scrub_lines(message).chars().take(768).collect();
        println!("workspace: {message}");
        if let Err(error) = vm_bridge::publish(self.dir, "provisioning", message.as_bytes()) {
            eprintln!("save workspace observation: {error}");
        }
    }
}

fn provisioning_observation(dir: &Path) -> Result<String> {
    match File::open(dir.join("provisioning")) {
        Ok(file) => {
            let mut message = String::new();
            io(
                file.take(4097).read_to_string(&mut message),
                "read provisioning observation",
            )?;
            if message.len() > 4096 {
                return Err("provisioning observation exceeds limit".into());
            }
            Ok(format!(
                "Last Open provisioning observation (not a live check):\n{message}"
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok("Open provisioning has no recorded observation.".into())
        }
        Err(error) => Err(format!("read provisioning observation: {error}")),
    }
}

fn cleanup_runtime(dir: &Path) -> Result<()> {
    for file in [
        "ctl",
        "screen",
        "keys",
        "tablet",
        "guest",
        "bridge",
        "provisioning",
    ] {
        match fs::remove_file(dir.join(file)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("remove stopped {file}: {e}")),
        }
    }
    Ok(())
}

fn prompt(terminal: &mut term::Terminal, title: &str) -> Result<Option<String>> {
    terminal.drain_input().map_err(|e| e.to_string())?;
    let mut value = String::new();
    loop {
        let (rows, cols) = terminal.size();
        let mut frame = term::Frame::new(rows, cols);
        frame.push_text(title, term::Style::bold());
        frame.push_text(&format!("> {value}_"), term::Style::PLAIN);
        frame.push_text("Enter accepts; Escape cancels", term::Style::dim());
        terminal.draw(frame.finish()).map_err(|e| e.to_string())?;
        let keys = terminal.read_keys().map_err(|e| e.to_string())?;
        if keys.is_empty() {
            return Ok(None);
        }
        for key in keys {
            match key {
                term::Key::Enter => return Ok(Some(value)),
                term::Key::Esc | term::Key::Ctrl('c') => return Ok(None),
                term::Key::Backspace => {
                    value.pop();
                }
                term::Key::Char(ch) if !ch.is_control() && value.len() < 4096 => value.push(ch),
                _ => {}
            }
        }
    }
}

/// Surface ordinary diagnostics in the TUI. Propagate allocation refusal to main.
fn status_or_error(result: Result<String>) -> Result<String> {
    match result {
        Err(error) if !error.is_empty() => Ok(error),
        other => other,
    }
}

fn tui(manager: &Manager) -> Result<()> {
    let mut terminal = term::Terminal::open().map_err(|e| e.to_string())?;
    let mut selected = 0usize;
    let mut status = String::from(
        "Prepare a template with ./build-vm NAME or import with i, then create with n.",
    );
    loop {
        let rows = manager.rows()?;
        selected = selected.min(rows.len().saturating_sub(1));
        let (height, width) = terminal.size();
        let mut frame = term::Frame::new(height, width);
        frame.push_text(
            "td-vm  Enter open · n new · i import · t templates · S stop · D delete · X cut power",
            term::Style::bar(term::CYAN),
        );
        frame.push_text("T terminal · h status · R resume · w workspace · W prepare · E enroll · C clone · l logs · v paste · c copy · f feed · s sharing · r refresh · q quit", term::Style::bar(term::CYAN));
        frame.push_text(TABLE_HEADER, term::Style::bold());
        let page = height.saturating_sub(8).max(1);
        let offset = selected.saturating_sub(page - 1);
        for (index, (_, row)) in rows.iter().enumerate().skip(offset).take(page) {
            let style = if index == selected {
                term::Style::PLAIN.with_invert()
            } else {
                term::Style::PLAIN
            };
            frame.push_text(row, style);
        }
        if rows.is_empty() {
            frame.push_text("No instances yet.", term::Style::dim());
        }
        frame.push_text(
            "Live means a td-vmm process exists. h inspects guest execution and disk faults.",
            term::Style::dim(),
        );
        frame.push_text(DISK_LEGEND, term::Style::dim());
        frame.push_text(&status, term::Style::fg(term::YELLOW));
        terminal.draw(frame.finish()).map_err(|e| e.to_string())?;
        let keys = terminal.read_keys().map_err(|e| e.to_string())?;
        if keys.is_empty() {
            return Ok(());
        }
        for key in keys {
            let current = rows.get(selected).map(|(name, _)| name.as_str());
            let operation = match key {
                term::Key::Char('q') | term::Key::Ctrl('c') => return Ok(()),
                term::Key::Up | term::Key::Char('k') => {
                    selected = selected.saturating_sub(1);
                    continue;
                }
                term::Key::Down | term::Key::Char('j') => {
                    selected = (selected + 1).min(rows.len().saturating_sub(1));
                    continue;
                }
                term::Key::Char('r') => {
                    status = "Refreshed".into();
                    continue;
                }
                term::Key::Char('i') => {
                    let Some(name) = prompt(&mut terminal, "Template name")? else {
                        break;
                    };
                    let Some(directory) = prompt(&mut terminal, "Raw image directory (bzImage, selector-initramfs.cpio, td-system.img, SHA256SUMS)")? else { break; };
                    terminal
                        .suspend(|| manager.import(&name, Path::new(&directory)))
                        .map_err(|e| e.to_string())?
                }
                term::Key::Char('n') => {
                    let templates = manager.entries("templates")?;
                    if templates.is_empty() {
                        status = "Import a template with i first".into();
                        break;
                    }
                    let Some(name) = prompt(&mut terminal, "New instance name")? else {
                        break;
                    };
                    let default = templates.first().ok_or("no template")?;
                    let Some(template) = prompt(
                        &mut terminal,
                        &format!("Template ({}) — blank uses {default}", templates.join(", ")),
                    )?
                    else {
                        break;
                    };
                    let template = if template.is_empty() {
                        default.as_str()
                    } else {
                        template.as_str()
                    };
                    let branch = if vm_git_profile::optional(&manager.root)?.is_some() {
                        let Some(branch) =
                            prompt(&mut terminal, &format!("Task branch — blank uses {name}"))?
                        else {
                            break;
                        };
                        Some(if branch.is_empty() {
                            name.clone()
                        } else {
                            branch
                        })
                    } else {
                        None
                    };
                    terminal
                        .suspend(|| {
                            manager.create_workspace(
                                &name,
                                template,
                                "4",
                                "8192",
                                branch.as_deref(),
                            )
                        })
                        .map_err(|e| e.to_string())?
                }
                term::Key::Char('W') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    let Some(branch) =
                        prompt(&mut terminal, &format!("Task branch — blank uses {name}"))?
                    else {
                        break;
                    };
                    let branch = if branch.is_empty() {
                        name
                    } else {
                        branch.as_str()
                    };
                    status = match manager.prepare_workspace(name, branch) {
                        Ok(_) => "Workspace plan saved. Press w for details; guest enrollment and cloning remain pending.".into(),
                        Err(error) if error.is_empty() => return Err(error),
                        Err(error) => error,
                    };
                    break;
                }
                term::Key::Char('E') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    status = match manager.enroll_workspace(name) {
                        Ok(_) => "Git key enrolled, task branch reserved and starting commit retained. Press w for details; cloning remains pending.".into(),
                        Err(error) if error.is_empty() => return Err(error),
                        Err(error) => error,
                    };
                    break;
                }
                term::Key::Char('C') if current.is_some() => {
                    status = match manager.clone_workspace(current.ok_or("no instance selected")?) {
                        Ok(message) => message,
                        Err(error) if error.is_empty() => return Err(error),
                        Err(error) => error,
                    };
                    break;
                }
                term::Key::Char('T') if current.is_some() => {
                    status =
                        match manager.workspace_terminal(current.ok_or("no instance selected")?) {
                            Ok(message) => message,
                            Err(error) if error.is_empty() => return Err(error),
                            Err(error) => error,
                        };
                    break;
                }
                term::Key::Char('t') => {
                    status = format!(
                        "Templates: {}. CLI: remove-template NAME removes an unused template.",
                        manager.entries("templates")?.join(", ")
                    );
                    break;
                }
                term::Key::Enter if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    terminal
                        .suspend(|| manager.start(name, true))
                        .map_err(|e| e.to_string())?
                }
                term::Key::Char('S') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    if prompt(
                        &mut terminal,
                        &format!("Shut down {name}? Running tasks will stop. Type yes"),
                    )?
                    .as_deref()
                        != Some("yes")
                    {
                        status = "Cancelled".into();
                    } else {
                        status = match manager.poweroff(name) {
                            Ok(message) => message,
                            Err(error) if error.is_empty() => return Err(error),
                            Err(error) => error,
                        };
                    }
                    break;
                }
                term::Key::Char('D' | 'X') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    let deleting = key == term::Key::Char('D');
                    let title = if deleting {
                        format!("Delete {name} and ALL its disk data? Unsubmitted work is unknown. Type {name} to confirm")
                    } else {
                        format!(
                            "Cut power to {name}? Unsaved work may be lost. Type {name} to confirm"
                        )
                    };
                    if prompt(&mut terminal, &title)?.as_deref() != Some(name) {
                        status = "Cancelled".into();
                        break;
                    }
                    terminal
                        .suspend(|| {
                            if deleting {
                                manager.delete(name)
                            } else {
                                manager.stop(name)
                            }
                        })
                        .map_err(|e| e.to_string())?
                }
                term::Key::Char('v') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    match vm_clipboard::capture(&mut terminal, name) {
                        Ok(bytes) => {
                            let Some(answer) = prompt(
                                &mut terminal,
                                &format!(
                                    "Send {} bytes to {name}'s clipboard? Type yes",
                                    bytes.len()
                                ),
                            )?
                            else {
                                break;
                            };
                            if answer != "yes" {
                                status = "Cancelled".into();
                                break;
                            }
                            manager.bridge(name, vm_wire::PUT, bytes).map(|_| ())
                        }
                        Err(error) => Err(error),
                    }
                }
                term::Key::Char('c') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    manager
                        .bridge(name, vm_wire::GET, Vec::new())
                        .and_then(|bytes| vm_clipboard::copy(&mut terminal, &bytes))
                }
                term::Key::Char('f') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    let Some(port) = prompt(
                        &mut terminal,
                        "Host td-feed port (run td-feed ensure-serve on host); off disables",
                    )?
                    else {
                        break;
                    };
                    terminal
                        .suspend(|| manager.feed(name, &port))
                        .map_err(|e| e.to_string())?
                }
                term::Key::Char('s') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    let Some(mode) =
                        prompt(&mut terminal, "Explicit clipboard transfers: on or off")?
                    else {
                        break;
                    };
                    terminal
                        .suspend(|| manager.sharing(name, &mode))
                        .map_err(|e| e.to_string())?
                }
                term::Key::Char('R') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    status = status_or_error(manager.resume(name))?;
                    break;
                }
                term::Key::Char('l' | 'h' | 'w') if current.is_some() => {
                    let name = current.ok_or("no instance selected")?;
                    let logs = if key == term::Key::Char('h') {
                        status_or_error(manager.status(name))?
                    } else if key == term::Key::Char('w') {
                        status_or_error(manager.workspace(name))?
                    } else {
                        manager.logs(name)?
                    };
                    let (height, width) = terminal.size();
                    let mut frame = term::Frame::new(height, width);
                    let title = if key == term::Key::Char('h') {
                        "td-vmm status snapshot — any key returns"
                    } else if key == term::Key::Char('w') {
                        "Workspace plan — any key returns"
                    } else {
                        "Log tail — any key returns"
                    };
                    frame.push_text(title, term::Style::bar(term::CYAN));
                    let lines: Vec<_> = logs.lines().collect();
                    for line in lines
                        .iter()
                        .skip(lines.len().saturating_sub(height.saturating_sub(2)))
                    {
                        frame.push_text(line, term::Style::PLAIN);
                    }
                    terminal.drain_input().map_err(|e| e.to_string())?;
                    terminal.draw(frame.finish()).map_err(|e| e.to_string())?;
                    terminal.read_keys().map_err(|e| e.to_string())?;
                    break;
                }
                _ => continue,
            };
            status = match operation {
                Ok(()) if key == term::Key::Char('c') => {
                    "Copy requested through the host terminal (requires OSC 52 support).".into()
                }
                Ok(()) => "Done".into(),
                Err(e) if e.is_empty() => return Err(e),
                Err(e) => e,
            };
            terminal.drain_input().map_err(|e| e.to_string())?;
            break;
        }
    }
}
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    fn limited(attempts: usize) -> td_alloc::Budget {
        td_alloc::Budget::with_reservation_limit(usize::MAX, attempts).unwrap()
    }

    fn sweep<T>(mut op: impl FnMut(usize) -> Result<T>) -> T {
        for attempts in 0..64 {
            match op(attempts) {
                Ok(value) => {
                    assert!(attempts > 0);
                    return value;
                }
                Err(error) => assert!(error.is_empty(), "{attempts}: {error}"),
            }
        }
        panic!("operation never admitted");
    }

    #[test]
    fn native_monitor_rejects_unbound_or_mismatched_reply_senders() {
        let peer = Some(Path::new("/instance/ctl"));
        assert!(Manager::check_reply_peer(peer, None).is_err());
        assert!(Manager::check_reply_peer(peer, Some(Path::new("/other/ctl"))).is_err());
    }

    #[test]
    fn refused_native_operations_preserve_the_disk_and_admit_stop_before_sending() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixDatagram;

        let root = td_fs::TempDir::new("vm-stop").unwrap();
        let fixture = Manager::new(limited(usize::MAX), &root).unwrap();
        let raw = root.join("source");
        fs::write(&raw, [0xa5; 512]).unwrap();
        fixture.create_native("guest", &raw).unwrap();
        let dir = fixture.instance("guest").unwrap();
        let lifetime = fixture.lock("run-guest").unwrap();
        {
            let manager = |n| Manager::existing(limited(n), &root);
            assert!(sweep(|n| manager(n)?.status("guest")).contains("starting"));
            let ctl = UnixDatagram::bind(dir.join("ctl")).unwrap();
            fs::set_permissions(dir.join("ctl"), fs::Permissions::from_mode(0o600)).unwrap();
            assert!(fixture.delete("guest").unwrap_err().contains("active"));
            ctl.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let responder = thread::spawn(move || {
                let mut packet = [0; 16];
                for (command, response) in [
                    (b"status", b"suspended".as_slice()),
                    (b"resume", b"resuming"),
                    (b"status", b"nospace"),
                    (b"resume", b"resuming"),
                    (b"resume", b"nospace"),
                    (b"status", b"suspended!"),
                    (b"resume", b"suspended"),
                ] {
                    let (n, peer) = ctl.recv_from(&mut packet).unwrap();
                    assert_eq!(&packet[..n], command);
                    ctl.send_to_addr(response, &peer).unwrap();
                }
                let n = ctl.recv(&mut packet).unwrap();
                assert_eq!(&packet[..n], b"stop");
                thread::sleep(Duration::from_millis(50));
                drop(lifetime);
            });
            assert!(sweep(|n| manager(n)?.status("guest")).contains("suspended"));
            assert!(sweep(|n| manager(n)?.resume("guest")).contains("resuming"));
            assert!(sweep(|n| manager(n)?.status("guest")).contains("nospace (free host space"));
            assert!(sweep(|n| manager(n)?.resume("guest")).contains("resuming"));
            assert!(fixture
                .resume("guest")
                .unwrap_err()
                .contains("invalid native monitor reply"));
            assert!(fixture
                .status("guest")
                .unwrap_err()
                .contains("invalid native monitor reply"));
            assert!(fixture
                .resume("guest")
                .unwrap_err()
                .contains("invalid native monitor reply"));
            sweep(|n| manager(n)?.stop("guest"));
            responder.join().unwrap();
            assert!(freed(
                || sweep(|n| manager(n)?.status("guest")).contains("stopped")
            ));
            sweep(|n| {
                let result = manager(n).and_then(|m| m.delete("guest"));
                if result.is_err() {
                    assert_eq!(fs::read(dir.join("disk.raw")).unwrap(), [0xa5; 512]);
                }
                result
            });
            assert!(!dir.exists());
        }
    }

    #[test]
    fn staging_cleanup_and_cli_admission_use_the_operation_allowance() {
        let root = td_fs::TempDir::new("vm-prune").unwrap();
        let fixture = Manager::new(limited(usize::MAX), &root).unwrap();
        let (stage, lease, guard) = fixture.staging("create").unwrap();
        drop(guard);
        sweep(|n| {
            let result = Manager::existing(limited(n), &root).and_then(|m| m.prune());
            if result.is_err() {
                assert!(lease.is_file());
            }
            result
        });
        // A lease a sibling's fork still holds is skipped, not removed.
        assert!(freed(|| {
            Manager::existing(limited(usize::MAX), &root)
                .and_then(|m| m.prune())
                .unwrap();
            !stage.exists()
        }));
        sweep(|n| run(limited(n), std::iter::once("--help".into())));
        assert!(status_or_error(Err(String::new())).is_err());
        assert_eq!(
            status_or_error(Err("ordinary diagnostic".into())).unwrap(),
            "ordinary diagnostic"
        );
    }

    /// A run lock as the supervisor inherits it: a plain descriptor the
    /// process keeps, never unlocked.
    fn inherited_lock(manager: &Manager, key: &str) -> File {
        let lock = manager.lock(key).unwrap();
        let file = lock.try_clone().unwrap();
        lock.hand_off();
        file
    }

    /// A dropped lock is free once no process holds its open file
    /// description, and a child another test is spawning shares each of
    /// ours until its exec.
    fn freed(mut free: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !free() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    #[test]
    fn provision_refusal_releases_its_lifetime_and_keeps_the_disk() {
        let root = td_fs::TempDir::new("vm-worker").unwrap();
        let manager = Manager::new(limited(usize::MAX), &root).unwrap();
        let dir = root.join("instances/guest");
        private_dir(&dir).unwrap();
        let disk = dir.join("disk.raw");
        fs::write(&disk, [0xa5; 512]).unwrap();
        let worker = vm_provision::Worker::start(
            limited(0),
            root.to_path_buf(),
            "guest".into(),
            inherited_lock(&manager, "run-guest"),
        );
        drop(worker);
        assert!(freed(|| !manager.active("guest").unwrap()));
        assert!(!dir.join("provisioning").exists());
        assert_eq!(fs::read(disk).unwrap(), [0xa5; 512]);
    }

    #[test]
    fn refused_native_creation_leaves_no_partial_disk_or_staging() {
        let root = td_fs::TempDir::new("vm-admit").unwrap();
        let raw = root.join("input");
        fs::write(&raw, [0xa5; 512]).unwrap();
        let mut created = false;
        (|| {
            for attempts in 0..64 {
                let made = Manager::new(limited(attempts), &root)
                    .and_then(|m| m.create_native("one", &raw));
                assert!(!fs::read_dir(&root).unwrap().any(|e| e
                    .unwrap()
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b"create-")));
                let dir = root.join("instances/one");
                match made {
                    Ok(()) => {
                        assert!(attempts > 0);
                        assert_eq!(fs::read(dir.join("disk.raw")).unwrap(), [0xa5; 512]);
                        assert_eq!(fs::read(dir.join("config")).unwrap(), b"td-vm-native-v1\n");
                        created = true;
                        break;
                    }
                    Err(why) => {
                        assert!(why.is_empty(), "{attempts}: {why}");
                        assert!(!dir.exists());
                    }
                }
            }
            assert!(created);
            for attempts in 0..64 {
                match Manager::existing(limited(attempts), &root).and_then(|m| m.rows()) {
                    Ok(rows) => {
                        assert!(attempts > 0);
                        assert_eq!(rows.len(), 1);
                        assert_eq!(rows[0].0, "one");
                        assert!(rows[0].1.contains("stopped") && rows[0].1.contains("KVM"));
                        return;
                    }
                    Err(why) => assert!(why.is_empty(), "{attempts}: {why}"),
                }
            }
            panic!("native instance listing never admitted");
        })();
    }

    /// The root is under `/dev/shm` (TESTING.md, "Synced fixture state on a
    /// loaded host"): the worker publishes its observation with a synced
    /// replace inside the wait below, and on a disk a loaded host's
    /// writeback can hold that one sync past it.
    #[test]
    fn automatic_worker_defers_contention_and_retains_only_its_own_lifetime() {
        let root = td_fs::TempDir::new_in(Path::new("/dev/shm"), "vm-worker").unwrap();
        let manager = Manager::new(td_alloc::Budget::new(usize::MAX).unwrap(), &root).unwrap();
        let dir = root.join("instances/worker");
        private_dir(&dir).unwrap();
        let key = vm_wire::workspace::example().host_key;
        let profile = vm_git_profile::Profile::parse(&format!("TDVM-GIT-PROFILE-1\nrepository=/srv/git/td.git\naddress=10.0.2.2\nport=22\nuser=test\nserver-uid=1001\nsocket=/home/test/.td-vm-registrar\nregistrar=/usr/local/libexec/td-vm-registrar\ngit=/bin/git\nhost-key={key}\nauthor-name=Fixture\nauthor-email=fixture@example.invalid\n")).unwrap();
        vm_workspace::Workspace::new("task", profile)
            .unwrap()
            .publish(&dir)
            .unwrap();
        let operation = manager.lock("instance-worker").unwrap();
        let worker = vm_provision::Worker::start(
            manager.admission.try_clone().unwrap(),
            root.to_path_buf(),
            "worker".into(),
            inherited_lock(&manager, "run-worker"),
        );
        thread::sleep(Duration::from_millis(250));
        assert!(manager.active("worker").unwrap());
        assert!(
            !dir.join("provisioning").exists(),
            "no attempt while another operation owns the instance"
        );
        drop(operation);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !dir.join("provisioning").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(fs::read_to_string(dir.join("provisioning"))
            .unwrap()
            .starts_with("Waiting for"));
        drop(worker);
        assert!(freed(|| !manager.active("worker").unwrap()));
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = env::temp_dir().join(format!(
                "tdvm-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn config() -> Config {
        Config {
            template: Some("base".into()),
            cpus: 4,
            memory: 8192,
        }
    }
    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|v| v.to_string_lossy().into_owned())
            .collect()
    }

    fn checksums(dir: &Path, disk: &str) {
        let mut manifest = String::new();
        for file in ["bzImage", "selector-initramfs.cpio", disk] {
            manifest.push_str(&format!(
                "{}  {file}\n",
                sha256::sha256_file(&dir.join(file)).unwrap()
            ));
        }
        fs::write(dir.join("SHA256SUMS"), manifest).unwrap();
    }

    #[test]
    fn import_checks_copies_and_creation_verifies_each_private_disk() {
        use std::os::unix::fs::{FileExt, PermissionsExt};
        let root = td_fs::TempDir::new("vm-import").unwrap();
        let manager = Manager::new(limited(usize::MAX), &root).unwrap();
        let source = root.join("source");
        private_dir(&source).unwrap();
        for file in [KERNEL, INITRD, IMAGE] {
            fs::write(source.join(file), [7; 512]).unwrap();
        }
        checksums(&source, IMAGE);
        fs::write(source.join(KERNEL), b"truncated").unwrap();
        assert!(manager
            .import("bad", &source)
            .unwrap_err()
            .contains("checksum mismatch"));
        fs::write(source.join(KERNEL), [7; 512]).unwrap();
        let manifest = fs::read_to_string(source.join("SHA256SUMS")).unwrap();
        fs::write(source.join("SHA256SUMS"), format!("{manifest}{manifest}")).unwrap();
        assert!(manager
            .import("bad", &source)
            .unwrap_err()
            .contains("duplicate"));
        fs::write(source.join("SHA256SUMS"), manifest).unwrap();
        manager.import("base", &source).unwrap();
        assert!(manager.import("base", &source).is_err());
        let disk = manager.template("base").unwrap().join("disk.raw");
        assert_eq!(fs::metadata(&disk).unwrap().mode() & 0o777, 0o400);
        assert!(manager.create("bad", "base", "9", "4096").is_err());
        assert!(manager.create("bad", "base", "1", "16385").is_err());
        for value in ["one", "two"] {
            manager.create(value, "base", "2", "4096").unwrap();
        }
        let first = manager.instance("one").unwrap().join("disk.raw");
        let second = manager.instance("two").unwrap().join("disk.raw");
        File::options()
            .write(true)
            .open(&first)
            .unwrap()
            .write_all_at(b"one", 0)
            .unwrap();
        assert_eq!(fs::read(&second).unwrap(), [7; 512]);
        assert_eq!(fs::read(&disk).unwrap(), [7; 512]);
        assert!(manager.remove_template("base").is_err());
        fs::set_permissions(&disk, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&disk, [3; 512]).unwrap();
        assert!(manager
            .create("bad", "base", "2", "4096")
            .unwrap_err()
            .contains("checksum mismatch"));
        assert!(!root.join("instances/bad").exists());
        let held = td_vm::disk::lock_idle(&second).unwrap();
        assert!(manager.delete("two").is_err());
        drop(held);
        manager.delete("two").unwrap();
        manager.delete("one").unwrap();
        manager.remove_template("base").unwrap();
    }

    #[test]
    fn old_images_are_not_opened_or_deleted() {
        let root = td_fs::TempDir::new("vm-legacy").unwrap();
        let manager = Manager::new(limited(usize::MAX), &root).unwrap();
        for area in ["instances", "templates"] {
            let dir = root.join(area).join("old");
            private_dir(&dir).unwrap();
            fs::write(dir.join("disk.qcow2"), b"retained").unwrap();
        }
        assert!(manager.start("old", true).is_err());
        assert!(manager.delete("old").is_err());
        assert!(manager.remove_template("old").is_err());
        assert!(root.join("instances/old/disk.qcow2").exists());
        assert!(root.join("templates/old/disk.qcow2").exists());
    }

    #[test]
    fn names_and_metadata_refuse_path_and_option_injection() {
        for bad in [
            "", "../other", "-control", "a/b", "a.b", "a b", "a\n", "A", "a;true",
        ] {
            assert!(name(bad).is_err(), "{bad:?}");
        }
        assert!(name("worker-01").is_ok());
        assert!(name(&"a".repeat(33)).is_err());
        for bad in ["/tmp/x,y", "/tmp/x\ny", "/tmp/%h", "/tmp/\"x", "/tmp/\\x"] {
            assert!(path_text(Path::new(bad)).is_err());
        }
        let scratch = Scratch::new();
        config().write(&scratch.0).unwrap();
        assert_eq!(
            Config::read(&UNLIMITED, &scratch.0)
                .unwrap()
                .template
                .as_deref(),
            Some("base")
        );
        fs::write(
            scratch.0.join("config"),
            "td-vm-graphical-v2\n../base\n4\n8192\n",
        )
        .unwrap();
        assert!(Config::read(&UNLIMITED, &scratch.0).is_err());
        fs::write(scratch.0.join("config"), "x".repeat(65537)).unwrap();
        assert!(Config::read(&UNLIMITED, &scratch.0).is_err());
    }

    #[test]
    fn private_state_and_locks_refuse_aliases_and_serialize_only_one_instance() {
        let scratch = Scratch::new();
        let manager = Manager::new(td_alloc::Budget::new(usize::MAX).unwrap(), &scratch.0).unwrap();
        let lock = manager.lock("instance-one").unwrap();
        assert!(manager.lock("instance-one").is_err());
        assert!(manager.lock("instance-two").is_ok());
        assert!(!manager.active("pending").unwrap());
        let lifetime = manager.lock("run-pending").unwrap();
        assert!(manager.active("pending").unwrap());
        drop(lifetime);
        assert!(freed(|| !manager.active("pending").unwrap()));
        drop(lock);
        assert!(freed(|| manager.lock("instance-one").is_ok()));
        symlink(&scratch.0, scratch.0.join("alias")).unwrap();
        assert!(Manager::new(
            td_alloc::Budget::new(usize::MAX).unwrap(),
            &scratch.0.join("alias")
        )
        .is_err());
        symlink(&scratch.0, scratch.0.join("instances/evil")).unwrap();
        assert!(manager.instance("evil").is_err());
        assert!(manager.delete("../templates").is_err());
    }

    #[test]
    fn supervisor_and_viewer_diagnostics_append_after_reset() {
        let dir = td_fs::TempDir::new("vm-log").unwrap();
        let path = dir.join("supervisor.log");
        fs::write(&path, b"old").unwrap();
        let mut supervisor = private_log(&path, false).unwrap();
        let mut viewer = private_log(&path, true).unwrap();
        viewer.write_all(b"viewer\n").unwrap();
        supervisor.write_all(b"monitor\n").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"viewer\nmonitor\n");
        assert!(private_log(&dir, false).is_err());
    }

    #[test]
    fn supervisor_waiter_reports_spawn_failure_and_reaps_success() {
        let missing = reap_command(Command::new("/no-such-td-vm-supervisor"), None).unwrap();
        assert!(missing
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .is_err());
        let mut child = Command::new(env::current_exe().unwrap());
        child
            .arg("--list")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let completion = reap_command(child, None).unwrap();
        assert!(completion
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .success());
    }

    #[test]
    fn a_lease_stays_with_its_child_and_comes_back_when_none_spawns() {
        let root = td_fs::TempDir::new("vm-lease").unwrap();
        let path = root.join("viewer-guest");
        let missing = reap_command(
            Command::new("/no-such-td-vmm-viewer"),
            Some(held_lock(&path, "viewer", false).unwrap()),
        )
        .unwrap();
        assert!(missing
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .is_err());
        drop(held_lock(&path, "viewer", false).unwrap());
        let mut child = Command::new("sleep");
        child.arg("5").stdout(Stdio::null()).stderr(Stdio::null());
        let completion = reap_command(child, Some(held_lock(&path, "viewer", false).unwrap()));
        thread::sleep(Duration::from_secs(1));
        // The child holds its lease once the guard hands it off (before
        // then the guard does, so a slow spawn cannot fail this).
        let busy = optional_lock(&path, "viewer", false).unwrap().is_none();
        assert!(completion
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap()
            .unwrap()
            .success());
        assert!(busy);
        // A sibling test's fork may keep a copy of the description briefly.
        assert!(freed(|| optional_lock(&path, "viewer", false)
            .unwrap()
            .is_some()));
    }

    #[test]
    fn graphical_launch_uses_native_devices() {
        let root = td_fs::TempDir::new("vm-args").unwrap();
        let manager = Manager::new(limited(usize::MAX), &root).unwrap();
        let command = manager
            .desktop_command(Path::new("/instance"), Path::new("/base"), &config())
            .unwrap();
        assert_eq!(command.get_program(), "td-vmm");
        assert_eq!(
            args(&command),
            [
                "/base/bzImage",
                "/base/selector-initramfs.cpio",
                "console=ttyS0 rdinit=/init",
                "--memory-mib",
                "8192",
                "--cpus",
                "4",
                "--acpi",
                "--net",
                "user",
                "--sound",
                "silent",
                "--pause-on-full",
                "--disk-rw",
                "/instance/disk.raw",
                "--control",
                "/instance/ctl",
                "--screen",
                "/instance/screen",
                "--keyboard",
                "/instance/keys",
                "--pointer",
                "/instance/tablet",
                "--vm-port",
                "/instance/guest"
            ]
        );
    }

    #[test]
    fn pruning_skips_live_staging_and_status_does_not_require_catalog_lock() {
        let scratch = Scratch::new();
        let manager = Manager::new(td_alloc::Budget::new(usize::MAX).unwrap(), &scratch.0).unwrap();
        let (staging, _lease, guard) = manager.staging("import").unwrap();
        manager.prune().unwrap();
        assert!(staging.exists());
        let catalog = manager.lock("catalog").unwrap();
        assert!(manager.prune().is_err());
        manager.list().unwrap();
        manager.templates().unwrap();
        drop(catalog);
        drop(guard);
        assert!(freed(|| {
            manager.prune().unwrap();
            !staging.exists()
        }));
        assert!(!fs::read_dir(manager.root.join("locks"))
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("stage-")));
        let absent = scratch.0.join("absent");
        assert!(Manager::existing(td_alloc::Budget::new(usize::MAX).unwrap(), &absent).is_err());
        assert!(!absent.exists());
    }
}
