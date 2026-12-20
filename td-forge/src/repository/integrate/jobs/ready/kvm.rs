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
const MONITOR: &str = "td-vmm";
const KERNEL: &str = "bzImage";
const GUEST: &str = "/tools/td-forge";
const SYSTEM: u64 = 64 << 30;
const INPUT: u64 = 64 << 30;
const FULL_TIMEOUT: Duration = Duration::from_secs(4 * 3600);
const RECORD_TIMEOUT: Duration = Duration::from_secs(2 * 3600);
const INTERVAL: Duration = Duration::from_millis(50);
const LOG_LIMIT: usize = 64 << 20;
const TRUNCATED: &[u8] = b"\ntd-forge: guest sandbox output truncated\n";
const PORT: &str = "build.sock";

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

pub(in crate::repository::integrate::jobs) fn validate(dir: &Path) -> Result<(), Failure> {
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
fn lease(dir: &Path) -> io::Result<File> {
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

fn format_disk(dir: &Path, root: &Path, disk: &Path, len: u64) -> io::Result<()> {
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
    h.update(b"td-forge ready image 1\n");
    h.update(&config.suite);
    h.update(&hash(&std::env::current_exe()?)?);
    let inputs = config.inputs();
    h.update(&hash(inputs.builder)?);
    let mut buf = [0; 4096];
    for name in ["bin", "lib", "td/store"] {
        h.update(&version(
            &child_path(kit, name, &mut buf)?.symlink_metadata()?,
        ));
    }
    for path in [inputs.tools, inputs.sources] {
        h.update(&version(&path.symlink_metadata()?));
    }
    let owner = Path::new(&config.scratch).metadata()?;
    h.update(&owner.uid().to_le_bytes());
    h.update(&owner.gid().to_le_bytes());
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
    let inputs = config.inputs();
    copy(dir, inputs.tools, root, "toolchain")?;
    copy(dir, inputs.sources, root, "sources")?;
    fs::copy(
        std::env::current_exe()?,
        child_path(root, "tools/td-forge", &mut buf)?,
    )?;
    fs::copy(
        inputs.builder,
        child_path(root, "tools/td-builder", &mut buf)?,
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
    host(
        Command::new("/bin/cp")
            .args(["--reflink=always", "--"])
            .arg(child_path(image, "system.raw", &mut [0; 4096])?)
            .arg(clone),
        "cloning guest image (requires reflink)",
        dir,
    )?;
    fs::set_permissions(clone, fs::Permissions::from_mode(0o600))?;
    Ok(hit)
}

fn stage(config: &Config, job: &Request<'_>, dir: &Path, disk: &Path) -> Result<(), Failure> {
    let mut buf = [0; 4096];
    let root = child_path(dir, "job", &mut buf)?;
    fs::create_dir(root)?;
    copy(dir, config.inputs().objects, root, "objects")?;
    fs::rename(
        child_path(dir, "candidate.bundle", &mut [0; 4096])?,
        child_path(root, "candidate.bundle", &mut [0; 4096])?,
    )?;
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

fn wait(
    child: &mut std::process::Child,
    mut serial: UnixStream,
    socket: Option<&Path>,
    limit: Duration,
    progress: &mut dyn FnMut(&[u8]),
) -> io::Result<(u64, Sha256)> {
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
    }
    drop(serial);
    // EOF alone says nothing about monitor success.
    while start.elapsed() < limit {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok((received, digest)),
            Ok(Some(_)) => return Err(io::Error::other("ready VM failed")),
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
    }
    let _ = child.kill();
    child.wait()?;
    progress(b"\n[td-forge: ready VM deadline exceeded]\n");
    Err(io::Error::other("ready VM deadline exceeded"))
}

fn read_result(admission: &impl Reservations, mut file: File) -> Result<Vec<u8>, Failure> {
    if file.metadata()?.len() != INPUT + RESULT {
        return Err(invalid().into());
    }
    file.seek(SeekFrom::Start(INPUT + RESULT - 512))?;
    let mut mark = [0; COMMIT.len()];
    file.read_exact(&mut mark)?;
    if mark != COMMIT {
        return Err(io::Error::other("missing ready VM completion").into());
    }
    file.seek(SeekFrom::Start(INPUT))?;
    let data = transfer::receive(admission, &mut file)?;
    let mut digest = [0; 32];
    file.read_exact(&mut digest)?;
    if digest != Sha256::digest(&data) {
        return Err(invalid().into());
    }
    Ok(data)
}

pub(super) fn check(
    admission: &impl Reservations,
    config: &Config,
    dir: &Path,
    job: &Request<'_>,
    kit: &Path,
    progress: &mut dyn FnMut(&[u8]),
) -> Result<Vec<u8>, Failure> {
    let started = Instant::now();
    let hit = prepare(config, dir, kit)?;
    let image = started.elapsed();
    let mut name = [0; 4096];
    let path = child_path(dir, "job.raw", &mut name)?;
    stage(config, job, dir, path)?;
    // A zero-padded empty initramfs leaves direct root mounting to Linux.
    File::create_new(child_path(dir, "empty.cpio", &mut [0; 4096])?)?.set_len(512)?;
    const CMDLINE: &str = "console=ttyS0 panic=-1 hostname=td-ready root=/dev/vda rootfstype=btrfs rw rootwait init=/tools/td-forge -- ready-vm-init";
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
        .args([
            "empty.cpio",
            CMDLINE,
            "--acpi",
            "--cpus",
            "4",
            "--memory-mib",
            "8192",
        ])
        .args(["--disk-rw", "system.raw", "--install-target", "job.raw"])
        .args(["--endpoint-dir", "."])
        .arg(format_into(&mut [0; 32], format_args!("{}", id.dev())).map_err(|_| invalid())?)
        .arg(format_into(&mut [0; 32], format_args!("{}", id.ino())).map_err(|_| invalid())?)
        .args(["--vm-port", PORT])
        .stdin(lease(dir)?)
        .stdout(output)
        .spawn()?;
    let timeout = if job.prior.is_some() {
        RECORD_TIMEOUT
    } else {
        FULL_TIMEOUT
    };
    let log = wait(&mut vm, serial, Some(Path::new(socket)), timeout, progress)?;
    let elapsed = boot.elapsed();
    let reply = read_result(admission, File::open(path)?)?;
    let report = Record::parse(&reply)?;
    finish_log(log, report.length, report.log, report.output, progress);
    let _ = writeln!(
        io::stderr().lock(),
        "td-forge: guest image={} image_ms={} input_ms={} vm_ms={} sandbox_ms={}",
        if hit { "reuse" } else { "built" },
        image.as_millis(),
        boot.duration_since(started)
            .saturating_sub(image)
            .as_millis(),
        elapsed.as_millis(),
        report.millis,
    );
    Ok(reply)
}

fn open_port() -> Option<File> {
    // Two virtio disks and one console. Linux numbers the console by
    // device index, so check port zero on each possible device.
    for device in 0..3 {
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
    output.write_all(COMMIT)?;
    output.sync_all()?;
    success(&mut Command::new("/bin/poweroff"), "guest poweroff failed")?;
    Ok(ExitCode::FAILURE)
}

fn hash(path: &Path) -> io::Result<[u8; 32]> {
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
    let inputs = Inputs {
        builder: Path::new("/tools/td-builder"),
        objects: Path::new("/input/objects"),
        sources: Path::new("/sources"),
        tools: Path::new("/toolchain"),
        cache: None,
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
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let result = wait(&mut child, serial, None, INTERVAL, &mut |data| {
            log.extend_from_slice(data)
        });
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
            &mut |_| {}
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
        let result = wait(&mut child, serial, None, INTERVAL, &mut |_| {});
        assert!(result.is_err_and(|e| e.to_string().contains("deadline exceeded")));
        assert!(child.try_wait()?.is_some_and(|s| !s.success()));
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
        assert!(!drain_port(&mut rx, &mut [0; 4], &mut |bytes| output
            .extend_from_slice(bytes)));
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
        assert!(read().is_err());
        file.seek(SeekFrom::Start(INPUT + RESULT - 512))?;
        file.write_all(COMMIT)?;
        assert!(read().is_ok_and(|data| data == b"report"));
        file.seek(SeekFrom::Start(INPUT + 4))?;
        file.write_all(b"x")?;
        assert!(read().is_err());
        file.seek(SeekFrom::Start(INPUT))?;
        file.write_all(&u32::MAX.to_be_bytes())?;
        assert!(read().is_err());
        Ok(())
    }
}
