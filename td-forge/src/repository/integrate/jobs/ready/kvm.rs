//! One local td VM per attempt. The host never mounts the used guest disk.
use super::*;
use std::fs;
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

const RESULT: u64 = 512 * 1024;
const COMMIT: &[u8] = b"td-forge guest 1\n";
const MONITOR: &str = "td-vmm";
const KERNEL: &str = "bzImage";
const GUEST: &str = "/tools/td-forge";
const TIMEOUT: Duration = Duration::from_secs(7200);

pub(super) fn input_dir(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    directory(path)?;
    Ok(())
}

pub(in crate::repository::integrate::jobs) fn validate(dir: &Path) -> Result<(), Failure> {
    input_dir(dir)?;
    let mut buf = [0; 4096];
    managed::executable(child_path(dir, MONITOR, &mut buf)?)?;
    td_fs::open_real_file(child_path(dir, KERNEL, &mut buf)?, "guest kernel")?;
    for name in ["bin", "lib", "td/store"] {
        input_dir(child_path(dir, name, &mut buf)?)?;
    }
    managed::executable(Path::new("/bin/mkfs.btrfs"))?;
    managed::executable(Path::new("/bin/cp"))?;
    File::options().read(true).write(true).open("/dev/kvm")?;
    Ok(())
}

fn success(cmd: &mut Command, what: &'static str) -> io::Result<()> {
    if !cmd
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()?
        .success()
    {
        return Err(io::Error::other(what));
    }
    Ok(())
}

fn stage(
    config: &Config,
    job: &Request<'_>,
    dir: &Path,
    kit: &Path,
    root: &Path,
) -> Result<(), Failure> {
    let mut buf = [0; 4096];
    fs::create_dir(root)?;
    for name in [
        "td", "tools", "work", "dev", "sys", "proc", "tmp", "etc", "run",
    ] {
        fs::create_dir(child_path(root, name, &mut buf)?)?;
    }
    // Stage0 selects td's native linker and sysroot by the guest OS.
    File::create_new(child_path(root, "etc/os-release", &mut buf)?)?.write_all(b"ID=td\n")?;
    // Never copy a service home, credentials, reports or a Git configuration.
    let copy = |source: &Path, name: &str| -> io::Result<()> {
        let mut dest = [0; 4096];
        input_dir(source)?;
        success(
            Command::new("/bin/cp")
                .args(["-R", "-P", "--reflink=auto", "--"])
                .arg(source)
                .arg(child_path(root, name, &mut dest)?),
            "staging guest inputs",
        )
    };
    for name in ["bin", "lib", "td/store"] {
        copy(child_path(kit, name, &mut buf)?, name)?;
    }
    std::os::unix::fs::symlink("/lib", child_path(root, "lib64", &mut buf)?)?;
    let inputs = config.inputs();
    copy(inputs.tools, "toolchain")?;
    copy(inputs.objects, "objects")?;
    copy(inputs.sources, "sources")?;
    fs::copy(
        std::env::current_exe()?,
        child_path(root, "tools/td-forge", &mut buf)?,
    )?;
    fs::copy(
        inputs.builder,
        child_path(root, "tools/td-builder", &mut buf)?,
    )?;
    fs::rename(
        child_path(dir, "candidate.bundle", &mut [0; 4096])?,
        child_path(root, "work/candidate.bundle", &mut buf)?,
    )?;
    File::create_new(child_path(root, "request", &mut buf)?)?.write_all(job.line.as_bytes())?;
    Ok(())
}

fn wait(child: &mut std::process::Child, limit: Duration) -> io::Result<()> {
    let start = Instant::now();
    while start.elapsed() < limit {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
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
    Err(io::Error::other("ready VM deadline exceeded"))
}

fn read_result(admission: &impl Reservations, mut file: File) -> Result<Vec<u8>, Failure> {
    file.seek(SeekFrom::Start(RESULT - 512))?;
    let mut mark = [0; COMMIT.len()];
    file.read_exact(&mut mark)?;
    if mark != COMMIT {
        return Err(io::Error::other("missing ready VM completion").into());
    }
    file.rewind()?;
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
) -> Result<Vec<u8>, Failure> {
    let mut root_buf = [0; 4096];
    let root = child_path(dir, "root", &mut root_buf)?;
    stage(config, job, dir, kit, root)?;
    File::create_new(child_path(dir, "system.raw", &mut [0; 4096])?)?.set_len(64 << 30)?;
    success(
        Command::new("/bin/mkfs.btrfs")
            .current_dir(dir)
            .args(["-q", "-r", "root", "system.raw"]),
        "formatting private ready disk",
    )?;
    let mut name = [0; 4096];
    let path = child_path(dir, "report.raw", &mut name)?;
    File::create_new(path)?.set_len(RESULT)?;
    // A zero-padded empty initramfs leaves direct root mounting to Linux.
    File::create_new(child_path(dir, "empty.cpio", &mut [0; 4096])?)?.set_len(512)?;
    const CMDLINE:&str = "console=ttyS0 panic=-1 root=/dev/vda rootfstype=btrfs rw rootwait init=/tools/td-forge -- ready-vm-init";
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
        .args(["--disk-rw", "system.raw", "--install-target", "report.raw"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    wait(&mut vm, TIMEOUT)?;
    read_result(admission, File::open(path)?)
}

pub(crate) fn init() -> Result<ExitCode, Failure> {
    if std::process::id() != 1
        || Path::new("/proc/self").try_exists()?
        || !Path::new("/request").is_file()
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
    let mut output = File::options().write(true).open("/dev/vdb")?;
    let status = Command::new(GUEST)
        .arg("ready-vm-guest")
        .env_clear()
        .env("PATH", "/bin")
        .uid(meta.uid())
        .gid(meta.gid())
        .stdin(Stdio::null())
        .stdout(Stdio::from(output.try_clone()?))
        .status()?;
    if !status.success() {
        return Err(invalid().into());
    }
    output.sync_all()?;
    output.seek(SeekFrom::Start(RESULT - 512))?;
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

pub(crate) fn guest() -> Result<ExitCode, Failure> {
    if std::env::current_exe()? != Path::new(GUEST) {
        return Err(Failure::Usage);
    }
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut buf = [0; pull::HEADER];
    let mut file = File::open("/request")?;
    let line = buf
        .get_mut(..file.metadata()?.len() as usize)
        .ok_or_else(invalid)?;
    file.read_exact(line)?;
    let job = Request::parse(std::str::from_utf8(line).map_err(|_| invalid())?)?;
    let inputs = Inputs {
        builder: Path::new("/tools/td-builder"),
        objects: Path::new("/objects"),
        sources: Path::new("/sources"),
        tools: Path::new("/toolchain"),
        cache: None,
    };
    let builder = hash(inputs.builder)?;
    let bundle = hash(Path::new("/work/candidate.bundle"))?;
    let run = sandbox::check(&admission, inputs, Path::new("/work"), &job)?;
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
    fn staging_and_enrollment_require_real_input_directories() -> io::Result<()> {
        let dir = td_fs::TempDir::new("guest-input")?;
        let link = dir.join("alias");
        std::os::unix::fs::symlink(".", &link)?;
        input_dir(dir.path())?;
        assert!(input_dir(&link).is_err());
        Ok(())
    }

    #[test]
    fn only_a_complete_bounded_guest_reply_survives() -> io::Result<()> {
        let dir = td_fs::TempDir::new("ready-guest")?;
        let path = dir.path().join("report");
        let mut file = File::create_new(&path)?;
        let admission = td_alloc::Alloc::UNLIMITED;
        let read = || read_result(&admission, File::open(&path)?);
        file.set_len(RESULT)?;
        assert!(read().is_err());
        transfer::send(&mut file, b"report")?;
        file.write_all(&Sha256::digest(b"report"))?;
        assert!(read().is_err());
        file.seek(SeekFrom::Start(RESULT - 512))?;
        file.write_all(COMMIT)?;
        assert!(read().is_ok_and(|data| data == b"report"));
        file.seek(SeekFrom::Start(4))?;
        file.write_all(b"x")?;
        assert!(read().is_err());
        file.rewind()?;
        file.write_all(&u32::MAX.to_be_bytes())?;
        assert!(read().is_err());
        Ok(())
    }
}
