//! One local td VM per attempt. The host never mounts the used guest disk.
use super::*;
use std::fs;
use std::io::{Seek, SeekFrom};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

const RESULT: u64 = 512 * 1024;
const COMMIT: &[u8] = b"td-forge guest 1\n";
// After it, what became of the data disk, or nothing: it holds what the
// check built and is whole, or the guest could not mount it.
const KEEP: &[u8; 5] = b"keep\n";
const LOST: &[u8; 5] = b"lost\n";
const DATA: &str = "/dev/vdc";
/// Where the job's recipe outputs lie, and with them the data disk.
const OUTPUTS: &str = "/work/job/home/.td/build-daemon/ladder-shared-v1";
/// What of them a later check may start from: outputs, their registrations
/// and the builds that needed them. The rest are verdicts and leftovers.
const KEPT: &[&str] = &[
    "build-cache",
    "seed-db",
    "seed-store",
    "gc-roots",
    "td-shell-cache",
];
/// The first line of a record of what a build needed.
const ROOTS: &str = "td-gc-roots 1";
const MONITOR: &str = "td-vmm";
const KERNEL: &str = "bzImage";
const GUEST: &str = "/tools/td-forge";
const SYSTEM: u64 = 64 << 30;
const INPUT: u64 = 64 << 30;
const FULL_TIMEOUT: Duration = Duration::from_secs(4 * 3600);
const RECORD_TIMEOUT: Duration = Duration::from_secs(2 * 3600);

/// How long the guest monitor lets a full check, or a record check, run.
pub(in crate::repository::integrate::jobs) fn limit(record: bool) -> Duration {
    if record {
        RECORD_TIMEOUT
    } else {
        FULL_TIMEOUT
    }
}

const INTERVAL: Duration = Duration::from_millis(50);
const LOG_LIMIT: usize = 64 << 20;
const TRUNCATED: &[u8] = b"\ntd-forge: guest sandbox output truncated\n";
const PORT: &str = "build.sock";
/// Full checks qualified in this much guest memory. A host that cannot
/// give every slot as much is refused.
pub(in crate::repository::integrate::jobs) const MEMORY_FLOOR_MIB: u32 = 8192;
/// By default the host keeps a quarter of its memory, at least this.
const HOST_RESERVE_MIB: u64 = 4096;
/// An explicit size must still leave the host this much.
const HOST_MINIMUM_MIB: u64 = 2048;
/// What a monitor from before `td-vmm --limits` boots.
const LEGACY_LIMITS: Limits = Limits {
    cpus: 8,
    memory_mib: 16384,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::repository::integrate::jobs) struct Limits {
    cpus: u8,
    memory_mib: u32,
}

/// One enrollment's guest: a fixed memory share and the monitor's limits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::repository::integrate::jobs) struct Size {
    pub(in crate::repository::integrate::jobs) memory_mib: u32,
    limits: Limits,
}

impl Size {
    /// Every CPU this worker may run on, up to the monitor's limit. KVM
    /// vCPUs are host threads, so concurrent guests share the CPUs
    /// through the host scheduler.
    pub(in crate::repository::integrate::jobs) fn cpus(self) -> u8 {
        let host = std::thread::available_parallelism().map_or(1, |n| n.get());
        u8::try_from(host)
            .unwrap_or(u8::MAX)
            .min(self.limits.cpus)
            .max(1)
    }
}

pub(super) fn read_text(mut input: impl Read, buf: &mut [u8]) -> io::Result<&str> {
    let mut n = 0;
    loop {
        if n == buf.len() {
            return Err(invalid());
        }
        let len = match input.read(buf.get_mut(n..).ok_or_else(invalid)?) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if len == 0 {
            return std::str::from_utf8(buf.get(..n).ok_or_else(invalid)?).map_err(|_| invalid());
        }
        n += len;
    }
}

fn parse_limits(text: &str) -> Option<Limits> {
    let mut words = text.strip_suffix('\n')?.split(' ');
    let limits = match (
        words.next(),
        words.next(),
        words.next(),
        words.next(),
        words.next(),
    ) {
        (Some("cpus"), Some(cpus), Some("memory-mib"), Some(mib), None) => Limits {
            cpus: cpus.parse().ok()?,
            memory_mib: mib.parse().ok()?,
        },
        _ => return None,
    };
    (limits.cpus > 0 && limits.memory_mib >= MEMORY_FLOOR_MIB).then_some(limits)
}

/// Ask the kit's own monitor how large a guest it boots.
fn limits(kit: &Path) -> io::Result<Limits> {
    let mut child = Command::new(child_path(kit, MONITOR, &mut [0; 4096])?)
        .arg("--limits")
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut buf = [0; 64];
    let read = child
        .stdout
        .take()
        .ok_or_else(invalid)
        .and_then(|out| Ok(read_text(out, &mut buf)?.len()));
    if read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let len = read?;
    if status.success() {
        let text =
            std::str::from_utf8(buf.get(..len).ok_or_else(invalid)?).map_err(|_| invalid())?;
        return parse_limits(text).ok_or_else(invalid);
    }
    // An older monitor refuses the word with its usage error, exit 1 and
    // nothing on stdout. Any other failure is a broken kit.
    if status.code() == Some(1) && len == 0 {
        return Ok(LEGACY_LIMITS);
    }
    Err(io::Error::other("guest monitor failed its limits query"))
}

fn meminfo_total_mib(info: &str) -> Option<u64> {
    let kib = info
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .trim()
        .strip_suffix(" kB")?;
    Some(kib.trim().parse::<u64>().ok()? >> 10)
}

/// MemTotal, lowered to any finite cgroup v2 `memory.max` above this
/// process: the memory every guest of this worker shares.
fn host_memory_mib() -> io::Result<u64> {
    let mut buf = [0; 16384];
    let info = read_text(File::open("/proc/meminfo")?, &mut buf)?;
    let total = meminfo_total_mib(info).ok_or_else(invalid)?;
    let mut buf = [0; 4096];
    let groups = read_text(File::open("/proc/self/cgroup")?, &mut buf)?;
    Ok(cgroup_limit_mib(Path::new("/sys/fs/cgroup"), groups)?
        .map_or(total, |limit| total.min(limit)))
}

/// The lowest finite `memory.max` from the unified group in `groups`
/// (`/proc/self/cgroup`) up to `root`, the cgroup v2 mount.
fn cgroup_limit_mib(root: &Path, groups: &str) -> io::Result<Option<u64>> {
    let Some(group) = groups.lines().find_map(|line| line.strip_prefix("0::")) else {
        return Ok(None);
    };
    let mut lowest = None;
    for dir in Path::new(group).ancestors() {
        let mut name = [0; 8400];
        let path = format_into(
            &mut name,
            format_args!(
                "{}{}/memory.max",
                root.to_str().ok_or_else(invalid)?,
                dir.to_str().ok_or_else(invalid)?.trim_end_matches('/')
            ),
        )
        .map_err(|_| invalid())?;
        let file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        let mut value = [0; 32];
        let value = read_text(file, &mut value)?.trim_end();
        if value != "max" {
            let mib = value.parse::<u64>().map_err(|_| invalid())? >> 20;
            lowest = Some(lowest.map_or(mib, |old: u64| old.min(mib)));
        }
    }
    Ok(lowest)
}

/// Each of `slots` guests' default memory: what the host reserve leaves,
/// in whole GiB, the unit the guest's `ready` admits memory in.
fn share(total_mib: u64, slots: u8, limits: Limits) -> Option<u32> {
    let reserve = (total_mib / 4).max(HOST_RESERVE_MIB);
    let each = total_mib.checked_sub(reserve)? / u64::from(slots.max(1));
    let each = (each >> 10 << 10).min(u64::from(limits.memory_mib));
    u32::try_from(each)
        .ok()
        .filter(|mib| *mib >= MEMORY_FLOOR_MIB)
}

fn fits(total_mib: u64, slots: u8, limits: Limits, mib: u32) -> bool {
    (MEMORY_FLOOR_MIB..=limits.memory_mib).contains(&mib)
        && u64::from(mib) * u64::from(slots.max(1)) + HOST_MINIMUM_MIB <= total_mib
}

/// Whether a guest of the least size fits beside `slots` of `mib` each.
fn beside(total_mib: u64, slots: u8, mib: u32) -> bool {
    let taken = u64::from(mib) * u64::from(slots);
    taken + u64::from(MEMORY_FLOOR_MIB) + HOST_MINIMUM_MIB <= total_mib
}

/// The same on this host.
pub(in crate::repository::integrate::jobs) fn room_beside(
    slots: u8,
    size: Size,
) -> Result<bool, Failure> {
    Ok(beside(host_memory_mib()?, slots, size.memory_mib))
}

/// One of `slots` guests on this host, from a valid kit: `explicit` MiB
/// when that fits, otherwise its default share.
pub(in crate::repository::integrate::jobs) fn size(
    kit: &Path,
    slots: u8,
    explicit: Option<&str>,
) -> Result<Size, Failure> {
    // Refuse a malformed kit before running its monitor.
    validate(kit)?;
    let limits = limits(kit)?;
    let total = host_memory_mib()?;
    let memory_mib = match explicit {
        Some(text) => text
            .parse::<u32>()
            .ok()
            .filter(|mib| text.bytes().all(|b| b.is_ascii_digit()) && fits(total, slots, limits, *mib))
            .ok_or_else(|| {
                io::Error::other(
                    "guest memory must be at least 8192 MiB, within the monitor's limit, and leave the host 2 GiB",
                )
            })?,
        None => share(total, slots, limits).ok_or_else(|| {
            io::Error::other("this host cannot give every slot an 8 GiB guest")
        })?,
    };
    Ok(Size { memory_mib, limits })
}

pub(super) fn input_dir(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    directory(path)?;
    Ok(())
}

fn runtime(dir: &Path) -> io::Result<()> {
    for name in ["bin", "lib", "td", "td/store"] {
        input_dir(child_path(dir, name, &mut [0; 4096])?)?;
    }
    Ok(())
}

fn validate(dir: &Path) -> Result<(), Failure> {
    input_dir(dir)?;
    let mut buf = [0; 4096];
    managed::executable(child_path(dir, MONITOR, &mut buf)?)?;
    td_fs::open_real_file(child_path(dir, KERNEL, &mut buf)?, "guest kernel")?;
    runtime(dir)?;
    managed::executable(Path::new("/bin/mkfs.btrfs"))?;
    managed::executable(Path::new("/bin/cp"))?;
    File::options().read(true).write(true).open("/dev/kvm")?;
    Ok(())
}

pub(super) fn check_storage(scratch: &Path, inputs: [&Path; 4]) -> io::Result<()> {
    td_fs::check_private_dir(scratch)?;
    for input in inputs {
        let root = fs::canonicalize(input)?;
        if scratch.starts_with(&root) || root.starts_with(scratch) {
            return Err(io::Error::other("guest input and scratch overlap"));
        }
    }
    let probe = td_fs::TempDir::new_in(scratch, "probe-reflink")?;
    File::create_new(child_path(probe.path(), "in", &mut [0; 4096])?)?.write_all(b"td")?;
    success(
        Command::new("/bin/cp")
            .current_dir(probe.path())
            .args(["--reflink=always", "in", "out"]),
        "guest scratch requires reflinks",
    )?;
    probe.cleanup()
}

fn success(cmd: &mut Command, what: &'static str) -> io::Result<()> {
    run(cmd.stdin(Stdio::null()), what)
}

// Trusted host tools reserve stdin for the lease, including after exec.
pub(super) fn lease(dir: &Path) -> io::Result<File> {
    let guard = directory(dir.parent().ok_or_else(invalid)?)?;
    guard.lock_shared()?;
    Ok(guard)
}

fn host(cmd: &mut Command, what: &'static str, dir: &Path) -> io::Result<()> {
    run(cmd.stdin(lease(dir)?), what)
}

fn run(cmd: &mut Command, what: &'static str) -> io::Result<()> {
    if !cmd.env_clear().stdout(Stdio::null()).status()?.success() {
        return Err(io::Error::other(what));
    }
    Ok(())
}

fn copy(dir: &Path, source: &Path, root: &Path, name: &str) -> io::Result<()> {
    let mut dest = [0; 4096];
    input_dir(source)?;
    host(
        Command::new("/bin/cp")
            .args(["-R", "-P", "--reflink=auto", "--"])
            .arg(source)
            .arg(child_path(root, name, &mut dest)?),
        "staging guest inputs",
        dir,
    )
}

/// A writable copy of a disk image that shares its blocks.
pub(super) fn clone(dir: &Path, image: &Path, disk: &Path) -> io::Result<()> {
    host(
        Command::new("/bin/cp")
            .args(["--reflink=always", "--"])
            .arg(image)
            .arg(disk),
        "cloning a guest disk (requires reflink)",
        dir,
    )?;
    fs::set_permissions(disk, fs::Permissions::from_mode(0o600))
}

/// Whether the kit's monitor has a third disk for a guest.
fn data_disk(kit: &Path) -> io::Result<bool> {
    let status = Command::new(child_path(kit, MONITOR, &mut [0; 4096])?)
        .args(["--limits", "--data-disk-rw"])
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(status.success())
}

pub(super) fn format_disk(dir: &Path, root: &Path, disk: &Path, len: u64) -> io::Result<()> {
    File::create_new(disk)?.set_len(len)?;
    host(
        Command::new("/bin/mkfs.btrfs")
            .args(["-q", "-r"])
            .arg(root)
            .arg(disk),
        "formatting private ready disk",
        dir,
    )
}

fn version(meta: &fs::Metadata) -> [u8; 32] {
    let mut h = Sha256::new();
    for n in [
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.ctime() as u64,
        meta.ctime_nsec() as u64,
    ] {
        h.update(&n.to_le_bytes());
    }
    h.finalize()
}

// The suite pins immutable trees. Include local identities so a newly
// installed tree cannot silently inherit a prior enrollment's template.
fn image_key(config: &Config, kit: &Path) -> Result<Id, Failure> {
    let mut h = Sha256::new();
    h.update(b"td-forge ready image 2\n");
    h.update(&config.suite);
    h.update(&hash(&std::env::current_exe()?)?);
    let mut buf = [0; 4096];
    for name in ["bin", "lib", "td/store"] {
        h.update(&version(
            &child_path(kit, name, &mut buf)?.symlink_metadata()?,
        ));
    }
    for path in [&config.tools, &config.sources] {
        h.update(&version(&Path::new(path).symlink_metadata()?));
    }
    let owner = Path::new(&config.scratch).metadata()?;
    h.update(&owner.uid().to_le_bytes());
    h.update(&owner.gid().to_le_bytes());
    Ok(Id::Sha256(h.finalize()))
}

/// What the answers of a check here hold for besides what the builder's keys
/// say: the guest's image, its kernel and its monitor.
fn machine(config: &Config, kit: &Path) -> Result<Id, Failure> {
    let mut h = Sha256::new();
    h.update(b"td-forge passes 1\n");
    h.update(image_key(config, kit)?.as_bytes());
    let mut buf = [0; 4096];
    for name in [KERNEL, MONITOR] {
        h.update(&version(&child_path(kit, name, &mut buf)?.metadata()?));
    }
    Ok(Id::Sha256(h.finalize()))
}

fn build(config: &Config, dir: &Path, kit: &Path, dest: &Path) -> Result<(), Failure> {
    let mut buf = [0; 4096];
    let mut path = [0; 4096];
    let root = child_path(dir, "root", &mut path)?;
    fs::create_dir(root)?;
    for name in [
        "td", "tools", "work", "dev", "sys", "proc", "tmp", "etc", "run", "input",
    ] {
        fs::create_dir(child_path(root, name, &mut buf)?)?;
    }
    File::create_new(child_path(root, "etc/os-release", &mut buf)?)?.write_all(b"ID=td\n")?;
    for name in ["bin", "lib", "td/store"] {
        copy(dir, child_path(kit, name, &mut buf)?, root, name)?;
    }
    std::os::unix::fs::symlink("/lib", child_path(root, "lib64", &mut buf)?)?;
    copy(dir, Path::new(&config.tools), root, "toolchain")?;
    copy(dir, Path::new(&config.sources), root, "sources")?;
    fs::copy(
        std::env::current_exe()?,
        child_path(root, "tools/td-forge", &mut buf)?,
    )?;
    let mut package = [0; 4096];
    let stage = child_path(dir, "image", &mut package)?;
    td_fs::private_dir(stage)?;
    let disk = child_path(stage, "system.raw", &mut buf)?;
    format_disk(dir, root, disk, SYSTEM)?;
    let file = File::open(disk)?;
    file.set_permissions(fs::Permissions::from_mode(0o400))?;
    file.sync_all()?;
    let mut stamp = File::create_new(child_path(stage, "version", &mut buf)?)?;
    stamp.write_all(dest.file_name().ok_or_else(invalid)?.as_encoded_bytes())?;
    stamp.write_all(&version(&file.metadata()?))?;
    stamp.sync_all()?;
    directory(stage)?.sync_all()?;
    fs::rename(stage, dest)?;
    Ok(())
}

fn verify(dest: &Path) -> io::Result<()> {
    td_fs::check_private_dir(dest)?;
    let mut buf = [0; 4096];
    let (_, meta) =
        td_fs::open_real_file(child_path(dest, "system.raw", &mut buf)?, "guest image")?;
    let (mut file, _) =
        td_fs::open_real_file(child_path(dest, "version", &mut buf)?, "image stamp")?;
    let mut key = [0; 64];
    file.read_exact(&mut key)?;
    if dest.file_name().ok_or_else(invalid)?.as_encoded_bytes() != key {
        return Err(invalid());
    }
    let mut stamp = [0; 32];
    file.read_exact(&mut stamp)?;
    crate::require_eof(&mut file)?;
    if meta.len() != SYSTEM
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o400
        || stamp != version(&meta)
    {
        return Err(io::Error::other("changed guest image"));
    }
    Ok(())
}

/// Remove one system image that this enrollment's guests do not start from.
/// Whether there was one; none while another slot is at the images.
pub(super) fn remove_unused_image(config: &Config, kit: &Path) -> io::Result<bool> {
    let mut buf = [0; 4096];
    let cache = child_path(Path::new(&config.scratch), "guest-image", &mut buf)?;
    let lock = match File::open(cache) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(false),
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    let _lock = td_fs::HeldLock::new(lock);
    let key = image_key(config, kit).map_err(|_| invalid())?;
    let mut name = [0; 80];
    let used = format_into(&mut name, format_args!("{key}")).map_err(|_| invalid())?;
    remove_other(cache, used)
}

/// Removes one thing in `cache` that is not named `used`, of whatever kind.
fn remove_other(cache: &Path, used: &str) -> io::Result<bool> {
    for entry in fs::read_dir(cache)? {
        let entry = entry?;
        if entry.file_name() != used {
            landed::remove(&entry.path())?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn prepare(config: &Config, dir: &Path, kit: &Path) -> Result<bool, Failure> {
    let mut buf = [0; 4096];
    let cache = child_path(Path::new(&config.scratch), "guest-image", &mut buf)?;
    td_fs::private_dir(cache)?;
    let lock = directory(cache)?;
    lock.lock()?;
    // Unlocked before the close, as sibling slots spawn children.
    let lock = td_fs::HeldLock::new(lock);
    let key = image_key(config, kit)?;
    let mut name = [0; 80];
    let mut dest = [0; 4096];
    let image = child_path(
        cache,
        format_into(&mut name, format_args!("{key}")).map_err(|_| invalid())?,
        &mut dest,
    )?;
    let hit = match image.symlink_metadata() {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            build(config, dir, kit, image)?;
            lock.sync_all()?;
            false
        }
        Err(e) => return Err(e.into()),
    };
    verify(image)?;
    let mut target = [0; 4096];
    let clone = child_path(dir, "system.raw", &mut target)?;
    self::clone(dir, child_path(image, "system.raw", &mut [0; 4096])?, clone)?;
    Ok(hit)
}

fn stage(
    config: &Config,
    (builder, main): (&Path, Option<Id>),
    job: &Request<'_>,
    dir: &Path,
    machine: Option<&Id>,
    disk: &Path,
) -> Result<(), Failure> {
    let mut buf = [0; 4096];
    let root = child_path(dir, "job", &mut buf)?;
    fs::create_dir(root)?;
    copy(dir, Path::new(&config.objects), root, "objects")?;
    // On the job's disk, so a new tool leaves the system image as it is.
    fs::copy(builder, child_path(root, "td-builder", &mut [0; 4096])?)?;
    if let Some(id) = main {
        write!(
            File::create_new(child_path(root, "builder-main", &mut [0; 4096])?)?,
            "{id}"
        )?;
    }
    fs::rename(
        child_path(dir, "candidate.bundle", &mut [0; 4096])?,
        child_path(root, "candidate.bundle", &mut [0; 4096])?,
    )?;
    for name in [pins::FILES, pins::NOTES] {
        fs::rename(
            child_path(dir, name, &mut [0; 4096])?,
            child_path(root, name, &mut [0; 4096])?,
        )?;
    }
    let mut place = [0; 4096];
    if let Some(machine) = machine {
        let place = child_path(root, passes::INPUT, &mut place)?;
        passes::lend(Path::new(&config.scratch), machine, job.attempt, place)?;
    }
    File::create_new(child_path(root, "request", &mut [0; 4096])?)?
        .write_all(job.line.as_bytes())?;
    format_disk(dir, root, disk, INPUT)?;
    // The final region lies beyond the formatted filesystem.
    File::options()
        .write(true)
        .open(disk)?
        .set_len(INPUT + RESULT)?;
    Ok(())
}

fn console() -> io::Result<(UnixStream, Stdio)> {
    let (reader, writer) = UnixStream::pair()?;
    reader.set_read_timeout(Some(Duration::from_millis(5)))?;
    Ok((reader, Stdio::from(OwnedFd::from(writer))))
}

// The relay accepts connections before the driver opens the port, then
// immediately closes them. Only start the guest writer after the relay
// has actually delivered the fixed byte to the guest.
fn connect(path: &Path) -> io::Result<UnixStream> {
    static DIAL: td_fs::UnixConnectGroup = td_fs::UnixConnectGroup::new(4);
    let deadline = Instant::now().checked_add(INTERVAL).ok_or_else(invalid)?;
    let mut stream = DIAL.connect_until(td_fs::SocketPath::new(path)?, deadline)?;
    stream.set_nonblocking(true)?;
    stream.write_all(b"+")?;
    Ok(stream)
}

fn drain_port(stream: &mut UnixStream, buf: &mut [u8], progress: &mut dyn FnMut(&[u8])) -> bool {
    for _ in 0..32 {
        match stream.read(buf) {
            Ok(0) => return false,
            Ok(n) => {
                if let Some(data) = buf.get(..n) {
                    progress(data);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return err.kind() == io::ErrorKind::WouldBlock,
        }
    }
    true
}

// Poweroff can overtake the last virtio writes. Recover only a suffix
// whose addition reproduces the digest of the complete sandbox pipe.
fn finish_log(
    (count, mut digest): (u64, Sha256),
    length: u64,
    tail: &[u8],
    output: [u8; 32],
    progress: &mut dyn FnMut(&[u8]),
) {
    // Only the in-flight truncation notice can extend a capped stream.
    if count == (LOG_LIMIT + TRUNCATED.len()) as u64 {
        return;
    }
    if let Some(suffix) = length
        .checked_sub(count)
        .and_then(|n| usize::try_from(n).ok())
        .and_then(|n| tail.len().checked_sub(n))
        .and_then(|i| tail.get(i..))
    {
        digest.update(suffix);
        if digest.finalize() == output {
            if !suffix.is_empty() {
                progress(b"\n[td-forge: final output from ready report]\n");
                for chunk in suffix.chunks(progress::CHUNK) {
                    progress(chunk);
                }
            }
            return;
        }
    }
    progress(TRUNCATED);
}

pub(super) fn stop(child: &mut std::process::Child) -> io::Result<()> {
    let _ = child.kill();
    child.wait().map(|_| ())
}

/// The guest's console once it succeeded, none if `ended` stopped it.
fn wait(
    child: &mut std::process::Child,
    mut serial: UnixStream,
    socket: Option<&Path>,
    limit: Duration,
    progress: &mut dyn FnMut(&[u8]),
    ended: &mut dyn FnMut() -> bool,
) -> io::Result<Option<(u64, Sha256)>> {
    let start = Instant::now();
    let mut received = 0u64;
    let mut digest = Sha256::new();
    // td-vmm flushes each UART byte. Batch short reads, including partial
    // lines, and check the same deadline for a silent or a flooding guest.
    let mut buf = [0; 16384];
    let mut port = None;
    let mut last_try = None;
    let mut closed = false;
    while !closed && start.elapsed() < limit {
        let batch = Instant::now();
        let mut count = 0;
        while !closed && count < buf.len() && batch.elapsed() < INTERVAL {
            let Some(room) = buf.get_mut(count..) else {
                break;
            };
            match serial.read(room) {
                Ok(0) => closed = true,
                Ok(n) => count += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break
                }
                Err(_) => closed = true,
            }
        }
        if let Some(bytes) = buf.get(..count).filter(|data| !data.is_empty()) {
            progress(bytes);
        }
        let retry = if start.elapsed() < Duration::from_secs(10) {
            INTERVAL
        } else {
            Duration::from_secs(1)
        };
        if port.is_none()
            && received == 0
            && start.elapsed() < Duration::from_secs(120)
            && last_try.is_none_or(|t: Instant| t.elapsed() >= retry)
        {
            last_try = Some(Instant::now());
            port = socket.and_then(|path| connect(path).ok());
        }
        if let Some(stream) = port.as_mut() {
            if !drain_port(stream, &mut buf, &mut |chunk| {
                digest.update(chunk);
                received = received.saturating_add(chunk.len() as u64);
                progress(chunk);
            }) {
                port = None;
            }
        }
        // At its end the exit below comes first.
        if !closed && ended() {
            stop(child)?;
            return Ok(None);
        }
    }
    drop(serial);
    // EOF alone says nothing about monitor success.
    while start.elapsed() < limit {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(Some((received, digest))),
            Ok(Some(_)) => return Err(io::Error::other("ready VM failed")),
            Ok(None) if ended() => {
                stop(child)?;
                return Ok(None);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(err) => {
                let _ = stop(child);
                return Err(err);
            }
        }
    }
    stop(child)?;
    progress(b"\n[td-forge: ready VM deadline exceeded]\n");
    Err(io::Error::other("ready VM deadline exceeded"))
}

/// What the guest says of the data disk it was given.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Data {
    Keep,
    Lost,
    Unsaid,
}

/// The guest's report, its answers for the passes, and its word on the disk.
fn read_result(
    admission: &impl Reservations,
    mut file: File,
) -> Result<(Vec<u8>, Vec<u8>, Data), Failure> {
    if file.metadata()?.len() != INPUT + RESULT {
        return Err(invalid().into());
    }
    file.seek(SeekFrom::Start(INPUT + RESULT - 512))?;
    let mut mark = [0; COMMIT.len()];
    file.read_exact(&mut mark)?;
    if mark != COMMIT {
        return Err(io::Error::other("missing ready VM completion").into());
    }
    let mut word = [0; KEEP.len()];
    file.read_exact(&mut word)?;
    let data_disk = match &word {
        KEEP => Data::Keep,
        LOST => Data::Lost,
        _ => Data::Unsaid,
    };
    file.seek(SeekFrom::Start(INPUT))?;
    let data = transfer::receive(admission, &mut file)?;
    let mut digest = [0; 32];
    file.read_exact(&mut digest)?;
    if digest != Sha256::digest(&data) {
        return Err(invalid().into());
    }
    let mut answers = td_alloc::filled_vec(admission, passes::ANSWERS_LIMIT, 0)
        .map_err(|_| refs::Error::Allocation)?;
    file.read_exact(&mut answers)?;
    Ok((data, passes::reply(answers), data_disk))
}

/// The guest's report, if it answers what was asked. Only then its word on
/// the job's disk counts, which is kept, dropped or left; the verdict stands
/// whatever comes of that.
fn conclude<'r>(
    asked: &record::Asked<'_>,
    (reply, data): (&'r [u8], Data),
    start: Option<&landed::Start>,
    scratch: &Path,
    keep: impl FnOnce(&landed::Start) -> io::Result<()>,
) -> Result<Record<'r>, Failure> {
    let report = asked.answer(reply)?;
    let Some(start) = start else {
        return Ok(report);
    };
    let done = match data {
        Data::Lost => start.forget(scratch),
        _ if report.verdict != "pass" => return Ok(report),
        Data::Keep => keep(start),
        Data::Unsaid => Err(io::Error::other("the guest did not finish it")),
    };
    let _ = match (data, done) {
        (_, Err(e)) => writeln!(io::stderr().lock(), "td-forge: guest disk not kept: {e}"),
        (Data::Keep, _) => writeln!(io::stderr().lock(), "td-forge: guest disk kept"),
        _ => writeln!(
            io::stderr().lock(),
            "td-forge: the guest could not use its copy of the landed disk, which was dropped"
        ),
    };
    Ok(report)
}

pub(super) fn check(
    admission: &impl Reservations,
    config: &Config,
    tool: (&Path, Option<Id>),
    dir: &Path,
    asked: &record::Asked<'_>,
    guest: (&Path, Size),
    relay: &mut Relay<'_>,
) -> Result<Vec<u8>, Failure> {
    let machine = match asked.job.prior {
        // A result check runs no step.
        Some(_) => None,
        None => Some(machine(config, guest.0)?),
    };
    let guest = (guest, machine.as_ref());
    let (result, answers) = match boot(admission, config, tool, dir, asked, guest, relay) {
        Ok((reply, answers)) => (Ok(reply), answers),
        Err(e) => (Err(e), Vec::new()),
    };
    let scratch = Path::new(&config.scratch);
    let result = space::settle(scratch, result);
    if let (Ok(_), Some(machine)) = (&result, &machine) {
        relay.contradicted = passes::keep(admission, scratch, machine, asked.job.result, &answers);
    }
    result
}

/// The guest's report and its answers for the passes.
fn boot(
    admission: &impl Reservations,
    config: &Config,
    tool: (&Path, Option<Id>),
    dir: &Path,
    asked: &record::Asked<'_>,
    ((kit, size), machine): ((&Path, Size), Option<&Id>),
    relay: &mut Relay<'_>,
) -> Result<(Vec<u8>, Vec<u8>), Failure> {
    let job = asked.job;
    let started = Instant::now();
    let hit = prepare(config, dir, kit)?;
    let image = started.elapsed();
    let mut name = [0; 4096];
    let path = child_path(dir, "job.raw", &mut name)?;
    let pins = pins::Stage {
        sources: Path::new(&config.sources),
        objects: Path::new(&config.objects),
        scratch: Path::new(&config.scratch),
        dir,
        curl: "curl",
    };
    pins.run(admission, job, relay)?;
    stage(config, tool, job, dir, machine, path)?;
    let scratch = Path::new(&config.scratch);
    // Neither a result check nor one of documents builds anything.
    let start = if job.prior.is_none() && !config.light && data_disk(kit)? {
        let mut buf = [0; 4096];
        let repository = child_path(dir, pins::REPOSITORY, &mut buf)?;
        let mirror = config.mirror().ok();
        Some(landed::Start::new(scratch, dir, repository, job, mirror)?)
    } else {
        None
    };
    let from = match &start {
        Some(start) if start.landed() => "landed",
        Some(_) => "empty",
        None => "none",
    };
    // A zero-padded empty initramfs leaves direct root mounting to Linux.
    File::create_new(child_path(dir, "empty.cpio", &mut [0; 4096])?)?.set_len(512)?;
    const CMDLINE: &str = "console=ttyS0 panic=-1 hostname=td-ready root=/dev/vda rootfstype=btrfs rw rootwait init=/tools/td-forge -- ready-vm-init";
    let cpus = size.cpus();
    let boot = Instant::now();
    let (serial, output) = console()?;
    let endpoint = directory(dir)?;
    let id = endpoint.metadata()?;
    let mut name = [0; 96];
    let socket = format_into(
        &mut name,
        format_args!("/proc/self/fd/{}/{PORT}", endpoint.as_raw_fd()),
    )
    .map_err(|_| invalid())?;
    let mut vm = Command::new(child_path(kit, MONITOR, &mut [0; 4096])?)
        .current_dir(dir)
        .env_clear()
        .arg(child_path(kit, KERNEL, &mut [0; 4096])?)
        .args(["empty.cpio", CMDLINE, "--acpi", "--cpus"])
        .arg(format_into(&mut [0; 8], format_args!("{cpus}")).map_err(|_| invalid())?)
        .arg("--memory-mib")
        .arg(
            format_into(&mut [0; 16], format_args!("{}", size.memory_mib))
                .map_err(|_| invalid())?,
        )
        .args(["--disk-rw", "system.raw", "--install-target", "job.raw"])
        .args(["--endpoint-dir", "."])
        .arg(format_into(&mut [0; 32], format_args!("{}", id.dev())).map_err(|_| invalid())?)
        .arg(format_into(&mut [0; 32], format_args!("{}", id.ino())).map_err(|_| invalid())?)
        .args(["--vm-port", PORT])
        .args(start.iter().flat_map(|_| ["--data-disk-rw", landed::DISK]))
        .stdin(lease(dir)?)
        .stdout(output)
        .spawn()?;
    let timeout = limit(job.prior.is_some());
    let log = wait(
        &mut vm,
        serial,
        Some(Path::new(socket)),
        timeout,
        relay.progress,
        relay.ended,
    )?
    .ok_or(Failure::CheckEnded(job.id))?;
    let elapsed = boot.elapsed();
    let (reply, answers, data) = read_result(admission, File::open(path)?)?;
    let report = conclude(asked, (&reply, data), start.as_ref(), scratch, |start| {
        start.keep(scratch, dir, job, config.mirror().ok())
    })?;
    finish_log(
        log,
        report.length,
        report.log,
        report.output,
        relay.progress,
    );
    let _ = writeln!(
        io::stderr().lock(),
        "td-forge: guest image={} disk={from} image_ms={} input_ms={} vm_ms={} sandbox_ms={} cpus={cpus} memory_mib={}",
        if hit { "reuse" } else { "built" },
        image.as_millis(),
        boot.duration_since(started)
            .saturating_sub(image)
            .as_millis(),
        elapsed.as_millis(),
        report.millis,
        size.memory_mib,
    );
    Ok((reply, answers))
}

fn open_port() -> Option<File> {
    // Up to three virtio disks and one console. Linux numbers the console
    // by device index, so check port zero on each possible device.
    for device in 0..4 {
        let mut buf = [0; 96];
        let name = format_into(
            &mut buf,
            format_args!("/sys/class/virtio-ports/vport{device}p0/name"),
        )
        .ok()?;
        let mut value = [0; 32];
        if let Ok(mut file) = File::open(name) {
            let n = file.read(&mut value).ok()?;
            if value.get(..n)? == b"org.td.vm.1\n" {
                let path = format_into(&mut buf, format_args!("/dev/vport{device}p0")).ok()?;
                return File::options()
                    .read(true)
                    .write(true)
                    .custom_flags(0o4000) // O_NONBLOCK
                    .open(path)
                    .ok();
            }
        }
    }
    None
}

fn guest_port() -> Option<File> {
    let start = Instant::now();
    let mut port = None;
    while start.elapsed() < Duration::from_secs(5) {
        if port.is_none() {
            port = open_port();
        }
        if let Some(file) = port.as_mut() {
            let mut token = [0];
            if matches!(file.read(&mut token), Ok(1)) && token == *b"+" {
                return port;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

/// Remove what a check may not find of an earlier one.
fn tidy(outputs: &Path) -> io::Result<()> {
    for entry in fs::read_dir(outputs)? {
        let entry = entry?;
        let dir = entry.file_type()?.is_dir();
        if dir && KEPT.iter().any(|name| entry.file_name() == *name) {
            continue;
        }
        if dir {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Make the mounted disk of outputs ready for a check. One that cannot be
/// goes the way of one that did not mount: off, and the check starts from
/// nothing. One that also stays mounted ends the check, as its verdicts
/// could answer it.
fn take_disk(outputs: &Path, off: impl FnOnce() -> io::Result<()>) -> io::Result<Data> {
    if let Err(e) = tidy(outputs) {
        let _ = writeln!(io::stderr().lock(), "td-forge: cannot tidy the disk: {e}");
        off()?;
        return Ok(Data::Lost);
    }
    Ok(Data::Keep)
}

/// The outputs that the last build of each target needed, a line each, from
/// the evaluator's records. False if one is of a form not known here.
fn roots(outputs: &Path, out: &mut impl Write) -> io::Result<bool> {
    use std::io::BufRead;
    let mut buf = [0; 4096];
    let dir = match fs::read_dir(child_path(outputs, "gc-roots", &mut buf)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    let mut any = false;
    // What is skipped here `gc_roots::listing` of the evaluator skips too.
    for worktree in dir {
        let worktree = worktree?;
        if !worktree.file_type()?.is_dir() {
            continue;
        }
        for record in fs::read_dir(worktree.path())? {
            let record = record?;
            let name = record.file_name();
            if !record.file_type()?.is_file()
                || !name
                    .to_str()
                    .is_some_and(|name| name.ends_with(".roots") && !name.starts_with('.'))
            {
                continue;
            }
            let mut lines = io::BufReader::new(File::open(record.path())?).lines();
            if lines.next().transpose()?.as_deref() != Some(ROOTS) {
                return Ok(false);
            }
            for line in lines {
                if let Some(name) = line?.strip_prefix("out ") {
                    writeln!(out, "{name}")?;
                    any = true;
                }
            }
        }
    }
    Ok(any)
}

fn unmount(outputs: &Path) -> io::Result<()> {
    success(
        Command::new("/bin/umount").arg(outputs),
        "unmounting the data disk",
    )
}

/// Leave on the data disk only what the last builds needed, and unmount it.
fn finish_disk(outputs: &Path, owner: &fs::Metadata) -> io::Result<()> {
    const LIST: &str = "/tmp/roots";
    let mut list = File::create_new(LIST)?;
    if roots(outputs, &mut list)? {
        let (mut store, mut db) = ([0; 4096], [0; 4096]);
        success(
            Command::new("/input/td-builder")
                .arg("store-gc-unused")
                .arg(child_path(outputs, "build-cache/store", &mut store)?)
                .arg(child_path(outputs, "build-cache/db", &mut db)?)
                .args(["--roots", LIST])
                .uid(owner.uid())
                .gid(owner.gid()),
            "collecting unused outputs failed",
        )?;
    }
    tidy(outputs)?;
    unmount(outputs)
}

pub(crate) fn init() -> Result<ExitCode, Failure> {
    if std::process::id() != 1
        || Path::new("/proc/self").try_exists()?
        || !Path::new("/input").is_dir()
    {
        return Err(Failure::Usage);
    }
    for (kind, path) in [("devtmpfs", "/dev"), ("proc", "/proc"), ("sysfs", "/sys")] {
        // The first mount supplies /dev/null itself.
        if !Command::new("/bin/mount")
            .env_clear()
            .args(["-t", kind, kind, path])
            .status()?
            .success()
        {
            return Err(io::Error::other("guest mount failed").into());
        }
    }
    success(&mut Command::new("/bin/devpts"), "guest devpts failed")?;
    let meta = fs::metadata("/work")?;
    if meta.uid() == 0 || meta.gid() == 0 {
        return Err(Failure::Usage);
    }
    success(
        Command::new("/bin/mount").args(["-t", "btrfs", "-o", "ro", "/dev/vdb", "/input"]),
        "mounting guest inputs",
    )?;
    let outputs = Path::new(OUTPUTS);
    let mut data = Data::Unsaid;
    if Path::new(DATA).try_exists()? {
        success(
            Command::new("/bin/mkdir")
                .arg("-p")
                .arg(outputs)
                .uid(meta.uid())
                .gid(meta.gid()),
            "making the outputs directory",
        )?;
        // Without the disk the check builds on the system's, from nothing.
        let mounted = Command::new("/bin/mount")
            .env_clear()
            .args(["-t", "btrfs", "-o", "noatime", DATA, OUTPUTS])
            .status()?
            .success();
        data = Data::Lost;
        if mounted {
            data = take_disk(outputs, || unmount(outputs))?;
        }
    }
    let mut reply = File::create_new("/reply")?;
    // Keep the port open through unmount and poweroff while the monitor
    // drains pending output. Never fall back to per-byte UART writes.
    let port = guest_port();
    let log = port
        .as_ref()
        .and_then(|f| f.try_clone().ok())
        .map(Stdio::from)
        .unwrap_or_else(|| {
            if let Ok(mut console) = File::options()
                .write(true)
                .custom_flags(0o400)
                .open("/dev/console")
            {
                let _ = console.write_all(b"td-forge: guest log port unavailable\n");
            }
            Stdio::null()
        });
    let status = Command::new(GUEST)
        .arg("ready-vm-guest")
        .env_clear()
        .env("PATH", "/bin")
        .uid(meta.uid())
        .gid(meta.gid())
        .stdin(Stdio::null())
        .stdout(Stdio::from(reply.try_clone()?))
        .stderr(log)
        .status()?;
    if !status.success() {
        return Err(invalid().into());
    }
    if data == Data::Keep && finish_disk(outputs, &meta).is_err() {
        data = Data::Unsaid;
    }
    success(
        Command::new("/bin/umount").arg("/input"),
        "unmounting guest inputs",
    )?;
    let mut output = File::options().write(true).open("/dev/vdb")?;
    if output.seek(SeekFrom::End(0))? != INPUT + RESULT || reply.metadata()?.len() > RESULT - 512 {
        return Err(invalid().into());
    }
    reply.rewind()?;
    output.seek(SeekFrom::Start(INPUT))?;
    let len = reply.metadata()?.len();
    if io::copy(&mut reply.take(RESULT - 512), &mut output)? != len {
        return Err(invalid().into());
    }
    output.sync_all()?;
    output.seek(SeekFrom::Start(INPUT + RESULT - 512))?;
    let mut end = [0; COMMIT.len() + KEEP.len()];
    let (mark, word) = end.split_at_mut(COMMIT.len());
    mark.copy_from_slice(COMMIT);
    word.copy_from_slice(match data {
        Data::Keep => KEEP,
        Data::Lost => LOST,
        Data::Unsaid => &[0; 5],
    });
    output.write_all(&end)?;
    output.sync_all()?;
    success(&mut Command::new("/bin/poweroff"), "guest poweroff failed")?;
    Ok(ExitCode::FAILURE)
}

pub(super) fn hash(path: &Path) -> io::Result<[u8; 32]> {
    let mut h = Sha256::new();
    drain(File::open(path)?, &mut h, |_| Ok(()))?;
    Ok(h.finalize())
}

fn send(out: &mut impl Write, mut bytes: &[u8]) -> io::Result<()> {
    let start = Instant::now();
    while !bytes.is_empty() && start.elapsed() < Duration::from_millis(250) {
        match out.write(bytes) {
            Ok(0) => break,
            Ok(n) => bytes = bytes.get(n..).ok_or_else(invalid)?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(e) => return Err(e),
        }
    }
    if bytes.is_empty() {
        Ok(())
    } else {
        Err(io::ErrorKind::TimedOut.into())
    }
}

// Bound virtio output independently of hashing and retaining the actual log.
fn mirror(mut out: impl Write, limit: usize) -> impl FnMut(&[u8]) {
    let mut remaining = Some(limit);
    move |bytes| {
        let Some(left) = remaining.take() else {
            return;
        };
        if bytes.len() > left {
            if let Some(prefix) = bytes.get(..left) {
                let _ = send(&mut out, prefix);
            }
            let _ = send(&mut out, TRUNCATED);
        } else if send(&mut out, bytes).is_ok() {
            remaining = Some(left - bytes.len());
        } else {
            let _ = send(&mut out, TRUNCATED);
        }
    }
}

pub(crate) fn guest() -> Result<ExitCode, Failure> {
    if std::env::current_exe()? != Path::new(GUEST) {
        return Err(Failure::Usage);
    }
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut buf = [0; pull::HEADER];
    let mut file = File::open("/input/request")?;
    let line = buf
        .get_mut(..file.metadata()?.len() as usize)
        .ok_or_else(invalid)?;
    file.read_exact(line)?;
    let job = Request::parse(std::str::from_utf8(line).map_err(|_| invalid())?)?;
    let main = tool::read_id(Path::new("/input/builder-main"), job.format)?;
    // The files go beside the snapshot's, which on this disk is a private
    // copy, and in place of one whose pin moved. A recipe's vendored set goes
    // whole: a crate its lock no longer names is refused.
    let (mut new, mut old, mut buf) = ([0; 4096], [0; 4096], [0; 4096]);
    let new = child_path(Path::new("/input/pinned"), pins::VENDOR, &mut new)?;
    let old = child_path(Path::new("/sources"), pins::VENDOR, &mut old)?;
    if new.try_exists()? {
        for set in fs::read_dir(new)? {
            let name = set?.file_name();
            let name = name.to_str().ok_or_else(invalid)?;
            tool::gone(fs::remove_dir_all(child_path(old, name, &mut buf)?))?;
        }
    }
    success(
        Command::new("/bin/cp").current_dir("/input/pinned").args([
            "-R",
            "-P",
            "--remove-destination",
            "--",
            ".",
            "/sources",
        ]),
        "adding the pinned files",
    )?;
    let mut notes = [0; pins::NOTE_BYTES + 1];
    let notes = read_text(File::open("/input/pinned-notes")?, &mut notes)?;
    let mut lent = [0; 4096];
    let lent = child_path(Path::new("/input"), passes::INPUT, &mut lent)?;
    let inputs = Inputs {
        builder: Path::new("/input/td-builder"),
        objects: Path::new("/input/objects"),
        sources: Path::new("/sources"),
        tools: Path::new("/toolchain"),
        cache: None,
        passes: lent.try_exists()?.then_some(lent),
        notes: notes.as_bytes(),
        main,
    };
    let builder = hash(inputs.builder)?;
    fs::copy("/input/candidate.bundle", "/work/candidate.bundle")?;
    let bundle = hash(Path::new("/work/candidate.bundle"))?;
    let run = sandbox::check(
        &admission,
        inputs,
        Path::new("/work"),
        &job,
        &mut mirror(io::stderr().lock(), LOG_LIMIT),
    )?;
    let report = record::encode(&admission, &job, builder, bundle, &run)?;
    let mut out = io::stdout().lock();
    transfer::send(&mut out, &report)?;
    out.write_all(&Sha256::digest(&report))?;
    out.write_all(&passes::read_answers(&admission, Path::new("/work/job")))?;
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        cpus: 64,
        memory_mib: 65536,
    };

    #[test]
    fn the_monitor_states_its_limits_in_one_exact_line() {
        assert_eq!(parse_limits("cpus 64 memory-mib 65536\n"), Some(LIMITS));
        for bad in [
            "cpus 64 memory-mib 65536",
            "cpus 64 memory-mib 65536 extra\n",
            "cpus 0 memory-mib 65536\n",
            "cpus 256 memory-mib 65536\n",
            "cpus 8 memory-mib 4096\n",
            "memory-mib 65536 cpus 64\n",
            "",
        ] {
            assert_eq!(parse_limits(bad), None, "{bad:?}");
        }
        let info = "MemTotal:       65107524 kB\nMemFree:         1048576 kB\n";
        assert_eq!(meminfo_total_mib(info), Some(63581));
        assert_eq!(meminfo_total_mib("MemFree: 1 kB\n"), None);
    }

    #[test]
    fn the_lowest_finite_cgroup_memory_limit_bounds_the_host() -> io::Result<()> {
        let root = td_fs::TempDir::new("forge-cgroup")?;
        fs::create_dir_all(root.join("a/b/c"))?;
        fs::write(root.join("a/memory.max"), b"8589934592\n")?;
        fs::write(root.join("a/b/memory.max"), b"max\n")?;
        fs::write(root.join("a/b/c/memory.max"), b"17179869184\n")?;
        let limit = |groups| cgroup_limit_mib(root.path(), groups);
        assert_eq!(limit("0::/a/b/c\n")?, Some(8192));
        assert_eq!(limit("0::/a/b\n")?, Some(8192));
        assert_eq!(limit("0::/\n")?, None);
        assert_eq!(limit("1:name=systemd:/a\n")?, None);
        fs::write(root.join("a/memory.max"), b"lots\n")?;
        assert!(limit("0::/a\n").is_err());
        Ok(())
    }

    #[test]
    fn only_a_silent_usage_refusal_means_an_older_monitor() -> io::Result<()> {
        let current = Limits {
            cpus: 32,
            memory_mib: 32768,
        };
        for (index, (body, expected)) in [
            ("echo 'cpus 32 memory-mib 32768'", Some(current)),
            (
                "echo 'usage: td-vmm KERNEL' >&2; exit 1",
                Some(LEGACY_LIMITS),
            ),
            ("echo usage; exit 1", None),
            ("exit 0", None),
            ("exit 2", None),
            ("echo 'cpus 32 memory-mib 32768 more'", None),
        ]
        .into_iter()
        .enumerate()
        {
            let kit = td_fs::TempDir::new("forge-monitor")?;
            // A child shell writes it: a descriptor open for writing here
            // reaches any child a sibling test is spawning, and until that
            // child execs, running the monitor fails with ETXTBSY.
            let written = Command::new("/bin/sh")
                .args([
                    "-c",
                    "printf '%s' \"$2\" > \"$1\" && chmod 700 \"$1\"",
                    "sh",
                ])
                .arg(kit.join(MONITOR))
                .arg(format!("#!/bin/sh\n{body}\n"))
                .status()?;
            assert!(written.success());
            assert_eq!(limits(kit.path()).ok(), expected, "{index}: {body}");
        }
        Ok(())
    }

    #[test]
    fn a_small_guest_fits_beside_what_the_others_are_set_to() {
        // Beside one of 16 GiB: 8 for it and 2 for the host.
        assert!(beside(26 << 10, 1, 16384));
        assert!(!beside((26 << 10) - 1, 1, 16384));
        assert!(!beside(31744, 1, 23552));
        // The same host with a smaller guest, or a larger host.
        assert!(beside(31744, 1, 21504));
        assert!(beside(63488, 2, 23552));
        assert!(!beside(63488, 2, 28672));
    }

    #[test]
    fn a_default_guest_shares_what_the_host_reserve_leaves() {
        // A 32 GB laptop with one slot, a 64 GB builder with two.
        assert_eq!(share(31744, 1, LIMITS), Some(23552));
        assert_eq!(share(63488, 2, LIMITS), Some(23552));
        assert_eq!(share(31744, 1, LEGACY_LIMITS), Some(16384));
        assert_eq!(share(262144, 1, LIMITS), Some(65536));
        // Below the floor for every slot, the host is refused.
        assert_eq!(share(10240, 1, LIMITS), None);
        assert_eq!(share(16384, 2, LIMITS), None);
        assert_eq!(share(2048, 1, LIMITS), None);
        assert_eq!(share(16384, 1, LIMITS), Some(12288));
    }

    #[test]
    fn an_explicit_guest_keeps_the_floor_the_monitor_and_host_minimum() {
        assert!(fits(31744, 1, LIMITS, 8192));
        assert!(fits(31744, 1, LIMITS, 29696));
        assert!(!fits(31744, 1, LIMITS, 29697));
        assert!(!fits(31744, 1, LIMITS, 8191));
        assert!(!fits(31744, 2, LIMITS, 15000));
        assert!(!fits(262144, 1, LEGACY_LIMITS, 16385));
        assert!(fits(262144, 1, LEGACY_LIMITS, 16384));
    }

    #[test]
    fn guests_take_every_allowed_cpu_up_to_the_monitor() {
        let host = std::thread::available_parallelism().map_or(1, |n| n.get());
        let size = |cpus| {
            Size {
                memory_mib: 8192,
                limits: Limits {
                    cpus,
                    memory_mib: 65536,
                },
            }
            .cpus()
        };
        assert_eq!(size(1), 1);
        assert_eq!(usize::from(size(64)), host.min(64));
    }

    #[test]
    fn a_surviving_child_holds_its_lease_until_timeout_reaps_it() -> io::Result<()> {
        let dir = td_fs::TempDir::new("guest-timeout")?;
        let guard = directory(dir.path().parent().ok_or_else(invalid)?)?;
        let (serial, output) = console()?;
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(lease(dir.path())?)
            .stdout(output)
            .spawn()?;
        let blocked = guard.try_lock();
        let mut log = Vec::new();
        let mut progress = |data: &[u8]| log.extend_from_slice(data);
        let result = wait(
            &mut child,
            serial,
            None,
            INTERVAL,
            &mut progress,
            &mut || false,
        );
        assert!(log.ends_with(b"ready VM deadline exceeded]\n"));
        assert!(matches!(blocked, Err(fs::TryLockError::WouldBlock)));
        assert!(result.is_err_and(|e| e.to_string().contains("deadline exceeded")));
        assert!(child.try_wait()?.is_some_and(|s| !s.success()));
        // A concurrent fork can briefly retain the lock until exec.
        guard.lock()?;
        drop(guard);
        let (serial, output) = console()?;
        let mut crash = Command::new("false")
            .stdin(lease(dir.path())?)
            .stdout(output)
            .spawn()?;
        assert!(wait(
            &mut crash,
            serial,
            None,
            Duration::from_secs(10),
            &mut |_| {},
            &mut || false,
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn console_streams_before_exit_and_drains_the_final_partial_line() -> io::Result<()> {
        let (serial, output) = console()?;
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(output)
            .spawn()?;
        let mut input = child.stdin.take().ok_or_else(invalid)?;
        let first = b"boot\r\nbuilding\x00\xff";
        input.write_all(first)?;
        let mut input = Some(input);
        let mut live = Vec::new();
        wait(
            &mut child,
            serial,
            None,
            Duration::from_secs(10),
            &mut |bytes| {
                live.extend_from_slice(bytes);
                if live == first {
                    if let Some(mut sender) = input.take() {
                        let _ = sender.write_all(b"\r\npower off");
                    }
                }
            },
            &mut || false,
        )?;
        assert_eq!(live, b"boot\r\nbuilding\x00\xff\r\npower off");
        Ok(())
    }

    #[test]
    fn console_flood_cannot_extend_the_monitor_deadline() -> io::Result<()> {
        let (serial, output) = console()?;
        let mut child = Command::new("cat")
            .arg("/dev/zero")
            .stdout(output)
            .stderr(Stdio::null())
            .spawn()?;
        let result = wait(&mut child, serial, None, INTERVAL, &mut |_| {}, &mut || {
            false
        });
        assert!(result.is_err_and(|e| e.to_string().contains("deadline exceeded")));
        assert!(child.try_wait()?.is_some_and(|s| !s.success()));
        Ok(())
    }

    /// While the console is open, and once the guest closed it.
    #[test]
    fn a_guest_whose_job_ended_is_stopped_and_reaped() -> io::Result<()> {
        for open in [true, false] {
            let (serial, output) = console()?;
            let output = if open {
                output
            } else {
                drop(output);
                Stdio::null()
            };
            let mut child = Command::new("sleep").arg("30").stdout(output).spawn()?;
            let limit = Duration::from_secs(20);
            let mut asked = 0;
            let result = wait(&mut child, serial, None, limit, &mut |_| {}, &mut || {
                asked += 1;
                asked == 3
            })?;
            assert!(result.is_none());
            assert_eq!(asked, 3);
            assert!(child.try_wait()?.is_some_and(|s| !s.success()));
        }
        Ok(())
    }

    #[test]
    fn shutdown_recovers_only_the_missing_verified_suffix() {
        let recover = |head: &[u8], tail: &[u8]| {
            let mut hash = Sha256::new();
            hash.update(head);
            let mut out = Vec::new();
            finish_log(
                (head.len() as u64, hash),
                6,
                tail,
                Sha256::digest(b"abcdef"),
                &mut |data| out.extend_from_slice(data),
            );
            out
        };
        assert!(recover(b"abcdef", b"def").is_empty());
        assert!(recover(b"abcd", b"def").ends_with(b"]\nef"));
        assert_eq!(recover(b"ab", b"def"), TRUNCATED);
        assert_eq!(recover(b"abxx", b"def"), TRUNCATED);
        assert_eq!(recover(b"abcdefg", b"def"), TRUNCATED);
        let mut extra = Vec::new();
        finish_log(
            ((LOG_LIMIT + TRUNCATED.len()) as u64, Sha256::new()),
            LOG_LIMIT as u64 + 1,
            b"end",
            [0; 32],
            &mut |data| extra.extend_from_slice(data),
        );
        assert!(extra.is_empty());
    }

    #[test]
    fn port_retries_partial_writes_and_preserves_binary_packets() -> io::Result<()> {
        #[derive(Default)]
        struct Writer(Vec<u8>, bool);
        impl Write for Writer {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if !std::mem::replace(&mut self.1, true) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let n = data.len().min(3);
                self.0.extend_from_slice(data.get(..n).ok_or_else(invalid)?);
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut writer = Writer::default();
        let payload = b"\0\xffbuild\r\n";
        send(&mut writer, payload)?;
        assert_eq!(writer.0, payload);
        let (mut tx, mut rx) = UnixStream::pair()?;
        rx.set_nonblocking(true)?;
        let mut output = Vec::new();
        assert!(drain_port(&mut rx, &mut [0; 4], &mut |data| output
            .extend_from_slice(data)));
        assert!(output.is_empty());
        tx.write_all(payload)?;
        drop(tx);
        // A test thread's fork holds a copy of `tx` until its exec, so EOF
        // may come a pass later, as `wait` keeps polling for it.
        rx.set_nonblocking(false)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no EOF: {output:?}");
            rx.set_read_timeout(Some(left))?;
            if !drain_port(&mut rx, &mut [0; 4], &mut |bytes| {
                output.extend_from_slice(bytes)
            }) {
                break;
            }
        }
        assert_eq!(output, payload);
        Ok(())
    }

    #[test]
    fn sandbox_port_preserves_line_endings_and_marks_only_the_first_loss() {
        let mut out = Vec::new();
        {
            let mut send = mirror(&mut out, 3);
            send(b"a\n");
            send(b"b\n");
            send(b"c");
        }
        assert_eq!(out.strip_suffix(TRUNCATED), Some(b"a\nb".as_slice()));
        out.clear();
        mirror(&mut out, 3)(b"a\n");
        assert_eq!(out, b"a\n");
    }

    #[test]
    fn staging_and_enrollment_require_real_input_directories() -> io::Result<()> {
        let dir = td_fs::TempDir::new("guest-input")?;
        let link = dir.join("alias");
        std::os::unix::fs::symlink(".", &link)?;
        input_dir(dir.path())?;
        assert!(input_dir(&link).is_err());
        for name in ["bin", "lib", "store"] {
            fs::create_dir(dir.join(name))?;
        }
        std::os::unix::fs::symlink(".", dir.join("td"))?;
        assert!(runtime(dir.path()).is_err());
        fs::remove_file(dir.join("td"))?;
        fs::create_dir_all(dir.join("td/store"))?;
        runtime(dir.path())?;
        Ok(())
    }

    #[test]
    fn a_kept_disk_carries_outputs_and_no_verdict() -> io::Result<()> {
        let dir = td_fs::TempDir::new("guest-outputs")?;
        for name in KEPT.iter().copied().chain(["check-memo", "scratch"]) {
            fs::create_dir_all(dir.join(name))?;
            fs::write(dir.join(name).join("file"), name)?;
        }
        fs::write(dir.join("automatic-gc"), "")?;
        fs::remove_dir_all(dir.join("seed-db"))?;
        std::os::unix::fs::symlink("scratch", dir.join("seed-db"))?;
        tidy(dir.path())?;
        let mut names = fs::read_dir(dir.path())?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        assert_eq!(
            names,
            ["build-cache", "gc-roots", "seed-store", "td-shell-cache"]
        );
        assert_eq!(fs::read(dir.join("build-cache/file"))?, b"build-cache");
        Ok(())
    }

    #[test]
    fn a_disk_that_cannot_be_tidied_counts_as_lost() -> io::Result<()> {
        let dir = td_fs::TempDir::new("guest-outputs")?;
        fs::create_dir(dir.join("check-memo"))?;
        let never = || -> io::Result<()> { Err(invalid()) };
        assert_eq!(take_disk(dir.path(), never)?, Data::Keep);
        assert!(!dir.join("check-memo").exists());
        // What reads as an error, as a damaged file system does.
        let damaged = dir.join("file");
        fs::write(&damaged, "")?;
        let mut off = false;
        let took = take_disk(&damaged, || {
            off = true;
            Ok(())
        });
        assert_eq!((took?, off), (Data::Lost, true));
        assert!(take_disk(&damaged, never).is_err());
        Ok(())
    }

    #[test]
    fn a_report_for_another_job_moves_no_disk() -> io::Result<()> {
        let dir = td_fs::TempDir::new("guest-answer")?;
        let sha = "a".repeat(64);
        let [tip, base, other] = ["b", "c", "d"].map(|c| c.repeat(40));
        let line = |tree: &str| {
            format!("{sha} full {sha} refs/heads/work/example 1:{tip} {base} {tip} {base} {tip} {tree} split {sha} {sha} 1 0 -")
        };
        let (ours, theirs) = (line(&tip), line(&other));
        let parse = |line| Request::parse(line).map_err(|_| invalid());
        let (ours, theirs) = (parse(&ours)?, parse(&theirs)?);
        let asked = record::Asked {
            job: &ours,
            builder: [1; 32],
            bundle: [2; 32],
        };
        let start = landed::Start::copied(&base);
        td_fs::private_dir(&dir.join("landed"))?;
        let kept = dir.join("landed").join(&base);
        for (job, builder, bundle, verdict, data, keeps, drops) in [
            (&theirs, 1, 2, "fail", Data::Lost, false, false),
            (&theirs, 1, 2, "fail", Data::Keep, false, false),
            (&ours, 9, 2, "fail", Data::Lost, false, false),
            (&ours, 1, 9, "fail", Data::Lost, false, false),
            (&theirs, 1, 2, "pass", Data::Keep, false, false),
            (&ours, 9, 2, "pass", Data::Keep, false, false),
            (&ours, 1, 9, "pass", Data::Keep, false, false),
            (&ours, 1, 2, "fail", Data::Keep, false, false),
            (&ours, 1, 2, "pass", Data::Unsaid, false, false),
            (&ours, 1, 2, "pass", Data::Keep, true, false),
            (&ours, 1, 2, "fail", Data::Lost, false, true),
        ] {
            fs::create_dir_all(&kept)?;
            let id = |byte: u8| Id::Sha256([byte; 32]);
            let run = sandbox::Run {
                verdict,
                output: Sha256::digest(b""),
                length: 0,
                millis: 1,
                log: Vec::new(),
                manifest: format!(
                    "{}tree {}\nagainst {base}\nbuilder {}\nrecorder {sha}\nend 0 0\n",
                    "td-ready-manifest 1\n",
                    job.tree,
                    id(builder)
                )
                .into_bytes(),
            };
            let admission = td_alloc::Alloc::UNLIMITED;
            let reply = record::encode(&admission, job, [builder; 32], [bundle; 32], &run)
                .map_err(|_| invalid())?;
            assert!(Record::parse(&reply).is_ok());
            let mut stored = false;
            let done = conclude(&asked, (&reply, data), Some(&start), dir.path(), |_| {
                stored = true;
                Ok(())
            });
            let answers = std::ptr::eq(job, &ours) && (builder, bundle) == (1, 2);
            assert_eq!(done.is_ok(), answers);
            assert_eq!((stored, !kept.exists()), (keeps, drops));
        }
        Ok(())
    }

    #[test]
    fn what_the_last_builds_needed_is_read_from_their_records() -> io::Result<()> {
        let dir = td_fs::TempDir::new("guest-roots")?;
        let read = || -> io::Result<(bool, String)> {
            let mut out = Vec::new();
            let any = roots(dir.path(), &mut out)?;
            Ok((any, String::from_utf8(out).map_err(|_| invalid())?))
        };
        assert_eq!(read()?, (false, String::new()));
        let record = dir.join("gc-roots/0123");
        fs::create_dir_all(&record)?;
        fs::write(record.join(".build-x.roots.tmp"), "torn")?;
        assert!(!read()?.0);
        fs::write(
            record.join("build-x.roots"),
            "td-gc-roots 1\nworktree /job/repo\nout abc-x\nmemo check-memo/y\nout def-y\n",
        )?;
        assert_eq!(read()?, (true, "abc-x\ndef-y\n".to_owned()));
        // As the evaluator does, it passes over what is no record.
        fs::write(dir.join("gc-roots/stray"), "x")?;
        fs::write(record.join(".roots"), "x")?;
        fs::write(record.join(".build-y.roots"), "x")?;
        fs::create_dir(record.join("dir.roots"))?;
        std::os::unix::fs::symlink("nowhere", record.join("link.roots"))?;
        assert_eq!(read()?, (true, "abc-x\ndef-y\n".to_owned()));
        // Another form may mean something else by the same words.
        fs::write(record.join("build-z.roots"), "td-gc-roots 2\nout z\n")?;
        assert!(!read()?.0);
        Ok(())
    }

    #[test]
    fn only_a_complete_bounded_guest_reply_survives() -> io::Result<()> {
        let dir = td_fs::TempDir::new("ready-guest")?;
        let path = dir.path().join("report");
        let mut file = File::create_new(&path)?;
        let admission = td_alloc::Alloc::UNLIMITED;
        let read = || read_result(&admission, File::open(&path)?);
        file.set_len(INPUT + RESULT)?;
        file.seek(SeekFrom::Start(INPUT))?;
        assert!(read().is_err());
        transfer::send(&mut file, b"report")?;
        file.write_all(&Sha256::digest(b"report"))?;
        file.write_all(b"pass x\n")?;
        assert!(read().is_err());
        file.seek(SeekFrom::Start(INPUT + RESULT - 512))?;
        file.write_all(COMMIT)?;
        assert!(read().is_ok_and(|(data, answers, disk)| data == b"report"
            && answers == b"pass x\n"
            && disk == Data::Unsaid));
        for (word, said) in [(KEEP, Data::Keep), (LOST, Data::Lost)] {
            let mut file = File::options().write(true).open(&path)?;
            file.seek(SeekFrom::Start(INPUT + RESULT - 512 + COMMIT.len() as u64))?;
            file.write_all(word)?;
            assert!(read().is_ok_and(|(_, _, disk)| disk == said));
        }
        file.seek(SeekFrom::Start(INPUT + 4))?;
        file.write_all(b"x")?;
        assert!(read().is_err());
        file.seek(SeekFrom::Start(INPUT))?;
        file.write_all(&u32::MAX.to_be_bytes())?;
        assert!(read().is_err());
        Ok(())
    }

    #[test]
    fn whatever_lies_beside_the_used_image_goes() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-images")?;
        for name in ["used", "old"] {
            fs::create_dir(dir.join(name))?;
            fs::write(dir.join(name).join("system.raw"), "")?;
        }
        fs::write(dir.join("stray"), "")?;
        std::os::unix::fs::symlink("used", dir.join("link"))?;
        for _ in 0..3 {
            assert!(remove_other(dir.path(), "used")?);
        }
        assert!(!remove_other(dir.path(), "used")?);
        assert!(dir.join("used").join("system.raw").exists());
        Ok(())
    }
}
