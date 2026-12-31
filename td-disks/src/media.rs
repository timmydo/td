//! Removable media: USB mass storage and SD/MMC cards, mounted for the
//! session owner while the session is unlocked (DESIGN.md, "Removable
//! media").
//!
//! Two halves. `serve` runs as root and owns every mount; it answers one
//! request per connection on a socket only the owner may open. `watch`
//! runs as the owner inside the session, asks the compositor whether the
//! session is locked, and asks `serve` to mount what appears. `serve` reads
//! no medium's bytes itself: `identify_stdin` does, as a worker of its own
//! holding only the device root opened.

use crate::probe;
use crate::raw::{self, attribute, told, under, write::Wait};
use crate::setting::Hex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
#[cfg(test)]
use td_disks_model::media::MAX_LABEL;
use td_disks_model::media::{self as model, printable, trimmed, Check, Request};
pub use td_disks_model::media::{
    exfat, ext4_refusal, fat, iso9660, label_name, lock_reply, media_name, parse_identity,
    private_group, step, udf, unprivileged, Lock, Media,
};

const NOFOLLOW_NONBLOCK: i32 = 0o400000 | 0o4000;
const MAX_REQUEST: u64 = 256;
const MAX_REPLY: u64 = 64 << 10;
const MAX_ENTRIES: usize = 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// A whole request, however it trickles in.
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);
/// The identify worker's reads of a device that may stall. A stopped disk
/// takes 5 to 20 seconds to spin up; other media wait meanwhile, so a slower
/// one is asked again rather than waited for longer.
pub const IDENTIFY_DEADLINE: Duration = Duration::from_secs(30);
/// How often the watcher asks for a medium that did not answer in time.
const IDENTIFY_TRIES: usize = 4;
/// How `serve` ends the reply about one.
const UNANSWERED: &str = "did not answer in time";
/// How `serve` ends the refusal of a disk that a child of its has whole.
const HELD: &str = " is being read or written whole";
/// The identify worker's whole reply: a word and a mapped label.
const MAX_IDENTITY: u64 = 256;
/// What the identify worker runs as. No account names it and nothing else
/// runs as it: td-time's network worker is 65534, and a shared uid could
/// signal or trace it. `system_def_is_self_consistent` names this value too.
const IDENTIFY_UID: u32 = 65532;
/// The worker's verb, shared by the spawner and `main`'s router.
pub const IDENTIFY_VERB: &str = "media-identify";
/// `/bin/mount` and `/bin/umount`, journal replay included.
const CHILD_DEADLINE: Duration = Duration::from_secs(60);
/// How long a client waits for a reply. Every step of `serve` has its own
/// deadline and a daemon that ends closes the stream, so this only has to
/// outlast an eject of several partitions behind another request.
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);
/// How often root opens each USB disk so a card reader notices a card.
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(2);
/// How `run` ends the error of a child past `CHILD_DEADLINE`.
const TIMED_OUT: &str = "timed out";
const TICK: Duration = Duration::from_millis(250);
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
const ISO_SECTOR: u64 = 2048;

/// What one opened device holds, and its label.
pub fn identify(device: &File) -> io::Result<Option<(Media, Option<String>)>> {
    let mut volume = vec![0u8; ISO_SECTOR as usize * 16];
    if device.read_exact_at(&mut volume, 16 * ISO_SECTOR).is_ok() {
        if udf(&volume, 2048) || udf(&volume, 4096) {
            return Ok(Some((Media::Udf, None)));
        }
        if let Some(label) = volume.get(..ISO_SECTOR as usize).and_then(iso9660) {
            return Ok(Some((Media::Iso9660, label)));
        }
    }
    let mut boot = [0u8; 512];
    if device.read_exact_at(&mut boot, 0).is_ok() {
        if exfat(&boot) {
            return Ok(Some((Media::Exfat, None)));
        }
        if let Some(label) = fat(&boot) {
            return Ok(Some((Media::Vfat, label)));
        }
    }
    let mut ext = [0u8; 1024];
    if device.read_exact_at(&mut ext, 1024).is_ok() && probe::ext4(&ext).is_some() {
        if let Some(why) = ext4_refusal(&ext) {
            return Err(io::Error::other(format!("its ext4 superblock {why}")));
        }
        return Ok(Some((Media::Ext4, ext.get(120..136).and_then(trimmed))));
    }
    Ok(None)
}

/// What a worker found, as the one line root reads: `none`, `ok WORD`,
/// `ok WORD LABEL` with the label already a mount-point name, or
/// `error WHY`.
pub fn identity_line(found: &io::Result<Option<(Media, Option<String>)>>) -> String {
    match found {
        Ok(None) => "none\n".into(),
        Ok(Some((media, label))) => match label.as_deref().and_then(label_name) {
            Some(label) => format!("ok {} {label}\n", media.word()),
            None => format!("ok {}\n", media.word()),
        },
        Err(error) => format!("error {}\n", printable(&error.to_string())),
    }
}

/// The `media-identify` worker: identify the device on stdin and print
/// `identity_line`. Root opened that device and validated it; this holds
/// nothing else of root's.
pub fn identify_stdin() -> Result<(), String> {
    let status = fs::read_to_string("/proc/self/status").map_err(|e| e.to_string())?;
    if !unprivileged(&status) {
        return Err(format!(
            "{IDENTIFY_VERB} refuses to read a medium with privilege"
        ));
    }
    let device = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(File::from)
        .map_err(|e| e.to_string())?;
    let line = identity_line(&identify(&device));
    io::stdout()
        .write_all(line.as_bytes())
        .map_err(|e| e.to_string())
}

/// SIGKILL waits out an uninterruptible read or mount(2), so the reaping is
/// another thread's, never the caller's.
fn abandon(mut child: Child) {
    let _ = child.kill();
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = child.wait();
    });
}

/// The whole disk's sysfs directory for a disk or one of its partitions.
fn whole(entry: &Path) -> io::Result<PathBuf> {
    let real = fs::canonicalize(entry)?;
    if !real.join("partition").exists() {
        return Ok(real);
    }
    real.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("a partition without a disk"))
}

/// An SD card on an MMC host. Soldered eMMC reports `MMC` and is a
/// machine's own storage, never removable media.
fn on_mmc(entry: &Path) -> io::Result<bool> {
    let real = fs::canonicalize(entry)?;
    let on_host = real.components().any(|part| {
        part.as_os_str()
            .to_str()
            .is_some_and(|text| text.starts_with("mmc"))
    });
    Ok(on_host && sysfs_text(&whole(entry)?.join("device/type"))? == "SD")
}

fn sysfs_text(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?.take(129).read_to_string(&mut text)?;
    Ok(text.trim_end().to_string())
}

/// Whether `name` under `sys` is removable media that may hold a
/// filesystem now: on USB or MMC, not held, not a partitioned whole disk,
/// and with media in it (a card reader reports size 0 when empty).
pub fn candidate(sys: &Path, name: &str) -> bool {
    let entry = sys.join(name);
    model::candidate(name, |check| match check {
        Check::Removable => {
            probe::on_usb(&entry).unwrap_or(false) || on_mmc(&entry).unwrap_or(false)
        }
        Check::Unheld => {
            fs::read_dir(entry.join("holders")).is_ok_and(|mut held| held.next().is_none())
        }
        Check::Unpartitioned => !probe::partitioned(&entry, name).unwrap_or(true),
        Check::Present => {
            sysfs_text(&entry.join("size")).is_ok_and(|size| size != "0" && !size.is_empty())
        }
    })
}

/// Every candidate under `sys`, sorted.
pub fn candidates(sys: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(sys)
        .map(|entries| {
            entries
                .take(MAX_ENTRIES)
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| candidate(sys, name))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Where `serve` reads and mounts; tests point it at a tree.
pub struct Serve {
    pub socket: PathBuf,
    pub root: PathBuf,
    pub sys: PathBuf,
    pub dev: PathBuf,
    pub mounts: PathBuf,
    pub mount: PathBuf,
    pub umount: PathBuf,
    /// The program that serves `IDENTIFY_VERB` and the raw verbs.
    pub worker: PathBuf,
    /// How long that program has, spawn to exit.
    pub identify_deadline: Duration,
    pub uid: u32,
    pub gid: u32,
    pub user: String,
    pub jobs: Mutex<Vec<Job>>,
}

/// A child of `serve` that has one whole disk claimed (raw.rs).
pub struct Job {
    disk: String,
    sequence: u64,
    /// What was mounted from the disk before, to be mounted again.
    mounted: Vec<String>,
    /// A write's record, by which one that never began is known.
    wait: Option<Wait>,
    child: Child,
}

/// What a child is started for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Raw {
    Read,
    Write,
}

/// A disk that may be claimed whole: its sequence number and what `serve`
/// unmounted from it.
pub struct Admitted {
    pub sequence: u64,
    pub mounted: Vec<String>,
}

pub const SOCKET: &str = "/run/td-disks/media";

/// The owner's name and primary group from `/etc/passwd`.
pub fn account(passwd: &str, uid: u32) -> Option<(String, u32)> {
    let admission = td_alloc::Alloc::UNLIMITED;
    account_in(&admission, passwd, uid).ok().flatten()
}

fn account_in(
    admission: &td_alloc::Alloc,
    passwd: &str,
    uid: u32,
) -> Result<Option<(String, u32)>, td_alloc::Error> {
    model::owner(passwd, uid)
        .map(|(name, gid)| Ok((td_alloc::string_in(admission, name)?, gid)))
        .transpose()
}

impl Serve {
    pub fn system(uid: u32) -> Result<Self, String> {
        let passwd = fs::read_to_string("/etc/passwd").map_err(|e| format!("/etc/passwd: {e}"))?;
        let admission = td_alloc::Alloc::UNLIMITED;
        let (user, gid) = account_in(&admission, &passwd, uid)
            .map_err(|_| {
                let _ = io::stderr().write_all(b"td-disks: media owner storage refused\n");
                String::new()
            })?
            .ok_or("the media owner has no account")?;
        let group = fs::read_to_string("/etc/group").map_err(|e| format!("/etc/group: {e}"))?;
        if !private_group(&group, &user, gid) {
            return Err("the media owner's primary group is not its own".into());
        }
        Ok(Self {
            socket: SOCKET.into(),
            root: PathBuf::from("/run/media").join(&user),
            sys: "/sys/class/block".into(),
            dev: "/dev".into(),
            mounts: "/proc/self/mounts".into(),
            mount: "/bin/mount".into(),
            umount: "/bin/umount".into(),
            worker: "/bin/td-disks".into(),
            identify_deadline: IDENTIFY_DEADLINE,
            uid,
            gid,
            user,
            jobs: Mutex::default(),
        })
    }

    /// `(device name, mount-point name)` of each mount this owns.
    fn owned(&self) -> Result<Vec<(String, String)>, String> {
        Ok(crate::mounts(&self.mounts, Vec::new())?
            .iter()
            .filter_map(|(source, target)| {
                let leaf = Path::new(target).strip_prefix(&self.root).ok()?;
                let leaf = leaf.to_str()?;
                if leaf.is_empty() || leaf.contains('/') {
                    return None;
                }
                let device = Path::new(source).strip_prefix(&self.dev).ok()?.to_str()?;
                if device.contains('/') {
                    return None;
                }
                Some((device.to_string(), leaf.to_string()))
            })
            .collect())
    }

    /// Run `program`, killed past `CHILD_DEADLINE`, so a stalled device
    /// cannot hold every other medium's request.
    fn run(&self, program: &Path, args: &[&str]) -> Result<(), String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{}: {e}", program.display()))?;
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < CHILD_DEADLINE => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Ok(None) => {
                    abandon(child);
                    return Err(format!("{} {TIMED_OUT}", program.display()));
                }
                Err(e) => return Err(format!("{}: {e}", program.display())),
            }
        };
        if status.success() {
            return Ok(());
        }
        let mut stderr = String::new();
        if let Some(pipe) = child.stderr.take() {
            let _ = pipe.take(4096).read_to_string(&mut stderr);
        }
        Err(stderr.trim_end().to_string())
    }

    /// What `device` holds, asked of a worker that has it as stdin and
    /// nothing else of root's. A hostile medium's bytes meet that parser, not
    /// this process; a stall or a crash there costs this request and not the
    /// daemon. Below root there is no identity to change to, which is how a
    /// test runs this.
    pub fn identify_confined(
        &self,
        device: File,
    ) -> Result<Option<(Media, Option<String>)>, String> {
        identify_by_worker(&self.worker, self.identify_deadline, device)
    }
}

pub fn identify_by_worker(
    worker: &Path,
    deadline: Duration,
    device: File,
) -> Result<Option<(Media, Option<String>)>, String> {
    let (mut reader, writer) = UnixStream::pair().map_err(|e| e.to_string())?;
    reader.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut command = Command::new(worker);
    command
        .arg(IDENTIFY_VERB)
        .env_clear()
        .current_dir("/")
        .stdin(device)
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::null());
    if fs::metadata("/proc/self").map_err(|e| e.to_string())?.uid() == 0 {
        command.uid(IDENTIFY_UID).gid(IDENTIFY_UID);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{IDENTIFY_VERB}: {e}"))?;
    // The command keeps its copy of the writer, which would hide EOF.
    drop(command);
    // Polled on this thread, so what survives a deadline is at most the one
    // reaper: a stalled worker, or a descendant holding the socket, pins
    // nothing else of root's.
    let started = Instant::now();
    let mut reply = Vec::new();
    let mut buffer = [0u8; MAX_IDENTITY as usize + 1];
    let mut ended = false;
    let status = loop {
        if !ended {
            match reader.read(&mut buffer) {
                Ok(0) => ended = true,
                Ok(read) => {
                    reply.extend_from_slice(buffer.get(..read).unwrap_or(&[]));
                    if reply.len() as u64 > MAX_IDENTITY {
                        abandon(child);
                        return Err(format!("{IDENTIFY_VERB} answered too much"));
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    abandon(child);
                    return Err(format!("{IDENTIFY_VERB}: {error}"));
                }
            }
        }
        if ended {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => {
                    abandon(child);
                    return Err(format!("{IDENTIFY_VERB}: {error}"));
                }
            }
        }
        if started.elapsed() >= deadline {
            abandon(child);
            return Err(format!("the device {UNANSWERED}"));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if !status.success() {
        return Err(format!("{IDENTIFY_VERB} failed"));
    }
    parse_identity(&String::from_utf8_lossy(&reply))
}

impl Serve {
    /// `/run/media` root-owned 0755, and the owner's directory beneath it
    /// root-owned too, so no mount point can be swapped for a link, with
    /// the owner's private group at 0750, so no other account reads a
    /// disc's or an ext4 stick's files.
    fn prepare(&self) -> Result<(), String> {
        let parent = self.root.parent().unwrap_or(&self.root);
        for (dir, mode, gid) in [(parent, 0o755, 0), (self.root.as_path(), 0o750, self.gid)] {
            match fs::DirBuilder::new().mode(mode).create(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
            let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
            if !meta.is_dir() || meta.uid() != 0 {
                return Err(format!("untrusted media directory {}", dir.display()));
            }
            // Only a directory nobody else could ever write is repaired: one
            // that was writable may hold planted mount points.
            if meta.mode() & 0o022 != 0 {
                return Err(format!("untrusted media directory {}", dir.display()));
            }
            if meta.gid() != gid || meta.mode() & 0o7777 != mode {
                std::os::unix::fs::lchown(dir, None, Some(gid))
                    .and_then(|()| fs::set_permissions(dir, fs::Permissions::from_mode(mode)))
                    .map_err(|e| format!("{}: {e}", dir.display()))?;
            }
        }
        Ok(())
    }

    /// Whether the disk `disk` also carries something the system uses: a
    /// partition, or the disk itself, held (device-mapper, md) or mounted
    /// anywhere but beneath the owner's media directory. A td installed
    /// to a USB disk or an eMMC card keeps its EFI system partition, and
    /// its root, out of the owner's hands this way.
    fn system_disk(&self, disk: &str) -> Result<bool, String> {
        let entry = self.sys.join(disk);
        let mut members = vec![disk.to_string()];
        for child in fs::read_dir(&entry)
            .map_err(|e| format!("{disk}: {e}"))?
            .take(MAX_ENTRIES)
        {
            let child = child.map_err(|e| format!("{disk}: {e}"))?;
            let Ok(name) = child.file_name().into_string() else {
                continue;
            };
            if name.len() > disk.len()
                && name.starts_with(disk)
                && child.path().join("partition").exists()
            {
                members.push(name);
            }
        }
        let mounts = crate::mounts(&self.mounts, Vec::new())?;
        for member in &members {
            let held = fs::read_dir(entry.join(member).join("holders"))
                .or_else(|_| fs::read_dir(self.sys.join(member).join("holders")))
                .is_ok_and(|mut held| held.next().is_some());
            let node = self.dev.join(member);
            let elsewhere = mounts.iter().any(|(source, target)| {
                Path::new(source) == node && !Path::new(target).starts_with(&self.root)
            });
            if held || elsewhere {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether `sys` says that `name` is on USB or an SD card.
    fn removable(&self, name: &str) -> bool {
        let entry = under(&self.sys, name);
        media_name(name)
            && (probe::on_usb(&entry).unwrap_or(false) || on_mmc(&entry).unwrap_or(false))
    }

    /// Refused while a child has the whole disk `disk`.
    fn free(&self, disk: &str) -> Result<(), String> {
        let jobs = self.jobs.lock().map_err(|_| String::new())?;
        if jobs.iter().any(|job| job.disk == disk) {
            return Err(told(format_args!("{disk}{HELD}")));
        }
        Ok(())
    }

    /// Whether the whole disk `name` may be claimed for its owner, with
    /// everything of it unmounted. A refusal leaves it mounted as it was.
    pub fn admit(&self, name: &str) -> Result<Admitted, String> {
        let entry = under(&self.sys, name);
        if !self.removable(name) {
            return Err(told(format_args!("{name} is not removable media")));
        }
        let disk = self.disk(name)?;
        if disk != name {
            return Err(told(format_args!(
                "{name} is a partition; name its whole disk, {disk}"
            )));
        }
        if attribute(&under(&entry, "size")).is_none_or(|size| size == "0") {
            return Err(told(format_args!("{name} has no medium in it")));
        }
        self.free(name)?;
        if self.system_disk(name)? {
            return Err(told(format_args!(
                "{name} carries the system's own filesystems"
            )));
        }
        let sequence = self
            .sequence(name)
            .ok_or_else(|| told(format_args!("{name} has no sequence number")))?;
        let mut admitted = Admitted {
            sequence,
            mounted: Vec::new(),
        };
        for (device, leaf) in self.owned()? {
            if self.disk(&device).ok().as_deref() != Some(name) {
                continue;
            }
            let unmounted = self.unmount(&leaf).and_then(|_| {
                td_alloc::push_in(&raw::admission(), &mut admitted.mounted, device)
                    .map_err(|_| String::new())
            });
            if let Err(error) = unmounted {
                self.remount(name, &admitted);
                return Err(error);
            }
        }
        Ok(admitted)
    }

    fn sequence(&self, disk: &str) -> Option<u64> {
        attribute(&under(&under(&self.sys, disk), "diskseq"))?
            .parse()
            .ok()
    }

    /// Mount again what `admit` unmounted, unless another disk has come.
    fn remount(&self, disk: &str, admitted: &Admitted) {
        for device in &admitted.mounted {
            if self.sequence(disk) != Some(admitted.sequence) {
                return;
            }
            if let Err(error) = self.mount(device) {
                let _ = writeln!(io::stderr(), "td-disks: mount {device} again: {error}");
            }
        }
    }

    /// Start `verb` for the whole disk `name` with the caller as its stdin.
    /// Whatever ends early, the caller reads why and finds its media mounted.
    fn raw(&self, caller: UnixStream, what: Raw, name: &str) -> Result<(), String> {
        let refused = |why: String| {
            let _ = raw::say(&caller, format_args!("error {}", printable(&why)));
            why
        };
        let admitted = self.admit(name).map_err(refused)?;
        let started = self.start(&caller, what, name, &admitted);
        if let Err(error) = started {
            self.remount(name, &admitted);
            return Err(refused(error));
        }
        Ok(())
    }

    fn start(
        &self,
        caller: &UnixStream,
        what: Raw,
        name: &str,
        admitted: &Admitted,
    ) -> Result<(), String> {
        let text = |error: io::Error| told(format_args!("start {name}'s child: {error}"));
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut number = [0; 20];
        let sequence = td_alloc::format_into(&mut number, format_args!("{}", admitted.sequence))
            .map_err(|_| String::new())?;
        // Everything that can fail does so before the child exists.
        let disk = td_alloc::string_in(&admission, name).map_err(|_| String::new())?;
        let mut mounted = Vec::new();
        for device in &admitted.mounted {
            let device = td_alloc::string_in(&admission, device).map_err(|_| String::new())?;
            td_alloc::push_in(&admission, &mut mounted, device).map_err(|_| String::new())?;
        }
        let mut jobs = self.jobs.lock().map_err(|_| String::new())?;
        td_alloc::reserve_vec(&admission, &mut jobs, 1).map_err(|_| String::new())?;
        let stdin = OwnedFd::from(caller.try_clone().map_err(text)?);
        let mut command = Command::new(&self.worker);
        command
            .env_clear()
            .current_dir("/")
            .stdin(stdin)
            .stdout(Stdio::null());
        let wait = match what {
            Raw::Read => {
                command.args([raw::read::VERB, name, sequence]);
                None
            }
            Raw::Write => {
                let id = raw::write::draw().map_err(text)?;
                let mut text_of = [0; 32];
                let word = td_alloc::format_into(&mut text_of, format_args!("{}", Hex(&id)))
                    .map_err(|_| String::new())?;
                command.args([raw::write::VERB, name, sequence, word]);
                let wait = Wait::new(&self.records(), &id);
                wait.create().map_err(text)?;
                Some(wait)
            }
        };
        let child = command.spawn().map_err(|error| {
            if let Some(wait) = &wait {
                wait.remove();
            }
            text(error)
        })?;
        td_alloc::push_in(
            &admission,
            &mut jobs,
            Job {
                disk,
                sequence: admitted.sequence,
                mounted,
                wait,
                child,
            },
        )
        .map_err(|_| String::new())
    }

    /// Root's directory with the records of writes, beside the socket:
    /// `setting::WRITES`.
    fn records(&self) -> PathBuf {
        let run = self.socket.parent().unwrap_or(Path::new("/run/td-disks"));
        under(run, "writes")
    }

    /// Finish the jobs whose child has ended, however it did. A disk that
    /// was not written to has its media mounted again.
    pub fn reap(&self) {
        loop {
            let ended = {
                let Ok(mut jobs) = self.jobs.lock() else {
                    return;
                };
                let ended = jobs
                    .iter_mut()
                    .position(|job| !matches!(job.child.try_wait(), Ok(None)));
                ended.map(|at| jobs.swap_remove(at))
            };
            let Some(job) = ended else { return };
            if job.wait.is_some_and(|wait| !wait.remove()) {
                continue;
            }
            self.remount(
                &job.disk,
                &Admitted {
                    sequence: job.sequence,
                    mounted: job.mounted,
                },
            );
        }
    }

    /// Mount `name`, rechecking everything the watcher could not.
    pub fn mount(&self, name: &str) -> Result<String, String> {
        if !candidate(&self.sys, name) {
            return Err(format!("{name} is not removable media"));
        }
        self.free(&self.disk(name)?)?;
        if self.system_disk(&self.disk(name)?)? {
            return Err(format!("{name} shares a disk with the system's own"));
        }
        let owned = self.owned()?;
        if let Some((_, leaf)) = owned.iter().find(|(device, _)| device == name) {
            return Ok(self.root.join(leaf).display().to_string());
        }
        let node = self.dev.join(name);
        let expected = sysfs_text(&self.sys.join(name).join("dev"))
            .ok()
            .and_then(|text| probe::device_number(&text))
            .ok_or_else(|| format!("{name} has no device number"))?;
        let before = fs::symlink_metadata(&node).map_err(|e| format!("{}: {e}", node.display()))?;
        if !probe::same(&before, expected) {
            return Err(format!("{} disagrees with sysfs", node.display()));
        }
        if crate::mounts(&self.mounts, Vec::new())?
            .iter()
            .any(|(source, _)| Path::new(source) == node)
        {
            return Err(format!("{name} is already mounted elsewhere"));
        }
        let device = OpenOptions::new()
            .read(true)
            .custom_flags(NOFOLLOW_NONBLOCK)
            .open(&node)
            .map_err(|e| format!("{}: {e}", node.display()))?;
        let meta = device.metadata().map_err(|e| e.to_string())?;
        if !probe::same(&meta, expected) || meta.ino() != before.ino() {
            return Err(format!("{} changed during open", node.display()));
        }
        let (media, label) = self
            .identify_confined(device)
            .map_err(|e| format!("{name}: {e}"))?
            .ok_or_else(|| format!("{name} holds no filesystem td mounts"))?;
        let read_only = sysfs_text(&self.sys.join(name).join("ro")).is_ok_and(|ro| ro == "1");
        self.prepare()?;
        // A label spelling a device name would make `eject sdb1` ambiguous.
        let base = label
            .as_deref()
            .and_then(label_name)
            .filter(|leaf| !media_name(leaf))
            .unwrap_or_else(|| format!("{}-{name}", media.word()));
        let taken: BTreeSet<String> = owned.into_iter().map(|(_, leaf)| leaf).collect();
        let leaf = (1..=9)
            .map(|n| {
                if n == 1 {
                    base.clone()
                } else {
                    format!("{base}-{n}")
                }
            })
            .find(|leaf| !taken.contains(leaf))
            .ok_or("too many media share that label")?;
        let target = self.root.join(leaf);
        match fs::DirBuilder::new().mode(0o755).create(&target) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
                    return Err(format!("{} is not a directory", target.display()));
                }
            }
            Err(e) => return Err(format!("{}: {e}", target.display())),
        }
        let options = media.options(self.uid, self.gid, read_only);
        let source = node.display().to_string();
        let at = target.display().to_string();
        if let Err(error) = self.run(
            &self.mount,
            &["-t", media.word(), "-o", &options, &source, &at],
        ) {
            let _ = fs::remove_dir(&target);
            return Err(format!("mount {name}: {error}"));
        }
        Ok(at)
    }

    /// Unmount by mount-point name or device name; refused while busy.
    pub fn unmount(&self, which: &str) -> Result<String, String> {
        let owned = self.owned()?;
        let (_, leaf) = model::resolve(&owned, which)
            .ok_or_else(|| format!("nothing of {which} is mounted"))?;
        let target = self.root.join(leaf);
        let at = target.display().to_string();
        self.run(&self.umount, &[&at])
            .map_err(|e| not_unmounted(leaf, &e))?;
        let _ = fs::remove_dir(&target);
        Ok(at)
    }

    /// The whole disk `name` (a disk or one of its partitions) is on.
    fn disk(&self, name: &str) -> Result<String, String> {
        let entry = self.sys.join(name);
        if !entry.join("partition").exists() {
            return Ok(name.to_string());
        }
        let real = fs::canonicalize(&entry).map_err(|e| format!("{name}: {e}"))?;
        real.parent()
            .and_then(Path::file_name)
            .and_then(|disk| disk.to_str())
            .filter(|disk| media_name(disk))
            .map(str::to_string)
            .ok_or_else(|| format!("{name} has no parent disk"))
    }

    /// Unmount everything on the disk `which` names (a mount-point or
    /// device name), then, for a USB disk, have the kernel flush and
    /// detach it, so it can be pulled.
    pub fn eject(&self, which: &str) -> Result<String, String> {
        let owned = self.owned()?;
        let device = model::resolve(&owned, which).map_or(which, |(d, _)| d);
        if !self.removable(device) {
            return Err(format!("{which} is not removable media"));
        }
        let disk = self.disk(device)?;
        self.free(&disk)?;
        if self.system_disk(&disk)? {
            return Err(format!("{disk} carries the system's own filesystems"));
        }
        for (on, leaf) in &owned {
            if self.disk(on).ok().as_deref() == Some(disk.as_str()) {
                self.unmount(leaf)?;
            }
        }
        let entry = self.sys.join(&disk);
        if disk.starts_with("sd") && probe::on_usb(&entry).unwrap_or(false) {
            fs::write(entry.join("device/delete"), b"1\n")
                .map_err(|e| format!("detach {disk}: {e}"))?;
            return Ok(format!("{disk} may be removed"));
        }
        Ok(format!("{disk} is unmounted and may be removed"))
    }

    pub fn list(&self) -> Result<String, String> {
        let mut text = String::new();
        for (device, leaf) in self.owned()? {
            text.push_str(&format!(
                "{leaf} {} {}\n",
                self.dev.join(&device).display(),
                self.root.join(&leaf).display()
            ));
        }
        Ok(text)
    }

    /// Whether `device` no longer holds what was mounted: it left sysfs,
    /// or it or its whole disk reports no media. A card pulled from a
    /// reader that stays drops the disk's size to 0 while a mounted
    /// partition keeps its own, since the kernel rescans no partitions
    /// while one is open; the lazy unmount frees it for the next rescan.
    pub fn gone(&self, device: &str) -> bool {
        let entry = self.sys.join(device);
        let empty = |dir: &Path| sysfs_text(&dir.join("size")).map_or(true, |size| size == "0");
        empty(&entry) || whole(&entry).map_or(true, |disk| empty(&disk))
    }

    /// Detach what a device that is `gone` held.
    pub fn sweep(&self) {
        let Ok(owned) = self.owned() else { return };
        for (device, leaf) in owned {
            if self.gone(&device) {
                let target = self.root.join(&leaf);
                let _ = self.run(&self.umount, &["-l", &target.display().to_string()]);
                let _ = fs::remove_dir(&target);
            }
        }
    }

    pub fn answer(&self, request: &str) -> String {
        let result = match model::request(request) {
            Some(Request::Mount(name)) => self.mount(name),
            Some(Request::Unmount(which)) => self.unmount(which),
            Some(Request::Eject(which)) => self.eject(which),
            Some(Request::List) => self.list(),
            _ => Err("expected mount, unmount, eject, read or write NAME, or list".into()),
        };
        match result {
            Ok(text) if text.ends_with('\n') || text.is_empty() => format!("ok\n{text}"),
            Ok(text) => format!("ok {text}\n"),
            Err(error) => format!("error {}\n", error.replace('\n', " ")),
        }
    }

    /// Bind the owner's socket in root's 0755 `/run/td-disks`, where only
    /// the owner and root can connect to it (`publish`).
    pub fn bind(&self) -> Result<UnixListener, String> {
        if let Some(dir) = self.socket.parent() {
            match fs::DirBuilder::new().mode(0o755).create(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
            let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
            if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return Err(format!("untrusted socket directory {}", dir.display()));
            }
        }
        publish(&self.socket, self.uid, self.gid)
    }

    pub fn serve(&self) -> Result<(), String> {
        self.prepare()?;
        let listener = self.bind()?;
        // A write that waited for its approval cannot get it any more.
        raw::write::sweep(&self.records());
        let (sys, dev) = (self.sys.clone(), self.dev.clone());
        std::thread::Builder::new()
            .spawn(move || loop {
                revalidate(&sys, &dev);
                std::thread::sleep(REVALIDATE_INTERVAL);
            })
            .map_err(|e| format!("revalidation thread: {e}"))?;
        let mut swept = Instant::now();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    // A child that has ended holds its disk no more.
                    self.reap();
                    let _ = self.connection(stream);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(TICK),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("accept: {e}")),
            }
            self.reap();
            if swept.elapsed() >= WATCH_INTERVAL {
                self.sweep();
                swept = Instant::now();
            }
        }
    }

    fn connection(&self, stream: UnixStream) -> io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let line = read_request(&stream, Instant::now() + REQUEST_DEADLINE)?;
        let raw = match model::request(&line) {
            Some(Request::Read(name)) => Some((Raw::Read, name)),
            Some(Request::Write(name)) => Some((Raw::Write, name)),
            _ => None,
        };
        if let Some((what, name)) = raw {
            return self.raw(stream, what, name).map_err(io::Error::other);
        }
        let reply = self.answer(&line);
        (&stream).write_all(reply.as_bytes())
    }
}

/// Bind `socket` for the account `uid` alone. A new socket has the mode the
/// umask leaves it, and who connects then stays connected: so it is bound
/// in a directory that is root's alone, restricted there, and only then
/// renamed to where others look.
fn publish(socket: &Path, uid: u32, gid: u32) -> Result<UnixListener, String> {
    let closed = socket.with_file_name("staging");
    let staged = closed.join("socket");
    let named = |e: io::Error| format!("{}: {e}", staged.display());
    td_fs::private_dir(&closed).map_err(named)?;
    for path in [staged.as_path(), socket] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    let listener = UnixListener::bind(&staged).map_err(named)?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o600)).map_err(named)?;
    std::os::unix::fs::lchown(&staged, Some(uid), Some(gid))
        .map_err(|e| format!("hand {} to the owner: {e}", staged.display()))?;
    fs::rename(&staged, socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    listener.set_nonblocking(true).map_err(named)?;
    Ok(listener)
}

/// One line of at most `MAX_REQUEST` bytes, whole before `deadline`
/// however slowly it arrives.
fn read_request(stream: &UnixStream, deadline: Instant) -> io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 64];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "request deadline"));
        }
        stream.set_read_timeout(Some(left))?;
        let read = (&*stream).read(&mut byte)?;
        let chunk = byte.get(..read).unwrap_or_default();
        if read == 0 {
            break;
        }
        if let Some(end) = chunk.iter().position(|b| *b == b'\n') {
            line.extend_from_slice(chunk.get(..end).unwrap_or_default());
            break;
        }
        line.extend_from_slice(chunk);
        if line.len() as u64 > MAX_REQUEST {
            return Err(io::Error::other("request too long"));
        }
    }
    String::from_utf8(line).map_err(|_| io::Error::other("request is not UTF-8"))
}

/// Open each USB disk that says it is removable, as udev's poll does, so
/// a card reader's LUN notices a card arriving or leaving: without udev
/// nothing else opens it, and the kernel revalidates only on open.
pub fn revalidate(sys: &Path, dev: &Path) {
    let Ok(entries) = fs::read_dir(sys) else {
        return;
    };
    for entry in entries.take(MAX_ENTRIES).flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = sys.join(&name);
        let reader = name.starts_with("sd")
            && media_name(&name)
            && !path.join("partition").exists()
            && probe::on_usb(&path).unwrap_or(false)
            && sysfs_text(&path.join("removable")).is_ok_and(|r| r == "1");
        let numbered = sysfs_text(&path.join("dev"))
            .ok()
            .and_then(|text| probe::device_number(&text));
        if let (true, Some(expected)) = (reader, numbered) {
            let node = dev.join(&name);
            if fs::symlink_metadata(&node).is_ok_and(|meta| probe::same(&meta, expected)) {
                let _ = OpenOptions::new()
                    .read(true)
                    .custom_flags(NOFOLLOW_NONBLOCK)
                    .open(&node);
            }
        }
    }
}

/// One request to `serve`, and its reply.
pub fn ask(socket: &Path, request: &str) -> Result<String, String> {
    let mut stream =
        UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    stream
        .set_read_timeout(Some(REPLY_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(format!("{request}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut reply = String::new();
    stream
        .take(MAX_REPLY)
        .read_to_string(&mut reply)
        .map_err(|e| e.to_string())?;
    Ok(reply)
}

/// The compositor's answer to `lock-state` on its control socket.
pub fn lock_state(control: &Path) -> Lock {
    let Ok(mut stream) = UnixStream::connect(control) else {
        return Lock::Unknown;
    };
    if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.write_all(b"lock-state\n").is_err()
    {
        return Lock::Unknown;
    }
    let mut reply = String::new();
    if stream.take(256).read_to_string(&mut reply).is_err() {
        return Lock::Unknown;
    }
    lock_reply(&reply)
}

/// Why a medium stayed: a program holds it, or the kernel is still writing
/// to it after its name has gone.
fn not_unmounted(leaf: &str, error: &str) -> String {
    let (state, reason) = if error.ends_with(TIMED_OUT) {
        ("still being written: leave it in until its light stops", "")
    } else {
        ("in use: ", error)
    };
    format!("{leaf} is {state}{reason}")
}

#[derive(Debug, Eq, PartialEq)]
enum Next {
    Decided,
    Again,
    LeftAlone,
}

/// What is known of a medium that was asked for and is not decided.
#[derive(Default)]
struct Tries {
    /// How often its device was silent.
    silent: usize,
    /// The last reply was that a child of root's has its disk.
    held: bool,
}

/// What a mount's reply decides. A silent device has a few tries; a disk
/// that is held gets as many as its child needs to end.
fn after_reply(tries: &mut Tries, reply: &str) -> Next {
    let reply = reply.trim_end();
    tries.held = reply.ends_with(HELD);
    if tries.held {
        return Next::Again;
    }
    if !reply.ends_with(UNANSWERED) {
        tries.silent = 0;
        return Next::Decided;
    }
    tries.silent = tries.silent.saturating_add(1);
    if tries.silent < IDENTIFY_TRIES {
        Next::Again
    } else {
        tries.silent = 0;
        Next::LeftAlone
    }
}

/// The session's watcher: while unlocked, ask root to mount each new
/// candidate, again while its device is slow to answer or a child of root's
/// has the whole disk; forget what leaves, so its return mounts again.
pub fn watch(sys: &Path, control: &Path, socket: &Path) -> Result<(), String> {
    let mut watcher = Watcher::default();
    loop {
        watcher.look(
            &candidates(sys).into_iter().collect(),
            || lock_state(control),
            |request| ask(socket, request),
        );
        std::thread::sleep(WATCH_INTERVAL);
    }
}

#[derive(Default)]
struct Watcher {
    asked: BTreeSet<String>,
    tries: BTreeMap<String, Tries>,
}

impl Watcher {
    /// One look at what is `present`.
    fn look(
        &mut self,
        present: &BTreeSet<String>,
        lock: impl FnOnce() -> Lock,
        mut ask: impl FnMut(&str) -> Result<String, String>,
    ) {
        let Self { asked, tries } = self;
        tries.retain(|name, _| present.contains(name));
        let fresh = present.difference(asked).next().is_some();
        let lock = if fresh { lock() } else { Lock::Unknown };
        let (mount, passed) = step(asked, present, lock);
        for name in passed {
            let _ = writeln!(
                io::stdout(),
                "td-disks: {name} arrived while locked; replug it or run td-disks media mount {name}"
            );
        }
        for name in mount {
            match ask(&format!("mount {name}")) {
                Ok(reply) => {
                    let mut tried = tries.remove(&name).unwrap_or_default();
                    let told = tried.held;
                    let next = after_reply(&mut tried, &reply);
                    // A disk is held for as long as a stick takes: said once.
                    if !(told && tried.held) {
                        let _ = write!(io::stdout(), "td-disks: {name}: {reply}");
                    }
                    match next {
                        Next::Decided => {}
                        Next::Again => {
                            asked.remove(&name);
                            tries.entry(name).or_insert(tried);
                        }
                        Next::LeftAlone => {
                            let _ = writeln!(
                                io::stdout(),
                                "td-disks: {name} is left alone after {IDENTIFY_TRIES} tries; replug it or run td-disks media mount {name}"
                            );
                        }
                    }
                }
                // Root did not answer: undecided, so the next tick asks again.
                Err(error) => {
                    asked.remove(&name);
                    let _ = writeln!(io::stdout(), "td-disks: {name}: {error}");
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileTypeExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Barrier;

    /// The sockets below `dir` that another account can reach, with their
    /// modes. A directory without a bit for others hides what is in it.
    fn reachable(dir: &Path, found: &mut Vec<(PathBuf, u32)>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() && meta.mode() & 0o077 != 0 {
                reachable(&path, found);
            } else if meta.file_type().is_socket() {
                found.push((path, meta.mode() & 0o777));
            }
        }
    }

    #[test]
    fn the_socket_is_never_open_to_others_while_it_is_made() {
        let run = td_fs::TempDir::new("td-disks-publish").unwrap();
        fs::set_permissions(run.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let socket = run.path().join("media");
        let own = fs::metadata(run.path()).unwrap();
        let (begun, done) = (Barrier::new(2), AtomicBool::new(false));
        let (mut seen, mut wide) = (0u64, BTreeSet::new());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                begun.wait();
                loop {
                    // The last look comes after the last socket is in place.
                    let last = done.load(Ordering::Acquire);
                    let mut found = Vec::new();
                    reachable(run.path(), &mut found);
                    seen += found.len() as u64;
                    wide.extend(found.into_iter().filter(|(_, mode)| *mode != 0o600));
                    if last {
                        break;
                    }
                }
            });
            begun.wait();
            let made = (0..2000).try_for_each(|_| publish(&socket, own.uid(), own.gid()).map(drop));
            done.store(true, Ordering::Release);
            made.unwrap();
        });
        assert!(seen > 0, "the watcher saw no socket");
        assert!(wide.is_empty(), "open to others for a moment: {wide:?}");
        let listener = publish(&socket, own.uid(), own.gid()).unwrap();
        let _caller = UnixStream::connect(&socket).unwrap();
        listener.accept().unwrap();
    }

    #[test]
    fn a_silent_device_is_asked_again_and_then_left_alone() {
        let silent = format!("error sdb1: the device {UNANSWERED}\n");
        let mut tries = Tries::default();
        for _ in 1..IDENTIFY_TRIES {
            assert_eq!(after_reply(&mut tries, &silent), Next::Again);
        }
        assert_eq!(after_reply(&mut tries, &silent), Next::LeftAlone);
        let refused = "error sdb1 holds no filesystem td mounts\n";
        assert_eq!(after_reply(&mut tries, refused), Next::Decided);
        assert_eq!(after_reply(&mut tries, &silent), Next::Again);
    }

    #[test]
    fn a_medium_still_being_written_is_not_called_in_use() {
        let late = not_unmounted("CAMERA", &format!("/bin/umount {TIMED_OUT}"));
        assert!(late.contains("leave it in"), "{late}");
        let busy = not_unmounted("CAMERA", "target is busy");
        assert_eq!(busy, "CAMERA is in use: target is busy");
    }

    #[test]
    fn the_owners_group_must_be_its_own() {
        assert!(private_group(
            "tester:x:1000:\nwheel:x:10:tester\n",
            "tester",
            1000
        ));
        assert!(!private_group("users:x:100:\n", "tester", 100));
        assert!(!private_group("tester:x:1000:other\n", "tester", 1000));
        assert!(!private_group(
            "tester:x:1000:\nshadow:x:1000:\n",
            "tester",
            1000
        ));
    }

    /// No test below root reaches the identity change or the worker's refusal,
    /// so losing both would put parsing back in root's hands with every gate
    /// green. The contract is pinned where a gate can see it.
    #[test]
    fn the_worker_changes_identity_and_refuses_otherwise() {
        // Comments stripped, so commenting a line out is losing it.
        let source: String = include_str!("media.rs")
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let spawner = source
            .split_once("pub fn identify_by_worker(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap();
        // The same value in both columns, and this test holds which: 65534 is
        // td-time's worker and a human's uid would pass the worker's own guard.
        assert_eq!(IDENTIFY_UID, 65532);
        assert!(spawner.contains(
            "if fs::metadata(\"/proc/self\").map_err(|e| e.to_string())?.uid() == 0 {\n        \
             command.uid(IDENTIFY_UID).gid(IDENTIFY_UID);\n    }"
        ));
        assert!(spawner.contains(".env_clear()"));
        assert!(spawner.contains(".stdin(device)"));
        assert!(!spawner.contains("identify("), "root must not parse");
        let worker = source
            .split_once("pub fn identify_stdin(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap();
        let guard = worker
            .find("if !unprivileged(&status) {\n        return Err(")
            .unwrap();
        // Split, so this test's own text is not a call it counts.
        let call = concat!("identify", "(&");
        let parse = worker.find(call).unwrap();
        assert!(guard < parse, "the guard must precede every read");
        assert_eq!(source.matches(call).count(), 1, "one reader of a medium");
    }

    #[test]
    fn a_worker_answer_round_trips_and_a_hostile_one_is_refused() {
        for found in [
            None,
            Some((Media::Udf, None)),
            Some((Media::Vfat, Some("CAMERA".to_string()))),
        ] {
            let line = identity_line(&Ok(found.clone()));
            assert_eq!(parse_identity(&line), Ok(found));
        }
        // A label is mapped before it crosses, so it cannot end the line.
        let line = identity_line(&Ok(Some((Media::Vfat, Some("A\nok udf".into())))));
        assert_eq!(line, "ok vfat A_ok_udf\n");
        let refused = identity_line(&Err(io::Error::other("its ext4\nsuperblock")));
        assert_eq!(parse_identity(&refused), Err("its ext4superblock".into()));

        for hostile in [
            "",
            "none",
            "none\nnone\n",
            "ok\n",
            "ok \n",
            "ok ntfs\n",
            "ok vfat\nok udf\n",
            "mounted\n",
        ] {
            assert!(
                parse_identity(hostile).is_err(),
                "root took {hostile:?} from a worker"
            );
        }
        // Whatever a worker says, its reason reaches a reply as one line of
        // printable ASCII, and a bounded one.
        let long = format!("error \u{1b}[2J{}\n", "x".repeat(4096));
        let why = parse_identity(&long).unwrap_err();
        assert!(why.len() <= MAX_LABEL * 4 && why.bytes().all(|b| b.is_ascii_graphic()));
        // A label a worker sent unmapped still meets root's own rule.
        let (_, label) = parse_identity("ok vfat ../../etc\n").unwrap().unwrap();
        assert_eq!(label.as_deref().and_then(label_name).unwrap(), "_.._etc");
    }

    #[test]
    fn a_worker_with_any_privilege_is_told_apart() {
        let status = |uid: &str, cap: &str| {
            format!("Name:\tx\nUid:\t{uid}\nGid:\t65532\t65532\t65532\t65532\nCapInh:\t0000000000000001\nCapPrm:\t{cap}\nCapEff:\t{cap}\nCapAmb:\t{cap}\n")
        };
        let none = "0000000000000000";
        assert!(unprivileged(&status("65532\t65532\t65532\t65532", none)));
        for uid in ["0\t0\t0\t0", "65532\t0\t65532\t65532", "65532\t65532\t0\t0"] {
            assert!(!unprivileged(&status(uid, none)), "{uid}");
        }
        assert!(!unprivileged(&status(
            "65532\t65532\t65532\t65532",
            "0000000000000400"
        )));
        // A launch that changed the uid and kept root's group.
        let kept_gid = status("65532\t65532\t65532\t65532", none)
            .replace("Gid:\t65532\t65532\t65532\t65532", "Gid:\t0\t0\t0\t0");
        assert!(!unprivileged(&kept_gid));
        // What it cannot read is not unprivileged.
        assert!(!unprivileged(""));
        assert!(!unprivileged(&status("65532\t65532\t65532", none)));
        assert!(!unprivileged("Uid:\t1\t1\t1\t1\n"));
    }

    #[test]
    fn the_owner_is_read_from_passwd() {
        let passwd = "root:x:0:0::/root:/bin/sh\ntester:x:1000:100::/home/tester:/bin/sh\n";
        assert_eq!(
            account_in(&td_alloc::Alloc::new(0), passwd, 1000),
            Err(td_alloc::Error)
        );
        assert_eq!(account_in(&td_alloc::Alloc::new(0), passwd, 1001), Ok(None));
        assert_eq!(
            account_in(&td_alloc::Alloc::new(1), passwd, 1000),
            Ok(Some(("tester".into(), 100)))
        );
        assert_eq!(account(passwd, 1000), Some(("tester".into(), 100)));
        assert_eq!(account(passwd, 1001), None);
        assert_eq!(account("../x:x:1000:1::/:/bin/sh\n", 1000), None);
    }

    #[test]
    fn candidates_are_usb_or_mmc_with_media_and_requests_are_parsed() {
        let dir = td_fs::TempDir::new("td-disks-media").unwrap();
        let root = dir.path();
        let usb = root.join("devices/pci0/usb2/2-1/host6/block/sdc");
        let sata = root.join("devices/pci0/ata1/host0/block/sda");
        let card = root.join("devices/pci0/mmc_host/mmc0/mmc0:0001/block/mmcblk0");
        let emmc = root.join("devices/pci0/mmc_host/mmc1/mmc1:0001/block/mmcblk1");
        for (path, size) in [
            (&usb, "62521344"),
            (&sata, "100"),
            (&card, "0"),
            (&emmc, "61071360"),
        ] {
            fs::create_dir_all(path.join("holders")).unwrap();
            fs::write(path.join("size"), format!("{size}\n")).unwrap();
        }
        for (path, kind) in [(&card, "SD"), (&emmc, "MMC")] {
            fs::create_dir(path.join("device")).unwrap();
            fs::write(path.join("device/type"), format!("{kind}\n")).unwrap();
        }
        let class = root.join("class");
        fs::create_dir(&class).unwrap();
        for (path, name) in [
            (&usb, "sdc"),
            (&sata, "sda"),
            (&card, "mmcblk0"),
            (&emmc, "mmcblk1"),
        ] {
            std::os::unix::fs::symlink(path, class.join(name)).unwrap();
        }
        assert_eq!(
            candidates(&class),
            ["sdc"],
            "SATA is no media; an empty reader neither"
        );
        fs::write(card.join("size"), "31116288\n").unwrap();
        assert_eq!(
            candidates(&class),
            ["mmcblk0", "sdc"],
            "never soldered eMMC"
        );
        let serve = Serve {
            socket: root.join("media.sock"),
            root: root.join("run-media/tester"),
            sys: class.clone(),
            dev: root.join("dev"),
            mounts: root.join("mounts"),
            mount: "/nonexistent/mount".into(),
            umount: "/nonexistent/umount".into(),
            worker: "/proc/self/exe".into(),
            identify_deadline: IDENTIFY_DEADLINE,
            uid: 1000,
            gid: 100,
            user: "tester".into(),
            jobs: Mutex::default(),
        };
        fs::write(&serve.mounts, "/dev/nvme0n1p3 / btrfs rw 0 0\n").unwrap();
        assert!(serve
            .answer("mount sda")
            .starts_with("error sda is not removable media"));
        assert!(serve.answer("mount ../x").starts_with("error expected"));
        assert!(serve.answer("unmount a/b").starts_with("error expected"));
        assert!(serve
            .answer("unmount CAMERA")
            .starts_with("error nothing of CAMERA"));
        assert_eq!(serve.answer("list"), "ok\n");
        fs::write(
            &serve.mounts,
            format!(
                "{} {} vfat rw 0 0\n",
                serve.dev.join("sdc1").display(),
                serve.root.join("CAMERA").display()
            ),
        )
        .unwrap();
        let listed = format!("CAMERA {}", serve.dev.join("sdc1").display());
        assert!(serve.answer("list").contains(&listed));
        // sdc1 is gone from sysfs: the sweep tries a lazy unmount.
        assert!(serve.gone("sdc1"));
        serve.sweep();
        // A td installed to a USB disk: its root partition is mounted, so
        // the disk's ESP is the system's, not media.
        let disk = root.join("devices/pci0/usb3/3-1/host7/block/sde");
        for part in ["sde1", "sde2"] {
            fs::create_dir_all(disk.join(part).join("holders")).unwrap();
            fs::write(disk.join(part).join("partition"), "1\n").unwrap();
            fs::write(disk.join(part).join("size"), "1000\n").unwrap();
            std::os::unix::fs::symlink(disk.join(part), class.join(part)).unwrap();
        }
        fs::create_dir_all(disk.join("holders")).unwrap();
        fs::write(disk.join("size"), "2000\n").unwrap();
        std::os::unix::fs::symlink(&disk, class.join("sde")).unwrap();
        assert!(candidates(&class).contains(&"sde1".to_string()));
        assert!(!serve.gone("sde1"));
        fs::write(disk.join("size"), "0\n").unwrap();
        assert!(serve.gone("sde1"), "the card left; its partition did not");
        fs::write(disk.join("size"), "2000\n").unwrap();
        fs::write(
            &serve.mounts,
            format!("{} / ext4 rw 0 0\n", serve.dev.join("sde2").display()),
        )
        .unwrap();
        assert!(serve
            .answer("mount sde1")
            .starts_with("error sde1 shares a disk with the system's own"));
        assert!(serve
            .answer("eject sde1")
            .starts_with("error sde carries the system's own"));
        // Whole disks: the system's, a partition, a disk that is no medium
        // and an empty reader are refused; a stick in use is claimed by none.
        let refused = |name: &str| match serve.admit(name) {
            Ok(_) => String::new(),
            Err(why) => why,
        };
        assert_eq!(refused("sde"), "sde carries the system's own filesystems");
        fs::write(&serve.mounts, "").unwrap();
        fs::write(disk.join("sde2/holders/dm-0"), "").unwrap();
        assert_eq!(refused("sde"), "sde carries the system's own filesystems");
        fs::remove_file(disk.join("sde2/holders/dm-0")).unwrap();
        assert_eq!(
            refused("sde1"),
            "sde1 is a partition; name its whole disk, sde"
        );
        assert_eq!(refused("sda"), "sda is not removable media");
        assert_eq!(refused("mmcblk1"), "mmcblk1 is not removable media");
        fs::write(card.join("size"), "0\n").unwrap();
        assert_eq!(refused("mmcblk0"), "mmcblk0 has no medium in it");
        assert_eq!(refused("sde"), "sde has no sequence number");
        fs::write(disk.join("diskseq"), "17\n").unwrap();
        assert!(serve
            .admit("sde")
            .is_ok_and(|a| a.sequence == 17 && a.mounted.is_empty()));
        // A volume that cannot be unmounted is named.
        fs::write(
            &serve.mounts,
            format!(
                "{} {} vfat rw 0 0\n",
                serve.dev.join("sde1").display(),
                serve.root.join("CAMERA").display()
            ),
        )
        .unwrap();
        assert!(refused("sde").starts_with("CAMERA is in use"));
        fs::write(&serve.mounts, "").unwrap();
        // While a child has the disk, nothing else gets a part of it; the
        // end of the child frees it.
        let child = Command::new("/proc/self/exe")
            .arg("--list")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        serve.jobs.lock().unwrap().push(Job {
            disk: "sde".into(),
            sequence: 17,
            mounted: vec![],
            wait: None,
            child,
        });
        for request in ["mount sde1", "eject sde1", "eject sde"] {
            assert_eq!(
                serve.answer(request),
                "error sde is being read or written whole\n"
            );
        }
        assert_eq!(refused("sde"), "sde is being read or written whole");
        // A partition that shows while a child still has its disk, as at a
        // write's end, is asked for again once the disk is free.
        let mut watcher = Watcher::default();
        let present = BTreeSet::from(["sde1".to_string()]);
        let mut look = || {
            let mut replies = Vec::new();
            watcher.look(
                &present,
                || Lock::Unlocked,
                |request| {
                    let reply = serve.answer(request);
                    replies.push(format!("{request}: {reply}"));
                    Ok(reply)
                },
            );
            replies
        };
        for _ in 0..2 * IDENTIFY_TRIES {
            assert_eq!(
                look(),
                ["mount sde1: error sde is being read or written whole\n"]
            );
        }
        let started = Instant::now();
        while !serve.jobs.lock().unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(60));
            serve.reap();
            std::thread::sleep(Duration::from_millis(10));
        }
        // A write's child that dies without a word leaves no record, and the
        // next request is admitted at once.
        for _ in 0..2 {
            let admitted = serve.admit("sde").unwrap();
            let (_caller, child) = UnixStream::pair().unwrap();
            serve.start(&child, Raw::Write, "sde", &admitted).unwrap();
            let waits = || {
                fs::read_dir(serve.records())
                    .unwrap()
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().starts_with("write-"))
            };
            assert!(waits());
            assert_eq!(refused("sde"), "sde is being read or written whole");
            let started = Instant::now();
            while !serve.jobs.lock().unwrap().is_empty() {
                assert!(started.elapsed() < Duration::from_secs(60));
                serve.reap();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!waits());
        }
        assert!(serve.admit("sde").is_ok());
        assert_eq!(look(), ["mount sde1: error sde1 has no device number\n"]);
        assert!(look().is_empty(), "that answer decides");
        assert!(serve
            .answer("eject sdq")
            .starts_with("error sdq is not removable media"));
    }
}
