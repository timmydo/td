//! Build the declared native test platform, then run only its opted-in cases.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_engine::allocation::{self, Alloc};

type Result<T> = std::result::Result<T, String>;
const LINE_LIMIT: u64 = 64 * 1024;
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

pub(crate) const NATIVE_UEFI: &str = "native-boot-uefi";
pub(crate) const NATIVE_HOTPLUG: &str = "native-boot-audio-hotplug";
pub(crate) const NATIVE_REMOTE: &str = "native-remote-desktop";
pub(crate) const NATIVE_SYSTEM: &str = "native-boot-system";
pub(crate) const NATIVE_AUDIO: &str = "native-boot-audio";
pub(crate) const NATIVE_DMABUF: &str = "native-boot-dmabuf";
pub(crate) const NATIVE_REVIEWER: &str = "native-boot-reviewer";
pub(crate) const NATIVE_INSTALL_SYSTEM: &str = "native-install-system";
pub(crate) const NATIVE_LIVE: &str = "native-boot-live";
pub(crate) const NATIVE_MEDIA: &str = "native-boot-media";
pub(crate) const NATIVE_INSTALL: &str = "native-install";
pub(crate) const NATIVE_INSTALL_ENCRYPTED: &str = "native-install-encrypted";
pub(crate) const NATIVE_BOOT_ENCRYPTED: &str = "native-boot-encrypted";
pub(crate) const NATIVE_SERVER: &str = "native-boot-server";
pub(crate) const NATIVE_FORGE: &str = "native-boot-forge";
pub(crate) const NATIVE_DEVBOX: &str = "native-boot-devbox";
pub(crate) const NATIVE_MAIL: &str = "native-boot-mail";
pub(crate) const NATIVE_ADMIN: &str = "native-admin-update";
pub(crate) const NATIVE_ROLLBACK: &str = "native-deploy-rollback";
pub(crate) const NATIVE_RAW_MEDIA: &str = "native-raw-media";
pub(crate) const NATIVE_BESIDE_RAID: &str = "native-install-beside-raid";
pub(crate) const NATIVE_LOGIN: &str = "native-login-system";
pub(crate) const NATIVE_SECRET: &str = "native-secret";
pub(crate) const NATIVE_SECRET_SYSTEM: &str = "native-secret-system";
pub(crate) const NATIVE_BOOTS: &[&str] = &[
    NATIVE_SERVER,
    NATIVE_FORGE,
    NATIVE_DEVBOX,
    NATIVE_MAIL,
    NATIVE_MEDIA,
    NATIVE_UEFI,
    NATIVE_INSTALL,
    NATIVE_ROLLBACK,
    NATIVE_RAW_MEDIA,
    NATIVE_BESIDE_RAID,
    NATIVE_ADMIN,
    NATIVE_LIVE,
    NATIVE_REMOTE,
    NATIVE_SYSTEM,
    NATIVE_AUDIO,
    NATIVE_DMABUF,
    NATIVE_REVIEWER,
    NATIVE_INSTALL_SYSTEM,
    NATIVE_INSTALL_ENCRYPTED,
    NATIVE_BOOT_ENCRYPTED,
    NATIVE_HOTPLUG,
    NATIVE_LOGIN,
    NATIVE_SECRET,
    NATIVE_SECRET_SYSTEM,
];

/// The publisher uses the same checkout-built monitor as the integration tier.
pub(crate) fn native_boot(admission: &Alloc, args: &[String]) -> std::process::ExitCode {
    let [step, evaluator] = args else {
        eprintln!("usage: td-builder native-boot NATIVE-STEP EVALUATOR");
        return std::process::ExitCode::FAILURE;
    };
    if !NATIVE_BOOTS.contains(&step.as_str()) {
        eprintln!("td-builder native-boot: unknown native integration step {step}");
        return std::process::ExitCode::FAILURE;
    }
    let code = run_boot(admission, Path::new("."), evaluator, step);
    if code == td_engine::exit::EXIT_UNPROVISIONED {
        eprintln!("{}", td_engine::exit::UNPROVISIONED_SENTINEL);
    }
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}

pub(crate) fn kvm_tool(
    admission: &Alloc,
    root: &Path,
    step: &str,
) -> std::result::Result<(Scratch, PathBuf), i32> {
    if let Err(error) = crate::sandbox::test_kvm_device() {
        println!(">> native-boot {step}: open /dev/kvm: {error}");
        return Err(match error.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                td_engine::exit::EXIT_UNPROVISIONED
            }
            _ => 1,
        });
    }
    build_tool(admission, root, root, "td-vmm/Cargo.toml", "td-vmm", None).map_err(|error| {
        let reason = if error.is_empty() {
            "buffer allocation refused"
        } else {
            &error
        };
        eprintln!("native-boot: {reason}");
        1
    })
}

pub(crate) fn run_boot(admission: &Alloc, root: &Path, eval: &str, step: &str) -> i32 {
    let (_scratch, binary) = match kvm_tool(admission, root, step) {
        Ok(tool) => tool,
        Err(code) => return code,
    };
    let mut command = Command::new(eval);
    command.arg(step).arg(binary);
    command_code(root, step, command)
}

pub(crate) fn command_code(root: &Path, name: &str, mut cmd: Command) -> i32 {
    cmd.current_dir(root);
    // An oracle runs for many minutes: it must not outlive `td-builder
    // stop` or a dead check host, holding the ladder lock.
    crate::host_bin::arm_check_child(&mut cmd);
    let status = cmd.status();
    match &status {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("td-builder: could not start {name}: {e}");
            1
        }
    }
}

pub(crate) struct Scratch(PathBuf);

impl Scratch {
    fn create(admission: &Alloc, root: &Path, name: &str) -> Result<(Self, PathBuf)> {
        use std::os::unix::ffi::OsStringExt;
        let mut bytes = Vec::new();
        let scratch = Self::directory(root, |path, spare| {
            tool_path(admission, &mut bytes, path, name, spare)
        })?;
        Ok((scratch, std::ffi::OsString::from_vec(bytes).into()))
    }

    fn directory(root: &Path, mut prepare: impl FnMut(&Path, usize) -> Result<()>) -> Result<Self> {
        let parent = root.join("target");
        for attempt in 0..100 {
            let path = parent.join(format!("native-test-tool-{}-{attempt}", std::process::id()));
            // Reserve room for the second digit before touching the filesystem.
            prepare(&path, usize::from(attempt < 10))?;
            if attempt == 0 {
                std::fs::create_dir_all(&parent).map_err(|e| format!("native tool parent: {e}"))?;
            }
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("native tool scratch: {e}")),
            }
        }
        Err("native tool scratch names exhausted".into())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Only this invocation's successfully created directory is removed.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct CargoChild(Child);

impl Drop for CargoChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = crate::sys::kill_child_recorded(&mut self.0, "native test cargo cleanup");
        }
        let _ = self.0.wait();
    }
}

fn toml_string(text: &str) -> String {
    let mut out = String::from("\"");
    for scalar in text.chars() {
        match scalar {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Native cases mostly wait on compositor round trips, not CPU.
const THREADS: &str = "--test-threads=8";

#[derive(Clone, Copy)]
struct Fixture<'a> {
    feature: &'a str,
    /// Only the unit tests this names, for a crate whose feature changes no
    /// others: its ordinary run has those.
    units: Option<&'a str>,
    target: &'a Path,
    build: &'a Path,
}

impl Fixture<'_> {
    fn configure(self, cmd: &mut Command) {
        cmd.args(["--features", self.feature, "--target-dir"])
            .arg(self.target)
            .env("CARGO_BUILD_BUILD_DIR", self.build);
    }
}

fn test_command(
    root: &Path,
    manifest: &str,
    binary: &Path,
    trusted: Option<&str>,
    fixture: Option<(Fixture<'_>, Option<&str>)>,
) -> Result<Command> {
    let tool = binary
        .to_str()
        .ok_or("native compositor path must be UTF-8")?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["test", "--frozen", "--manifest-path", manifest])
        .args([
            "--config",
            &format!("env.TD_TEST_COMPOSITOR.value={}", toml_string(tool)),
        ])
        .args(["--config", "env.TD_TEST_COMPOSITOR.force=true"])
        .env_remove("TD_TEST_COMPOSITOR")
        .env_remove("TD_TEST_TRUSTED_ROOT")
        .env_remove("TD_EDITOR_TEST_FILE_BARRIER")
        .env_remove("TD_EDITOR_TEST_QUEUE_BARRIER")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(mode) = trusted {
        let value = match mode {
            "shell" => "env.TD_TEST_TRUSTED_ROOT.value=\"shell\"",
            "private" => "env.TD_TEST_TRUSTED_ROOT.value=\"private\"",
            _ => "env.TD_TEST_TRUSTED_ROOT.value=\"1\"",
        };
        cmd.args(["--config", value])
            .args(["--config", "env.TD_TEST_TRUSTED_ROOT.force=true"]);
    }
    if let Some((fixture, unit)) = fixture {
        fixture.configure(&mut cmd);
        if let Some(unit) = unit {
            cmd.arg(unit).args(fixture.units);
        } else {
            cmd.args(["--test", "control_process", "native_compositor::fixture::"])
                .args(["--", "--ignored", THREADS]);
        }
    } else {
        cmd.args(["--test", "control_process", "native_compositor::"])
            .args(["--", "--ignored", THREADS]);
    }
    Ok(cmd)
}

fn count_field(field: &str, suffix: &str) -> Option<u64> {
    let digits = field.strip_suffix(suffix)?;
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return None;
    }
    digits.parse().ok()
}

fn test_summary(line: &str) -> Option<u64> {
    let body = line.strip_prefix("test result: ok. ")?.strip_suffix('\n')?;
    let mut fields = body.split("; ");
    let passed = count_field(fields.next()?, " passed")?;
    if count_field(fields.next()?, " failed")? != 0 {
        return None;
    }
    count_field(fields.next()?, " ignored")?;
    count_field(fields.next()?, " measured")?;
    count_field(fields.next()?, " filtered out")?;
    let seconds = fields
        .next()?
        .strip_prefix("finished in ")?
        .strip_suffix('s')?;
    let (whole, fraction) = seconds.split_once('.')?;
    if whole.is_empty()
        || fraction.is_empty()
        || fields.next().is_some()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(passed)
}

pub(crate) fn run_cases(cmd: Command) -> Result<()> {
    run_cases_with(cmd, None)
}

// The log takes all that the commands print; only libtest stdout is parsed.
#[derive(Clone, Copy)]
struct Capture<'a> {
    jobs: crate::host_bin::BuildJobs<'a>,
    log: &'a File,
}

impl Capture<'_> {
    fn configure(&self, cmd: &mut Command, cases: bool) -> Result<()> {
        crate::host_bin::preflight_environment(cmd, self.jobs);
        let output = || {
            self.log
                .try_clone()
                .map_err(|_| "cannot duplicate native test log")
        };
        cmd.stderr(output()?);
        if !cases {
            cmd.stdout(output()?);
        }
        Ok(())
    }
}

// Mirror each read before the bounded libtest parser waits for a newline.
struct TestOutput<R, W> {
    pipe: R,
    live: Option<W>,
}

impl<R: Read, W: Write> Read for TestOutput<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.pipe.read(buf)?;
        if let Some(out) = &mut self.live {
            let chunk = buf.get(..n).ok_or(std::io::ErrorKind::InvalidData)?;
            out.write_all(chunk)?;
            out.flush()?;
        }
        Ok(n)
    }
}

fn run_cases_with(mut cmd: Command, capture: Option<Capture<'_>>) -> Result<()> {
    if let Some(capture) = capture {
        capture.configure(&mut cmd, true)?;
        crate::host_bin::arm_check_child(&mut cmd);
    }
    let mut child = CargoChild(cmd.spawn().map_err(|e| format!("native cargo test: {e}"))?);
    let pipe = child
        .0
        .stdout
        .take()
        .ok_or("native cargo stdout unavailable")?;
    let mut reader = BufReader::new(TestOutput {
        pipe,
        live: capture.map(|c| c.log),
    });
    let mut line = Vec::new();
    let mut remaining = OUTPUT_LIMIT;
    let mut passed = None;
    loop {
        line.clear();
        let count = reader
            .by_ref()
            .take(LINE_LIMIT + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("native cargo output: {e}"))?;
        if count == 0 {
            break;
        }
        if count as u64 > LINE_LIMIT {
            return Err("native cargo output line limit".into());
        }
        remaining = remaining
            .checked_sub(count)
            .ok_or("native cargo output limit")?;
        if capture.is_none() {
            std::io::stdout()
                .write_all(&line)
                .map_err(|e| format!("native cargo log: {e}"))?;
        }
        let text =
            std::str::from_utf8(&line).map_err(|e| format!("native cargo output UTF-8: {e}"))?;
        if text.starts_with("test result:") {
            // A final zero or malformed summary must retire any earlier one.
            passed = test_summary(text);
        }
    }
    let status = child
        .0
        .wait()
        .map_err(|e| format!("native cargo wait: {e}"))?;
    if !status.success() {
        return Err(format!("native tests failed: {status}"));
    }
    if !passed.is_some_and(|count| count > 0) {
        return Err("native tests reported no passing cases".into());
    }
    Ok(())
}

/// The fixture build's own unit tests: the library's, or the binary's for
/// a crate without one, which Cargo finds by its `src/lib.rs`.
fn unit_target(root: &Path, manifest: &str) -> &'static str {
    let crate_dir = Path::new(manifest).parent().unwrap_or(Path::new(""));
    if root.join(crate_dir).join("src/lib.rs").is_file() {
        "--lib"
    } else {
        "--bins"
    }
}

/// Build in a fresh directory so a cross-target layout cannot leave a stale
/// host executable looking like the result of this invocation.
fn build_tool(
    admission: &Alloc,
    root: &Path,
    // Holds the `target` the tool is built below.
    out: &Path,
    manifest: &str,
    name: &str,
    capture: Option<Capture<'_>>,
) -> Result<(Scratch, PathBuf)> {
    let (scratch, binary) = Scratch::create(admission, out, name)?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args([
            "build",
            "--frozen",
            "--manifest-path",
            manifest,
            "--bin",
            name,
            "--target-dir",
        ])
        .arg(&scratch.0)
        .stdin(Stdio::null());
    if let Some(capture) = capture {
        capture.configure(&mut cmd, false)?;
    }
    crate::host_bin::arm_check_child(&mut cmd);
    let status = cmd
        .status()
        .map_err(|e| format!("native {name} build: {e}"))?;
    if !status.success() {
        return Err(format!("native {name} build failed: {status}"));
    }
    if !binary.is_file() {
        return Err("native build did not produce its host binary".into());
    }
    Ok((scratch, binary))
}

fn tool_path(
    admission: &Alloc,
    bytes: &mut Vec<u8>,
    scratch: &Path,
    name: &str,
    spare: usize,
) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let root = scratch.as_os_str().as_bytes();
    let prefix = if root.ends_with(b"/") {
        "debug/"
    } else {
        "/debug/"
    };
    let size = root
        .len()
        .checked_add(prefix.len())
        .and_then(|n| n.checked_add(name.len()))
        .and_then(|n| n.checked_add(spare))
        .ok_or_else(String::new)?;
    bytes.clear();
    allocation::reserve_vec_exact(admission, bytes, size).map_err(|_| String::new())?;
    for part in [root, prefix.as_bytes(), name.as_bytes()] {
        allocation::extend_from_slice_in(admission, bytes, part).map_err(|_| String::new())?;
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct NativeTimes {
    pub tool: Option<(&'static str, Duration)>,
    pub consumer: Duration,
}

pub(crate) struct Preflight<'a> {
    pub jobs: crate::host_bin::BuildJobs<'a>,
    pub output: &'a mut Vec<u8>,
    pub times: &'a mut NativeTimes,
    /// Prints as it runs too.
    pub live: bool,
}

/// One per Cargo preflight. A failed build is also shared, never a stale tool.
#[derive(Default)]
pub(crate) struct Compositor(std::sync::OnceLock<Result<(Scratch, PathBuf)>>);

impl Compositor {
    pub(crate) fn run(
        &self,
        admission: &Alloc,
        root: &Path,
        // Where the crate's own step runs, if not in the checkout.
        view: Option<&Path>,
        manifest: &str,
        trusted: Option<&str>,
        fixture: Option<(&str, Option<&str>)>,
        capture: Option<Preflight<'_>>,
    ) -> Result<()> {
        let root = root
            .canonicalize()
            .map_err(|e| format!("native test root: {e}"))?;
        let run = |log, times: &mut NativeTimes| {
            let mut access = "lookup";
            let start = Instant::now();
            let tool = self.0.get_or_init(|| {
                access = "build";
                build_tool(
                    admission,
                    &root,
                    view.and_then(Path::parent).unwrap_or(&root),
                    "td-compositor/Cargo.toml",
                    "td-compositor",
                    log,
                )
            });
            times.tool = Some((access, start.elapsed()));
            let (_, binary) = tool
                .as_ref()
                .map_err(|reason| allocation::string_in(admission, reason).unwrap_or_default())?;
            let start = Instant::now();
            let place = view.unwrap_or(&root);
            let result = run_consumer(admission, place, manifest, binary, trusted, fixture, log);
            times.consumer = start.elapsed();
            result
        };
        let Some(Preflight {
            jobs,
            output,
            times,
            live,
        }) = capture
        else {
            return run(None, &mut NativeTimes::default());
        };
        use std::os::unix::fs::OpenOptionsExt;
        let scratch = Scratch::directory(&root, |_, _| Ok(()))?;
        let mut options = File::options();
        std::fs::OpenOptions::append(&mut options, true);
        let log = options
            .read(true)
            .create_new(true)
            .mode(0o600)
            .open(scratch.0.join("log"))
            .map_err(|_| "cannot create native test log")?;
        let ended = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            if live {
                scope.spawn(|| follow(&log, &ended, &mut std::io::stdout()));
            }
            let _ended = Ended(&ended);
            run(Some(Capture { jobs, log: &log }), times)
        });
        // Report the original failure even if we also lost its log.
        let read = read_log(admission, &log, output);
        if read.is_err() {
            output.clear();
        }
        result.and(read)
    }
}

/// How far a live log lags behind its step: not to be seen by a person.
const FOLLOW_POLL: Duration = Duration::from_millis(200);

/// Ends the log's follower however its step ends.
struct Ended<'a>(&'a AtomicBool);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Copies what is appended to `log` until it is `ended` and all copied. A
/// reader of a pipe would wait for whoever a test left running with it.
fn follow(log: &File, ended: &AtomicBool, out: &mut impl Write) {
    use std::os::unix::fs::FileExt;
    let (mut at, mut buf) = (0u64, [0; 8192]);
    loop {
        let last = ended.load(Ordering::Acquire);
        loop {
            let read = log.read_at(&mut buf, at).unwrap_or(0);
            let Some(bytes) = buf.get(..read).filter(|bytes| !bytes.is_empty()) else {
                break;
            };
            if out.write_all(bytes).and_then(|()| out.flush()).is_err() {
                return;
            }
            at = at.saturating_add(read as u64);
        }
        if last {
            return;
        }
        std::thread::sleep(FOLLOW_POLL);
    }
}

fn read_log(admission: &Alloc, log: &File, output: &mut Vec<u8>) -> Result<()> {
    use std::os::unix::fs::FileExt;
    let bytes = log
        .metadata()
        .map_err(|_| "cannot size native test log")?
        .len();
    let len = usize::try_from(bytes).map_err(|_| "native test log too large")?;
    allocation::resize_in(admission, output, len, 0).map_err(|_| String::new())?;
    log.read_exact_at(output, 0)
        .map_err(|_| "cannot read native test log")?;
    Ok(())
}

pub(crate) const FIXTURE_CACHE: &str = "td-native-fixture";
pub(crate) const FIXTURE_OUTPUT: &str = "out";

// Keep Cargo's embedded CARGO_BIN_EXE paths valid even after a worktree move.
fn fixture_dirs(
    admission: &Alloc,
    root: &Path,
    manifest: &str,
) -> Result<Option<(Scratch, PathBuf)>> {
    let name = manifest
        .strip_suffix("/Cargo.toml")
        .ok_or("invalid native manifest")?;
    let repo = root.to_str().ok_or("native test root must be UTF-8")?;
    let base = allocation::format_in(
        admission,
        format_args!("{repo}/{name}/target/{FIXTURE_CACHE}"),
    )
    .map_err(|_| String::new())?;
    let output = PathBuf::from(
        allocation::format_in(admission, format_args!("{base}/{FIXTURE_OUTPUT}"))
            .map_err(|_| String::new())?,
    );
    let mut key = crate::sha256::Sha256::new();
    key.update(base.as_bytes());
    let mut build =
        allocation::format_in(admission, format_args!("{base}/")).map_err(|_| String::new())?;
    for byte in key.finalize() {
        allocation::write_fmt_in(admission, &mut build, format_args!("{byte:02x}"))
            .map_err(|_| String::new())?;
    }
    let real_or_missing = |path: &Path| match path.symlink_metadata() {
        Ok(meta) => meta.is_dir(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    if !Path::new(&build)
        .ancestors()
        .take_while(|p| *p != root)
        .all(real_or_missing)
    {
        return Ok(None);
    }
    for profile in [
        format_args!("{repo}/{name}/target/debug"),
        format_args!("{build}/debug"),
    ] {
        let dir = allocation::format_in(admission, profile).map_err(|_| String::new())?;
        if !real_or_missing(Path::new(&dir)) {
            return Ok(None);
        }
    }
    let build = PathBuf::from(build);
    // Only use the cache while we own a newly created final output directory.
    if std::fs::create_dir_all(&base).is_err() || std::fs::create_dir(&output).is_err() {
        return Ok(None);
    }
    Ok(Some((Scratch(output), build)))
}

fn run_consumer(
    admission: &Alloc,
    root: &Path,
    manifest: &str,
    binary: &Path,
    trusted: Option<&str>,
    fixture: Option<(&str, Option<&str>)>,
    capture: Option<Capture<'_>>,
) -> Result<()> {
    run_cases_with(
        test_command(root, manifest, binary, trusted, None)?,
        capture,
    )?;
    if let Some((feature, units)) = fixture {
        // A caller's custom output directory could itself be the fixture path.
        let cached = if [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
        {
            None
        } else {
            fixture_dirs(admission, root, manifest)?
        };
        let scratch;
        let (target, build) = if let Some((output, build)) = &cached {
            (&output.0, build)
        } else {
            scratch = Scratch::directory(root, |_, _| Ok(()))?;
            (&scratch.0, &scratch.0)
        };
        let fixture = Fixture {
            feature,
            units,
            target,
            build,
        };
        for unit in [Some(unit_target(root, manifest)), None] {
            run_cases_with(
                test_command(root, manifest, binary, trusted, Some((fixture, unit)))?,
                capture,
            )?;
        }
        let mut cmd = Command::new("cargo");
        cmd.current_dir(root)
            .args(["clippy", "--frozen", "--manifest-path", manifest]);
        fixture.configure(&mut cmd);
        cmd.args(["--all-targets", "--", "-D", "warnings"])
            .stdin(Stdio::null());
        if let Some(capture) = capture {
            capture.configure(&mut cmd, false)?;
            crate::host_bin::arm_check_child(&mut cmd);
        }
        let status = cmd.status().map_err(|e| format!("fixture Clippy: {e}"))?;
        if !status.success() {
            return Err(format!("fixture Clippy failed: {status}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn forge_live_native_forwards_partial_line_before_eof() -> std::io::Result<()> {
        let mut seen = Vec::new();
        let mut output = TestOutput {
            pipe: b"test example ... ".as_slice(),
            live: Some(std::io::BufWriter::new(&mut seen)),
        };
        let mut buf = [0; 128];
        let n = output.read(&mut buf)?;
        assert_eq!(n, 17);
        assert_eq!(
            output.live.as_ref().unwrap().get_ref().as_slice(),
            b"test example ... "
        );
        Ok(())
    }

    /// What a live step prints is seen as it runs and kept as well: a
    /// file missing from its view is looked for there.
    #[test]
    fn a_live_native_step_prints_at_once_and_keeps_its_output() {
        struct Told(std::sync::mpsc::Sender<Vec<u8>>);
        impl Write for Told {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.send(bytes.to_vec()).unwrap();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = crate::test_temp::TempDir::new("native-live").unwrap();
        let mut log = File::options();
        let log = log.read(true).write(true).create_new(true);
        let log = log.open(dir.join("log")).unwrap();
        let ended = AtomicBool::new(false);
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| follow(&log, &ended, &mut Told(tell)));
            (&log).write_all(b"test example ... ").unwrap();
            assert_eq!(told.recv().unwrap(), b"test example ... ");
            (&log).write_all(b"ok\n").unwrap();
            drop(Ended(&ended));
            assert_eq!(told.recv().unwrap(), b"ok\n");
        });
        for live in [false, true] {
            let mut output = Vec::new();
            let ran = Compositor::default().run(
                &Alloc::UNLIMITED,
                dir.path(),
                None,
                "td-a/Cargo.toml",
                None,
                None,
                Some(Preflight {
                    jobs: crate::host_bin::BuildJobs {
                        count: "1",
                        makeflags: None,
                        libraries: None,
                        hidden: None,
                    },
                    output: &mut output,
                    times: &mut NativeTimes::default(),
                    live,
                }),
            );
            assert!(ran.is_err());
            let text = String::from_utf8(output).unwrap();
            assert!(text.contains("td-compositor/Cargo.toml"), "{live}: {text}");
        }
    }

    #[test]
    fn native_capture_keeps_the_preflight_job_budget_and_profiles() {
        let log = File::create("/dev/null").unwrap();
        for cases in [false, true] {
            let mut cmd = Command::new("cargo");
            let jobs = crate::host_bin::BuildJobs {
                count: "3",
                makeflags: Some("-j shared"),
                libraries: None,
                hidden: None,
            };
            Capture { jobs, log: &log }
                .configure(&mut cmd, cases)
                .unwrap();
            let value = |key: &str| {
                cmd.get_envs()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.map(|s| s.to_owned()))
                    .unwrap_or_else(|| std::env::var_os(key))
            };
            assert_eq!(value("CARGO_BUILD_JOBS"), Some("3".into()));
            assert_eq!(value("CARGO_MAKEFLAGS"), Some("-j shared".into()));
            let removed =
                |cmd: &Command, key: &str| cmd.get_envs().any(|(k, v)| k == key && v.is_none());
            assert!(removed(&cmd, "MAKEFLAGS") && removed(&cmd, "MFLAGS"));
            let mut alone = Command::new("cargo");
            let jobs = crate::host_bin::BuildJobs {
                count: "3",
                makeflags: None,
                libraries: None,
                hidden: None,
            };
            crate::host_bin::preflight_environment(&mut alone, jobs);
            assert!(removed(&alone, "CARGO_MAKEFLAGS"));
            assert_eq!(value(crate::check_timing::ID_ENV), None);
            for (key, default) in [
                ("CARGO_PROFILE_DEV_DEBUG", "line-tables-only"),
                ("CARGO_PROFILE_DEV_INCREMENTAL", "false"),
            ] {
                assert_eq!(
                    value(key),
                    std::env::var_os(key).or_else(|| Some(default.into()))
                );
            }
        }
    }

    #[test]
    fn checkout_tool_reserves_its_scratch_path_before_building() {
        let dir = crate::test_temp::TempDir::new("native-tool-path").unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='path-probe'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"path-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        assert!(
            build_tool(&Alloc::new(0), root, root, "Cargo.toml", "path-probe", None)
                .err()
                .is_some_and(|e| e.is_empty())
        );
        assert!(!root.join("target").exists());
        for attempt in 0..10 {
            let occupied = root
                .join("target")
                .join(format!("native-test-tool-{}-{attempt}", std::process::id()));
            std::fs::create_dir_all(&occupied).unwrap();
        }
        let (scratch, binary) =
            build_tool(&Alloc::new(1), root, root, "Cargo.toml", "path-probe", None).unwrap();
        assert_eq!(binary, scratch.0.join("debug/path-probe"));
        assert!(binary.is_file());
    }

    #[test]
    fn fixture_cache_separates_consumers_and_rejects_redirects() {
        let dir = crate::test_temp::TempDir::new("native-fixture-cache").unwrap();
        let root = dir.path();
        let manifest = "td-editor/Cargo.toml";
        let dirs = |root, manifest| fixture_dirs(&Alloc::UNLIMITED, root, manifest).unwrap();
        assert!(fixture_dirs(&Alloc::new(0), root, manifest)
            .err()
            .unwrap()
            .is_empty());
        let (output, build) = dirs(root, manifest).unwrap();
        assert_eq!(
            output.0,
            root.join("td-editor/target/td-native-fixture/out")
        );
        assert_ne!(build, dirs(root, "td-agent/Cargo.toml").unwrap().1);
        assert!(dirs(root, manifest).is_none(), "busy");
        std::fs::write(output.0.join("binary"), []).unwrap();
        std::fs::create_dir(&build).unwrap();
        drop(output);
        let (second, again) = dirs(root, manifest).unwrap();
        assert_eq!(again, build);
        assert!(!second.0.join("binary").exists());
        drop(second);
        let ordinary = root.join("td-editor/target/debug");
        let profile = build.join("debug");
        for (alias, actual) in [(&ordinary, &profile), (&profile, &ordinary)] {
            std::os::unix::fs::symlink(actual, alias).unwrap();
            assert!(dirs(root, manifest).is_none());
            std::fs::remove_file(alias).unwrap();
        }
        let moved = root.join("moved");
        std::fs::create_dir(&moved).unwrap();
        std::fs::rename(root.join("td-editor"), moved.join("td-editor")).unwrap();
        assert_ne!(
            build.file_name(),
            dirs(&moved, manifest).unwrap().1.file_name()
        );
    }

    #[test]
    fn native_command_pins_the_tool_and_only_runs_ignored_native_cases() {
        for (unit, units) in [
            (Some("--lib"), None),
            (Some("--lib"), Some("key::")),
            (Some("--bins"), None),
            (Some("--bins"), Some("key::")),
            (None, None),
            (None, Some("key::")),
        ] {
            let fixture = test_command(
                Path::new("/repo"),
                "td-editor/Cargo.toml",
                Path::new("/repo/tool"),
                Some("shell"),
                Some((
                    Fixture {
                        feature: "test-file-barrier",
                        units,
                        target: Path::new("/repo/private"),
                        build: Path::new("/repo/objects"),
                    },
                    unit,
                )),
            )
            .unwrap();
            let args: Vec<_> = fixture
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            assert!(args.windows(4).any(|args| args
                == [
                    "--features",
                    "test-file-barrier",
                    "--target-dir",
                    "/repo/private"
                ]));
            assert_eq!(args.contains(&"--lib"), unit == Some("--lib"));
            assert!(fixture
                .get_envs()
                .any(|(key, value)| key == "CARGO_BUILD_BUILD_DIR"
                    && value == Some("/repo/objects".as_ref())));
            assert_eq!(args.contains(&"--bins"), unit == Some("--bins"));
            // The filter, or else the last flag every unit run has.
            if let Some(unit) = unit {
                assert_eq!(args.last(), Some(&units.unwrap_or(unit)), "{args:?}");
            }
            assert_eq!(args.contains(&"key::"), unit.is_some() && units.is_some());
            assert_eq!(
                args.contains(&"native_compositor::fixture::"),
                unit.is_none()
            );
            assert_eq!(args.contains(&"--test-threads=8"), unit.is_none());
            assert!(args.contains(&"env.TD_TEST_TRUSTED_ROOT.value=\"shell\""));
            assert!(args.contains(&"env.TD_TEST_TRUSTED_ROOT.force=true"));
            assert!(fixture
                .get_envs()
                .any(|(key, value)| key == "TD_EDITOR_TEST_FILE_BARRIER" && value.is_none()));
            assert!(fixture
                .get_envs()
                .any(|(key, value)| key == "TD_EDITOR_TEST_QUEUE_BARRIER" && value.is_none()));
        }
        let cmd = test_command(
            Path::new("/repo"),
            "td-editor/Cargo.toml",
            Path::new("/repo/tool"),
            Some("1"),
            None,
        )
        .unwrap();
        let args: Vec<_> = cmd.get_args().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "test",
                "--frozen",
                "--manifest-path",
                "td-editor/Cargo.toml",
                "--config",
                "env.TD_TEST_COMPOSITOR.value=\"/repo/tool\"",
                "--config",
                "env.TD_TEST_COMPOSITOR.force=true",
                "--config",
                "env.TD_TEST_TRUSTED_ROOT.value=\"1\"",
                "--config",
                "env.TD_TEST_TRUSTED_ROOT.force=true",
                "--test",
                "control_process",
                "native_compositor::",
                "--",
                "--ignored",
                "--test-threads=8"
            ]
        );
        let cmd = test_command(
            Path::new("/repo"),
            "td-x/Cargo.toml",
            Path::new("/repo/tool"),
            None,
            None,
        )
        .unwrap();
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == "TD_TEST_TRUSTED_ROOT" && value.is_none()));
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == "TD_TEST_COMPOSITOR" && value.is_none()));
        assert_eq!(
            toml_string("a\"b\\c\nd\té"),
            "\"a\\\"b\\\\c\\u000ad\\u0009é\""
        );
    }

    /// td-editor's fixture runs its library's tests; td-pass, a binary
    /// alone, runs its binary's.
    #[test]
    fn the_fixture_unit_leg_follows_the_crate_s_targets() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        assert_eq!(unit_target(root, "td-editor/Cargo.toml"), "--lib");
        assert_eq!(unit_target(root, "td-pass/Cargo.toml"), "--bins");
    }

    #[test]
    #[ignore = "private subprocess for native_gate_requires_real_passing_cases"]
    fn native_gate_child_fixture() {
        let mode = std::env::var("TD_NATIVE_GATE_FIXTURE").unwrap();
        let pass = "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 14 filtered out; finished in 0.01s";
        let zero = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 16 filtered out; finished in 0.00s";
        match mode.as_str() {
            "pass" | "fail" => println!("{pass}"),
            "zero" => println!("{zero}"),
            "embedded" => println!("diagnostic: {pass}"),
            "positive-zero" => {
                println!("{pass}");
                println!("{zero}");
            }
            "malformed" => {
                println!("{pass}");
                println!("test result: ok. 2 passed; garbage");
            }
            "long" => println!("{}", "x".repeat(LINE_LIMIT as usize + 1)),
            "total" => {
                for _ in 0..513 {
                    println!("{}", "x".repeat(8191));
                }
            }
            _ => std::process::exit(2),
        }
        std::process::exit(if mode == "fail" { 1 } else { 0 });
    }

    #[test]
    fn native_gate_requires_real_passing_cases() {
        for (mode, expected) in [
            ("pass", None),
            ("zero", Some("no passing cases")),
            ("positive-zero", Some("no passing cases")),
            ("embedded", Some("no passing cases")),
            ("malformed", Some("no passing cases")),
            ("fail", Some("tests failed")),
            ("long", Some("line limit")),
            ("total", Some("output limit")),
        ] {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "native_tests::tests::native_gate_child_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("TD_NATIVE_GATE_FIXTURE", mode)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
            let result = run_cases(cmd);
            if let Some(expected) = expected {
                assert!(result.unwrap_err().contains(expected));
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn native_summary_is_one_exact_canonical_success_record() {
        let valid = "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 14 filtered out; finished in 0.01s\n";
        assert_eq!(test_summary(valid), Some(2));
        assert_eq!(
            test_summary(&valid.replace("2 passed", "0 passed")),
            Some(0)
        );
        for bad in [
            valid.trim_end().to_string(),
            format!("prefix: {valid}"),
            format!("{valid}trailer"),
            valid.replace("2 passed", "02 passed"),
            valid.replace("2 passed", "18446744073709551616 passed"),
            valid.replace("0 failed", "1 failed"),
            valid.replace("0.01s", "NaNs"),
            valid.replace("0.01s", "1..2s"),
        ] {
            assert_eq!(test_summary(&bad), None, "{bad:?}");
        }
    }
}
