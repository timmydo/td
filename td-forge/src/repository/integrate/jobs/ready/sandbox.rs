//! Only the inner process touches Git or invokes ready on submitted code.
use super::*;
use std::fs;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BUILDER: &str = "/tools/td-builder";
const REJECTED: u8 = 20;
const TOOL_CHANGED: u8 = 21;
const BUILD_FAILED: u8 = 22;
const UNAVAILABLE: u8 = 23;
/// The lent passes in a job's directory, until its checkout exists.
const PASSES: &str = "passes";

// Expose only immutable inputs from an operator's quiescent snapshot.
const CACHE: &[(&str, &str)] = &[
    ("build-cache", "/warm/build-cache"),
    ("seed-db", "/warm/seed-db"),
    ("seed-store", "/warm/seed-store"),
];

pub(super) fn mount_cache(root: &Path, mut mount: impl FnMut(&Path, &str)) -> Result<(), Failure> {
    directory(root)?;
    for &(name, dest) in CACHE {
        let mut buf = [0; 4096];
        let source = child_path(root, name, &mut buf)?;
        if !source.symlink_metadata()?.is_dir() {
            return Err(invalid().into());
        }
        mount(source, dest);
    }
    Ok(())
}

pub(super) fn vendor_present(sources: &Path) -> io::Result<bool> {
    let mut buf = [0; 4096];
    let vendor = child_path(sources, "crate-vendor", &mut buf)?;
    match fs::symlink_metadata(vendor) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(invalid()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Put the passes lent to the job in `dir` where the builder of its
/// checkout looks for them, in place of any list the branch has there.
fn lend_passes(dir: &Path) -> io::Result<()> {
    let (mut a, mut b, mut c) = ([0; 4096], [0; 4096], [0; 4096]);
    let lent = child_path(dir, PASSES, &mut a)?;
    if !lent.try_exists()? {
        return Ok(());
    }
    let repo = child_path(dir, "repo", &mut b)?;
    let place = child_path(repo, passes::LENT, &mut c)?;
    let cache = place.parent().ok_or_else(invalid)?;
    match fs::create_dir(cache) {
        // The vendor sets made it. A link would lead the list elsewhere.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && !cache.is_symlink() => (),
        other => other?,
    }
    fs::rename(lent, place)
}

fn seed_vendor_at(dest: &str) -> io::Result<bool> {
    if vendor_present(Path::new("/sources"))? {
        // A submitted path must never redirect the copy.
        fs::create_dir(dest)?;
        copy_seed(["/sources/crate-vendor"], dest)?;
        return Ok(true);
    }
    Ok(false)
}

fn seed_vendor() -> io::Result<()> {
    if seed_vendor_at("repo/.td-build-cache")? {
        writeln!(io::stderr().lock(), "td-forge: seeded private vendor sets")?;
    }
    let mut buf = [0; 4096];
    if child_path(Path::new("/sources"), pins::CRATES, &mut buf)?.try_exists()? {
        // td-feed takes a lock's crates from here before any registry.
        copy_seed(["/sources/crates"], "home/.td")?;
    }
    Ok(())
}

fn copy_seed<'a>(inputs: impl IntoIterator<Item = &'a str>, dest: &str) -> io::Result<()> {
    let status = Command::new("cp")
        .stdin(Stdio::null())
        .args(["-a", "--reflink=auto", "--"])
        .args(inputs)
        .arg(dest)
        .status()?;
    if !status.success() {
        return Err(io::Error::other("cannot copy ready cache"));
    }
    Ok(())
}

fn seed_cache() -> io::Result<Option<File>> {
    let dest = "home/.td/build-daemon/ladder-shared-v1";
    if Path::new("/warm").try_exists()? {
        fs::create_dir_all(dest)?;
        // No hard links back to the trusted snapshot. Prefer copy-on-write.
        copy_seed(CACHE.iter().map(|&(_, src)| src), dest)?;
        writeln!(io::stderr().lock(), "td-forge: seeded private build cache")?;
    } else if !Path::new(dest).try_exists()? {
        return Ok(None);
    }
    // Seeded, or in a guest the disk with the outputs of earlier checks.
    // Keep unused outputs alive between checks as each adds its own roots.
    let guard = File::create_new("home/.td/build-daemon/ladder-shared-v1.lock")?;
    guard.lock_shared()?;
    Ok(Some(guard))
}

pub(super) struct Run {
    pub verdict: &'static str,
    pub output: [u8; 32],
    pub length: u64,
    pub millis: u64,
    pub log: Vec<u8>,
    pub manifest: Vec<u8>,
}

/// Between two looks at whether a silent check is still wanted.
const LOOK: Duration = Duration::from_millis(500);

/// A check's output, cut off once `ended` says that nobody waits for it.
struct Watched<'a> {
    output: &'a mut UnixStream,
    ended: &'a mut dyn FnMut() -> bool,
    stopped: &'a mut bool,
}

impl Read for Watched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.output.read(buf);
            match &read {
                // A check at its end is reported, wanted or not.
                Ok(0) => return read,
                Err(e)
                    if !matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return read
                }
                _ => {}
            }
            if (self.ended)() {
                *self.stopped = true;
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if read.is_ok() {
                return read;
            }
        }
    }
}

pub(super) fn check(
    admission: &impl Reservations,
    config: Inputs<'_>,
    dir: &Path,
    request: &Request<'_>,
    progress: &mut dyn FnMut(&[u8]),
) -> Result<Run, Failure> {
    check_until(admission, config, dir, request, progress, &mut || false)
}

/// The same, stopped once `ended` says that the forge has ended the job.
pub(super) fn check_until(
    admission: &impl Reservations,
    config: Inputs<'_>,
    dir: &Path,
    request: &Request<'_>,
    progress: &mut dyn FnMut(&[u8]),
    ended: &mut dyn FnMut() -> bool,
) -> Result<Run, Failure> {
    // Nested test roots must be able to bind the same /etc files again.
    // Keep their source names linked outside the writable job mount.
    let mut work = [0; 4096];
    let job = child_path(dir, "job", &mut work)?;
    // A guest has mounted its data disk below it.
    fs::create_dir_all(job)?;
    let mut source = [0; 4096];
    let bundle = child_path(dir, "candidate.bundle", &mut source)?;
    if !request.compare {
        fs::rename(bundle, child_path(job, "candidate.bundle", &mut [0; 4096])?)?;
    }
    if let Some(passes) = config.passes {
        fs::copy(passes, child_path(job, PASSES, &mut [0; 4096])?)?;
    }
    let mut request_path = [0; 4096];
    let path = child_path(job, "claim", &mut request_path)?;
    File::create_new(path)?.write_all(request.line.as_bytes())?;
    // Cargo with an empty environment falls back to getpwuid.
    let mut account = [0; 4096];
    let passwd = child_path(dir, "passwd", &mut account)?;
    let meta = dir.metadata()?;
    writeln!(
        File::create_new(passwd)?,
        "builder:x:{}:{}:builder:/job/home:/bin/sh",
        meta.uid(),
        meta.gid()
    )?;
    // Local HTTPS fixtures need a name even in the offline namespace.
    let mut names = [0; 4096];
    let hosts = child_path(dir, "hosts", &mut names)?;
    File::create_new(hosts)?.write_all(b"127.0.0.1 localhost\n")?;
    // The builder writes the run's manifest to this pipe, host-sandbox's
    // standard input: the one descriptor it passes on, which no file in /job
    // stands in for.
    let (manifest_reader, manifest_writer) = io::pipe()?;
    let mut cmd = Command::new(config.builder);
    cmd.current_dir(job)
        .env_clear()
        .stdin(Stdio::from(OwnedFd::from(manifest_writer)))
        .args(["host-sandbox", "--job-cwd"]);
    crate::job_runtime::configure(&mut cmd)?;
    if request.compare {
        // Both sandboxes must start with the exact submitted bytes.
        cmd.arg("--store-item-at")
            .arg(bundle)
            .arg("/candidate.bundle");
    }
    if let Some(cache) = config.cache.filter(|_| request.prior.is_none()) {
        mount_cache(cache, |path, dest| {
            cmd.arg("--store-item-at").arg(path).arg(dest);
        })?;
    }
    cmd.arg("--store-item-at")
        .arg(passwd)
        .arg("/etc/passwd")
        .arg("--store-item-at")
        .arg(hosts)
        .arg("/etc/hosts")
        .arg("--store-item-at")
        .arg(config.builder)
        .arg(BUILDER)
        .arg("--store-item-at")
        .arg(std::env::current_exe()?)
        .arg("/tools/td-forge")
        .arg("--store-item-at")
        .arg(config.objects)
        .arg("/base")
        .arg("--store-item-at")
        .arg(config.sources)
        .arg("/sources")
        .arg("--store-item-at")
        .arg(config.tools)
        .arg("/toolchain")
        .args(["--", "/tools/td-forge", "ready-child"]);

    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_read_timeout(Some(LOOK))?;
    cmd.stdout(Stdio::from(OwnedFd::from(writer.try_clone()?)))
        .stderr(Stdio::from(OwnedFd::from(writer)));
    let start = Instant::now();
    let mut manifest = td_alloc::filled_vec(admission, record::MANIFEST + 1, 0u8)
        .map_err(|_| refs::Error::Allocation)?;
    let mut child = cmd.spawn()?;
    // Close every writer before reading to EOF. A comparison uses the
    // same read-only inputs but no descriptor into the log or manifest.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut hash = Sha256::new();
    let mut failures = failures::Failures::new();
    // The manifest is read beside the log, so a pipe the kernel sized below
    // the manifest's bound never stalls the builder; the scope's end waits
    // for the reader.
    let mut kept = Err(io::Error::other("manifest reader did not run"));
    let mut stopped = false;
    let (read, status) = std::thread::scope(|scope| {
        let manifest_thread = std::thread::Builder::new()
            .name("ready-manifest".into())
            .spawn_scoped(scope, || kept = fill(manifest_reader, &mut manifest));
        let output = Watched {
            output: &mut reader,
            ended,
            stopped: &mut stopped,
        };
        let read = capture(admission, output, &mut hash, &mut |part| {
            failures.read(part);
            progress(part);
        });
        if read.is_err() || manifest_thread.is_err() {
            let _ = child.kill();
        }
        (read, child.wait())
    });
    let status = status?;
    if stopped {
        return Err(Failure::CheckEnded(request.id));
    }
    let (mut length, mut log) = read?;
    manifest.truncate(kept?);
    let changed = status.code() == Some(i32::from(TOOL_CHANGED));
    let verdict = match status.code() {
        Some(0) => "pass",
        Some(code) if code == i32::from(REJECTED) || changed => "fail",
        _ => return Err(io::Error::other("ready sandbox or candidate setup failed").into()),
    };
    // Output like the rest: the digest, the length and the live log all
    // cover what is added here.
    let mut add = |text: &[u8]| -> Result<(), Failure> {
        progress(text);
        hash.update(text);
        length = append(admission, &mut log, length, text)?;
        Ok(())
    };
    if let Some(built) = &config.main {
        add(tool::note(built, request.against, &mut [0; 256])?)?;
    }
    if !config.notes.is_empty() {
        add(b"\n")?;
        add(config.notes)?;
    }
    if changed && request.compare {
        let result = compare_tool(
            admission,
            dir,
            &mut cmd,
            request,
            &manifest,
            comparison_time(start.elapsed()),
            ended,
        );
        let result = match result {
            Ok(status) => status,
            Err(e @ Failure::CheckEnded(_)) => return Err(e),
            Err(_) => "unavailable",
        };
        add(b"td-forge: branch td-builder (advisory): ")?;
        add(result.as_bytes())?;
        add(b"\ntd-forge: main td-builder: fail. Only the owner may waive the failed check.\n")?;
    }
    if verdict == "fail" {
        add(failures.summary(&manifest, &mut [0; failures::SUMMARY]))?;
    }
    Ok(Run {
        verdict,
        output: hash.finalize(),
        length,
        millis: start
            .elapsed()
            .as_millis()
            .try_into()
            .map_err(|_| invalid())?,
        log,
        manifest,
    })
}

/// Read `input` to its end into `buf`, refusing to fill it: its length less
/// one is the manifest's bound. The count read.
fn fill(mut input: impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut used = 0;
    loop {
        let rest = match buf.get_mut(used..) {
            Some(rest) if !rest.is_empty() => rest,
            _ => return Err(io::Error::other("ready manifest over its bound")),
        };
        match input.read(rest) {
            Ok(0) => return Ok(used),
            Ok(n) => used += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn capture(
    admission: &impl Reservations,
    input: impl Read,
    hash: &mut Sha256,
    progress: &mut dyn FnMut(&[u8]),
) -> Result<(u64, Vec<u8>), Failure> {
    let mut log = Vec::new();
    let mut offset = 0;
    let mut refused = false;
    let length = drain(input, hash, |part| {
        progress(part);
        let count = part.len().min(record::LOG - log.len());
        let (prefix, mut rest) = part.split_at_checked(count).ok_or_else(invalid)?;
        td_alloc::extend_from_slice_in(admission, &mut log, prefix).map_err(|_| {
            refused = true;
            io::Error::from(io::ErrorKind::OutOfMemory)
        })?;
        while !rest.is_empty() {
            let n = rest.len().min(record::LOG - offset);
            let (chunk, next) = rest.split_at_checked(n).ok_or_else(invalid)?;
            log.get_mut(offset..offset + n)
                .ok_or_else(invalid)?
                .copy_from_slice(chunk);
            offset = (offset + n) % record::LOG;
            rest = next;
        }
        Ok(())
    });
    if refused {
        return Err(refs::Error::Allocation.into());
    }
    let length = length?;
    log.rotate_left(offset);
    Ok((length, log))
}

/// Add `text` to a captured output of `length` bytes, of which `log` is the
/// end. The new length.
fn append(
    admission: &impl Reservations,
    log: &mut Vec<u8>,
    length: u64,
    text: &[u8],
) -> Result<u64, Failure> {
    let start = text.len().saturating_sub(record::LOG);
    let kept = text.get(start..).ok_or_else(invalid)?;
    let excess = (log.len() + kept.len()).saturating_sub(record::LOG);
    log.drain(..excess.min(log.len()));
    td_alloc::extend_from_slice_in(admission, log, kept).map_err(|_| refs::Error::Allocation)?;
    Ok(length.checked_add(text.len() as u64).ok_or_else(invalid)?)
}

fn git(args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir("repo")
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(Stdio::null());
    cmd
}

fn run_git(args: &[&str]) -> io::Result<()> {
    if !git(args).status()?.success() {
        return Err(invalid());
    }
    Ok(())
}

fn verify(expr: &str, expected: &str) -> io::Result<()> {
    let mut child = git(&["rev-parse", "--verify", expr])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut buf = [0; 65];
    let output = buf.get_mut(..expected.len() + 1).ok_or_else(invalid)?;
    let result = (|| {
        let mut input = child.stdout.take().ok_or_else(invalid)?;
        input.read_exact(output)?;
        crate::require_eof(input)
    })();
    if !child.wait()?.success()
        || result.is_err()
        || output.strip_suffix(b"\n") != Some(expected.as_bytes())
    {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) fn child(advisory: bool) -> Result<std::process::ExitCode, Failure> {
    if std::env::var("TD_HOST_SANDBOX").as_deref() != Ok("1")
        || std::env::var("HOME").as_deref() != Ok("/job/home")
        || std::env::current_dir()? != Path::new("/job")
        || std::env::current_exe()? != Path::new("/tools/td-forge")
    {
        return Err(Failure::Usage);
    }
    let mut claim = File::open("claim")?;
    let mut buf = [0; pull::HEADER];
    let data = buf
        .get_mut(..usize::try_from(claim.metadata()?.len()).map_err(|_| invalid())?)
        .ok_or_else(invalid)?;
    claim.read_exact(data)?;
    let job = Request::parse(std::str::from_utf8(data).map_err(|_| invalid())?)?;
    drop(claim);
    fs::remove_file("claim")?;
    fs::create_dir_all("home/.td")?;
    std::os::unix::fs::symlink("/sources", "home/.td/sources")?;
    fs::create_dir("repo")?;
    let mut object = [0; 48];
    let object = format_into(
        &mut object,
        format_args!("--object-format={}", job.format.name()),
    )
    .map_err(|_| invalid())?;
    run_git(&["init", "-q", "--template=", object, "-b", "main"])?;
    fs::write("repo/.git/objects/info/alternates", b"/base\n")?;
    run_git(&["update-ref", MAIN, job.against])?;
    let bundle = if job.compare {
        "/candidate.bundle"
    } else {
        "../candidate.bundle"
    };
    run_git(&["bundle", "verify", bundle])?;
    // Fetch may skip the entire pack if a mirror already knows the tip.
    run_git(&["bundle", "unbundle", bundle])?;
    if !job.compare {
        fs::remove_file("candidate.bundle")?;
    }
    run_git(&["merge-base", "--is-ancestor", job.against, job.result])?;
    run_git(&["checkout", "--detach", job.result])?;
    verify("HEAD", job.result)?;
    verify("HEAD^{tree}", job.tree)?;
    if advisory {
        if !job.compare {
            return Err(invalid().into());
        }
        seed_vendor()?;
        return Ok(branch_tool()?);
    }
    let _cache_reader = if job.prior.is_none() {
        seed_vendor()?;
        lend_passes(Path::new("."))?;
        seed_cache()?
    } else {
        None
    };
    if job.prior.is_none() && Path::new("repo/.cargo/config.toml").try_exists()? {
        fs::create_dir("repo/target")?;
        fs::create_dir("repo/target/release")?;
        std::os::unix::fs::symlink(BUILDER, "repo/target/release/td-builder")?;
    }
    // Standard input is the manifest pipe; only ready gets a copy of it.
    let manifest = std::io::stdin().as_fd().try_clone_to_owned()?;
    let mut limit = [0; 20];
    let limit =
        format_into(&mut limit, format_args!("{}", record::MANIFEST)).map_err(|_| invalid())?;
    let mut cmd = Command::new(BUILDER);
    cmd.env("RUSTC", "/toolchain/bin/rustc")
        .env("TD_CHECK_FORGE_LIVE_LOG", "1")
        .env("TD_CHECK_FORGE", "1")
        // A builder from before the name writes 64 KiB at most.
        .env("TD_CHECK_FORGE_MANIFEST_BYTES", limit)
        .stdin(Stdio::from(manifest));
    cmd.current_dir("repo")
        .args(["ready", "--forge", "--base", job.against]);
    if job.prior.is_some() {
        cmd.arg("--record-only");
    }
    if job.clean() {
        cmd.arg("--all");
    }
    match cmd.status()?.code() {
        Some(0) => Ok(std::process::ExitCode::SUCCESS),
        Some(1) => {
            if job.prior.is_none() && !job.clean() {
                let size = job.line.len();
                match compare_before(Duration::from_secs(30), move || {
                    report_changes(&comparison_job(&buf, size)?)
                }) {
                    Ok(true) => return Ok(std::process::ExitCode::from(TOOL_CHANGED)),
                    Ok(false) => (),
                    Err(e) => {
                        let _ = writeln!(
                            io::stderr().lock(),
                            "td-forge: cannot list check tool changes: {e}"
                        );
                    }
                }
            }
            Ok(std::process::ExitCode::from(REJECTED))
        }
        _ => Err(io::Error::other("ready execution failed").into()),
    }
}

fn comparison_job(buf: &[u8], size: usize) -> io::Result<Request<'_>> {
    let line = std::str::from_utf8(buf.get(..size).ok_or_else(invalid)?).map_err(|_| invalid())?;
    Request::parse(line).map_err(|_| invalid())
}

// Bound Git separately so a late failure still names changed inputs.
fn compare_before<T: Send + 'static>(
    left: Duration,
    run: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "listing check tool changes timed out",
        )
    };
    if left.is_zero() {
        return Err(timed_out());
    }
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new().spawn(move || {
        let _ = send.send(run());
    })?;
    match receive.recv_timeout(left) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(timed_out()),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(invalid()),
    }
}

fn report_changes(job: &Request<'_>) -> io::Result<bool> {
    let changed = |mode: &str| {
        git(&[
            "diff",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            mode,
            job.against,
            job.result,
            "--",
        ])
        .args(crate::builder_inputs::roots())
        .arg(".cargo/config.toml")
        .status()
    };
    match changed("--quiet")?.code() {
        Some(0) => return Ok(false),
        Some(1) => (),
        _ => return Err(invalid()),
    }
    writeln!(
        io::stderr().lock(),
        "td-forge: main td-builder failed; this branch changes the check tool in:"
    )?;
    if !changed("--name-only")?.success() {
        return Err(invalid());
    }
    Ok(true)
}

/// An advisory run occupies a full check slot. Reserve half an hour of
/// the VM limit for boot, preparation, reclamation and reporting.
fn comparison_time(elapsed: Duration) -> Duration {
    kvm::limit(false)
        .saturating_sub(Duration::from_secs(30 * 60))
        .saturating_sub(elapsed)
        .min(Duration::from_secs(20 * 60))
}

/// Only Cargo steps are eligible for a single branch's second run.
/// A different failure, or a manifest with gaps, cannot be compared.
fn write_failed(
    admission: &impl Reservations,
    manifest: &[u8],
    mut out: impl Write,
) -> Result<bool, Failure> {
    if manifest::omitted(manifest) != 0 {
        return Ok(false);
    }
    let failed = manifest::failed(admission, manifest)?;
    if failed.is_empty() || failed.iter().any(|step| step.kind != "cargo") {
        return Ok(false);
    }
    for step in failed {
        writeln!(out, "{}", step.name)?;
    }
    Ok(true)
}

/// A second invocation of host-sandbox with no writable path in common
/// with the main run. Only the status comes back.
fn compare_tool(
    admission: &impl Reservations,
    dir: &Path,
    cmd: &mut Command,
    request: &Request<'_>,
    manifest: &[u8],
    left: Duration,
    ended: &mut dyn FnMut() -> bool,
) -> Result<&'static str, Failure> {
    if left.is_zero() {
        return Ok("no time left");
    }
    let started = Instant::now();
    let work = td_fs::TempDir::new_in(dir, "advisory")?;
    let file = |name| File::create_new(child_path(work.path(), name, &mut [0; 4096])?);
    if !write_failed(admission, manifest, file("failed")?)? {
        return Ok("unavailable (no complete list of failed Cargo steps)");
    }
    file("claim")?.write_all(request.line.as_bytes())?;
    let Some(left) = left.checked_sub(started.elapsed()) else {
        return Ok("no time left");
    };
    let mut child = cmd.current_dir(work.path()).arg("--advisory").spawn()?;
    let result = wait_comparison(&mut child, left, ended);
    work.cleanup()?;
    result?.ok_or(Failure::CheckEnded(request.id))
}

fn wait_comparison(
    child: &mut std::process::Child,
    left: Duration,
    ended: &mut dyn FnMut() -> bool,
) -> io::Result<Option<&'static str>> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(Some(match status.code() {
                    Some(0) => "pass",
                    Some(code) if code == i32::from(REJECTED) => "fail",
                    Some(code) if code == i32::from(BUILD_FAILED) => "build failed",
                    Some(code) if code == i32::from(UNAVAILABLE) => "unavailable",
                    _ => "abnormal exit",
                }))
            }
            Ok(None) if started.elapsed() < left && !ended() => {
                std::thread::sleep(LOOK.min(left.saturating_sub(started.elapsed())));
            }
            other => {
                // host-sandbox's PID namespace dies with its supervisor.
                let _ = child.kill();
                child.wait()?;
                other?;
                return Ok((started.elapsed() >= left).then_some("timed out"));
            }
        }
    }
}

/// This helper is inside the same offline confinement as ready, with
/// its own checkout and home. It never invokes an unrestricted ready.
fn branch_tool() -> io::Result<std::process::ExitCode> {
    let command = |bin| {
        let mut cmd = Command::new(bin);
        cmd.current_dir("repo")
            .env("RUSTC", "/toolchain/bin/rustc")
            .stdin(Stdio::null());
        cmd
    };
    let built = command("/toolchain/bin/cargo")
        .args([
            "build",
            "--quiet",
            "--release",
            "--frozen",
            "--manifest-path",
            "builder/Cargo.toml",
            "--package",
            "td-builder",
            "--target-dir",
            "target",
        ])
        .status()?;
    match built.code() {
        Some(0) => (),
        Some(_) => return Ok(std::process::ExitCode::from(BUILD_FAILED)),
        None => return Err(invalid()),
    }
    let status = command("/job/repo/target/release/td-builder")
        .args(["gate-crates", "recheck"])
        .env("TD_CHECK_FORGE", "1")
        .env("TD_CHECK_FULL", "1")
        .status()?;
    match status.code() {
        Some(0) => Ok(std::process::ExitCode::SUCCESS),
        Some(1) => Ok(std::process::ExitCode::from(REJECTED)),
        Some(2) => Ok(std::process::ExitCode::from(UNAVAILABLE)),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_advisory_check_leaves_time_for_the_report() {
        assert_eq!(
            comparison_time(Duration::ZERO),
            Duration::from_secs(20 * 60)
        );
        assert_eq!(
            comparison_time(Duration::from_secs(3 * 3600 + 25 * 60)),
            Duration::from_secs(300)
        );
        assert_eq!(comparison_time(kvm::limit(false)), Duration::ZERO);
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let result = compare_before(Duration::from_millis(20), move || {
            let _ = receive.recv_timeout(Duration::from_secs(2));
            Ok(())
        });
        let _ = send.send(());
        assert!(matches!(result,Err(e) if e.kind()==io::ErrorKind::TimedOut));
    }

    #[test]
    fn only_complete_cargo_failures_are_compared() {
        let list = |manifest: &str| {
            let mut out = Vec::new();
            let admission = td_alloc::Alloc::UNLIMITED;
            let selected = write_failed(&admission, manifest.as_bytes(), &mut out);
            selected.ok().filter(|yes| *yes).map(|_| out)
        };
        let step = "cargo\tcargo test a\tfail\t-\t3\t-\tthis\n";
        assert_eq!(
            list(&format!("{step}{step}end 2 0\n")),
            Some(b"cargo test a\n".to_vec())
        );
        assert_eq!(list(""), None);
        assert_eq!(list(&format!("{step}end 1 1\n")), None);
        assert_eq!(list("preflight\tcargo-test\tfail\t-\t1\t-\tthis\n"), None);
        assert_eq!(
            list(&format!("{step}gate\tcheck\tfail\t-\t1\t-\tthis\n")),
            None
        );
    }

    #[test]
    fn a_silent_comparison_is_reaped_at_its_deadline() -> io::Result<()> {
        let mut child = Command::new("sleep").arg("60").spawn()?;
        let end = wait_comparison(&mut child, Duration::from_millis(10), &mut || false);
        assert!(matches!(end, Ok(Some("timed out"))));
        assert!(child.try_wait()?.is_some_and(|s| !s.success()));
        Ok(())
    }

    #[test]
    fn validate_optional_vendor_snapshot() -> io::Result<()> {
        let root = td_fs::TempDir::new("forge-vendor")?;
        let vendor = root.join("crate-vendor");
        assert!(!vendor_present(root.path())?);
        fs::write(&vendor, b"")?;
        assert!(vendor_present(root.path()).is_err());
        fs::remove_file(&vendor)?;
        std::os::unix::fs::symlink(".", &vendor)?;
        assert!(vendor_present(root.path()).is_err());
        fs::remove_file(&vendor)?;
        fs::create_dir(&vendor)?;
        assert!(vendor_present(root.path())?);
        Ok(())
    }

    #[test]
    fn the_lent_passes_reach_the_checkout_and_its_answers_come_back() -> io::Result<()> {
        let alloc = td_alloc::Alloc::UNLIMITED;
        let dir = td_fs::TempDir::new("forge-lent")?;
        let repo = dir.join("repo");
        fs::create_dir(&repo)?;
        lend_passes(dir.path())?;
        assert!(!repo.join(".td-build-cache").exists());
        assert!(passes::read_answers(&alloc, dir.path()).is_empty());
        for text in ["first", "second"] {
            fs::write(dir.join(PASSES), text)?;
            lend_passes(dir.path())?;
            assert_eq!(fs::read_to_string(repo.join(passes::LENT))?, text);
            assert!(!dir.join(PASSES).exists());
        }
        let answers = repo.join(passes::ANSWERS);
        fs::write(&answers, "pass x\n")?;
        assert_eq!(passes::read_answers(&alloc, dir.path()), b"pass x\n");
        fs::write(&answers, vec![b'x'; passes::ANSWERS_LIMIT + 1])?;
        assert!(passes::read_answers(&alloc, dir.path()).is_empty());
        fs::remove_file(&answers)?;
        std::os::unix::fs::symlink("forge-passes", &answers)?;
        assert!(passes::read_answers(&alloc, dir.path()).is_empty());
        // A branch that has a link there gets no list, and no check.
        fs::remove_dir_all(repo.join(".td-build-cache"))?;
        std::os::unix::fs::symlink("elsewhere", repo.join(".td-build-cache"))?;
        fs::write(dir.join(PASSES), "third")?;
        assert!(lend_passes(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn reject_partial_and_redirected_cache() -> io::Result<()> {
        let root = td_fs::TempDir::new("forge-cache")?;
        let check = || mount_cache(root.path(), |_, _| {});
        for name in ["build-cache", "seed-db", "seed-store"] {
            assert!(check().is_err());
            fs::create_dir(root.join(name))?;
        }
        assert!(check().is_ok());
        fs::remove_dir(root.join("seed-store"))?;
        std::os::unix::fs::symlink("seed-db", root.join("seed-store"))?;
        assert!(check().is_err());
        Ok(())
    }

    #[test]
    fn an_added_end_keeps_the_log_the_last_of_the_output() {
        let alloc = td_alloc::Alloc::UNLIMITED;
        for len in [0, 5, record::LOG - 3, record::LOG] {
            let mut all: Vec<_> = (0..len).map(|n| (n % 251) as u8).collect();
            let mut log = all.clone();
            let length = append(&alloc, &mut log, 1000 + len as u64, b"what failed");
            all.extend_from_slice(b"what failed");
            assert!(length.is_ok_and(|n| n == 1000 + all.len() as u64));
            let start = all.len().saturating_sub(record::LOG);
            assert_eq!(Some(log.as_slice()), all.get(start..));
            let long: Vec<_> = (0..record::LOG + 7).map(|n| (n % 251) as u8).collect();
            assert!(append(&alloc, &mut log, 0, &long).is_ok_and(|n| n == long.len() as u64));
            assert_eq!(Some(log.as_slice()), long.get(7..));
        }
    }

    #[test]
    fn capture_hashes_every_byte_and_keeps_the_end() {
        let alloc = td_alloc::Alloc::UNLIMITED;
        for len in [
            0,
            1,
            record::LOG - 1,
            record::LOG,
            record::LOG + 1,
            record::LOG * 3 + 53,
        ] {
            let data: Vec<_> = (0..len).map(|n| (n % 251) as u8).collect();
            let mut hash = Sha256::new();
            let mut live = Vec::new();
            let result = capture(&alloc, data.as_slice(), &mut hash, &mut |bytes| {
                live.extend_from_slice(bytes)
            });
            assert_eq!(live, data);
            assert!(result.is_ok_and(|(size, log)| size == len as u64
                && Some(log.as_slice()) == data.get(len.saturating_sub(record::LOG)..)));
            assert_eq!(hash.finalize(), Sha256::digest(&data));
        }
    }

    #[test]
    fn output_is_cut_off_once_the_job_has_ended() -> io::Result<()> {
        // Silent or not, a check that runs is stopped.
        for chatty in [false, true] {
            let (mut reader, mut writer) = UnixStream::pair()?;
            reader.set_read_timeout(Some(Duration::from_millis(1)))?;
            if chatty {
                writer.write_all(b"output")?;
            }
            let (mut asked, mut stopped) = (0, false);
            let result = Watched {
                output: &mut reader,
                ended: &mut || {
                    asked += 1;
                    asked == 3
                },
                stopped: &mut stopped,
            }
            .read_to_end(&mut Vec::new());
            assert!(result.is_err() && stopped);
            assert_eq!(asked, 3);
        }
        // One that is over is reported.
        let (mut reader, writer) = UnixStream::pair()?;
        drop(writer);
        let mut stopped = false;
        let read = Watched {
            output: &mut reader,
            ended: &mut || true,
            stopped: &mut stopped,
        }
        .read(&mut [0; 8])?;
        assert!(read == 0 && !stopped);
        Ok(())
    }
}
