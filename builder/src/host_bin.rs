//! The host cargo build of a control-plane tool, and the two helpers every
//! child the check loop spawns shares: arming it to die with its parent, and
//! waiting on it under a deadline. Engine-side, since `provision-net` — the
//! verb the evaluator's source warm resolves td-net through, ahead of a
//! recipe check's build — runs the build here (see `engine_set`); the check
//! loop's prelude warm is the other caller. The `net/` sources it builds from
//! are outside the memo key: td-net fetches hash-pinned inputs and decides no
//! verdict.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) fn forge_live_log() -> bool {
    std::env::var_os("TD_CHECK_FORGE_LIVE_LOG").as_deref() == Some(std::ffi::OsStr::new("1"))
}

/// The end of a failed step's output that the forge's manifest keeps: a
/// libtest binary's `failures:` section or a compiler's errors with room to
/// spare.
pub(crate) const LAST_OUTPUT: usize = 16 * 1024;

/// Keep `part` as the end of an output, of which `end` holds at least the
/// last `LAST_OUTPUT` bytes. Best effort.
pub(crate) fn keep_end(admission: &td_engine::allocation::Alloc, end: &mut Vec<u8>, part: &[u8]) {
    let _ = td_engine::allocation::extend_from_slice_in(admission, end, part);
    if end.len() > 2 * LAST_OUTPUT {
        end.drain(..end.len() - LAST_OUTPUT);
    }
}

/// Whether a line tells how long Cargo compiled.
fn finished(line: &[u8]) -> bool {
    line.trim_ascii_start().starts_with(b"Finished `")
}

/// Forward preflight bytes as they arrive. Only libtest verdicts that need
/// the completed stdout retain a copy; of any other command that failed the
/// output is its end. The caller configures stderr.
pub(crate) fn live_cargo(
    admission: &td_engine::allocation::Alloc,
    command: &mut Command,
    log: &mut impl std::io::Write,
    retain: bool,
) -> std::io::Result<std::process::Output> {
    use std::io::{ErrorKind, Read};
    let mut child = command.stdout(Stdio::piped()).spawn()?;
    let mut stdout = Vec::new();
    // Unretained, Cargo's `Finished ... in` lines are still kept: how long
    // a command compiled is what the forge's timings report. Bounded: a
    // test can print such lines too.
    const FINISHED_KEPT: usize = 16 * 1024;
    let mut line = [0; 256];
    let mut used = 0;
    let mut end = Vec::new();
    let streamed = (|| {
        let mut pipe = child.stdout.take().ok_or(ErrorKind::BrokenPipe)?;
        let mut buf = [0; 8192];
        loop {
            let n = match pipe.read(&mut buf) {
                Ok(0) => return Ok::<_, std::io::Error>(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                result => result?,
            };
            let bytes = buf.get(..n).ok_or(ErrorKind::InvalidData)?;
            log.write_all(bytes)?;
            log.flush()?;
            if retain {
                td_engine::allocation::extend_from_slice_in(admission, &mut stdout, bytes)
                    .map_err(|_| ErrorKind::OutOfMemory)?;
                continue;
            }
            keep_end(admission, &mut end, bytes);
            for &byte in bytes {
                if byte != b'\n' && byte != b'\r' {
                    if let Some(slot) = line.get_mut(used) {
                        *slot = byte;
                    }
                    used = used.saturating_add(1);
                    continue;
                }
                let text = line.get(..used).unwrap_or_default();
                if used <= line.len() && finished(text) && stdout.len() < FINISHED_KEPT {
                    td_engine::allocation::extend_from_slice_in(admission, &mut stdout, text)
                        .and_then(|()| {
                            td_engine::allocation::push_in(admission, &mut stdout, b'\n')
                        })
                        .map_err(|_| ErrorKind::OutOfMemory)?;
                }
                used = 0;
            }
        }
    })();
    let status = child.wait()?;
    streamed?;
    if !status.success() && !retain {
        // How long it compiled is still read from the output, and only once:
        // of the lines kept above, those that the end has too go.
        for line in end.rsplit(|b| matches!(b, b'\n' | b'\r')) {
            let Some(rest) = stdout.strip_suffix(b"\n").filter(|_| finished(line)) else {
                continue;
            };
            let Some(before) = rest.strip_suffix(line) else {
                break;
            };
            stdout.truncate(before.len());
        }
        let _ = td_engine::allocation::extend_from_slice_in(admission, &mut stdout, &end);
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

// The test profile inherits dev. Keep line numbers for backtraces
// without a full debug and incremental cache per standalone crate.
pub(crate) fn preflight_profiles(command: &mut Command) {
    for (key, value) in [
        ("CARGO_PROFILE_DEV_DEBUG", "line-tables-only"),
        ("CARGO_PROFILE_DEV_INCREMENTAL", "false"),
    ] {
        if std::env::var_os(key).is_none() {
            command.env(key, value);
        }
    }
}

/// Names the view a crate's step runs in to td-builder's own drivers.
pub(crate) const VIEW_ENV: &str = "TD_CRATE_VIEW";

/// What a preflight's cargo compiles with: its job count and, when the
/// run's lanes share their jobs, where it takes them from instead, and the
/// forge-mode run's own compiled libraries (`rustc_cache::RunCache`). An
/// inherited jobserver would override both.
#[derive(Clone, Copy)]
pub(crate) struct BuildJobs<'a> {
    pub count: &'a str,
    pub makeflags: Option<&'a str>,
    pub libraries: Option<&'a Path>,
    /// For a crate's step in a view, the checkout it must not find and the
    /// view.
    pub hidden: Option<(&'a Path, &'a Path)>,
}

/// Take from `cmd` what this process's environment says of the checkout at
/// `root`: each entry of a `:` list that names it, or the whole variable.
/// `view` is where it runs, above which git looks for no repository.
pub(crate) fn hide_checkout(cmd: &mut Command, root: &Path, view: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let root = root.as_os_str().as_bytes();
    let names = |part: &[u8]| {
        part.windows(root.len().max(1))
            .enumerate()
            .any(|(at, text)| {
                let next = part.get(at.saturating_add(root.len()));
                text == root
                    && !next.is_some_and(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
            })
    };
    for (key, value) in std::env::vars_os() {
        if !names(value.as_bytes()) {
            continue;
        }
        let kept = std::env::split_paths(&value).filter(|path| !names(path.as_os_str().as_bytes()));
        match std::env::join_paths(kept) {
            Ok(kept) if !kept.is_empty() => cmd.env(key, kept),
            _ => cmd.env_remove(key),
        };
    }
    if let Some(above) = view.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", above);
    }
}

pub(crate) fn preflight_environment(cmd: &mut Command, jobs: BuildJobs<'_>) {
    use std::io::IsTerminal;
    if let Some((root, view)) = jobs.hidden {
        hide_checkout(cmd, root, view);
    }
    preflight_profiles(cmd);
    // The mode governs the run's own lookups; the tests it runs exercise
    // those lookups and must see a plain environment.
    cmd.env_remove(crate::check_timing::ID_ENV)
        .env_remove(td_engine::exit::CHECK_FORGE_ENV)
        .env_remove("MAKEFLAGS")
        .env_remove("MFLAGS")
        .env("CARGO_BUILD_JOBS", jobs.count);
    match jobs.makeflags {
        Some(flags) => cmd.env("CARGO_MAKEFLAGS", flags),
        None => cmd.env_remove("CARGO_MAKEFLAGS"),
    };
    if std::io::stdout().is_terminal() && std::env::var_os("CARGO_TERM_COLOR").is_none() {
        cmd.env("CARGO_TERM_COLOR", "always");
    }
}

/// The workspace suite, whose pass must show that tests ran.
pub(crate) const WORKSPACE_TESTS: &str = "cargo test --frozen --workspace";

/// Run one preflight command line through `sh`, for `preflight_status` to
/// judge. Engine-side, with everything it spawns with, so that the engine
/// fingerprint covers how an engine-keyed preflight runs and is judged
/// (`CHECKS.md`, "Preflight verdict journal"). stderr is joined to stdout
/// inside the shell, so cargo's build lines keep their place before the
/// tests they built. Piped, cargo sees no terminal and drops its colour,
/// so it is asked for when the reader has one, unless the caller decided.
///
/// `jobs` names the view a crate's step runs in, if not in the checkout at
/// `root`.
pub(crate) fn run_preflight_line(
    admission: &td_engine::allocation::Alloc,
    root: &Path,
    script: &str,
    jobs: BuildJobs<'_>,
    live: bool,
) -> (i32, Vec<u8>) {
    let fail = |e: std::io::Error| {
        let text = td_engine::allocation::format_in(
            admission,
            format_args!("could not run `{script}`: {e}\n"),
        )
        .unwrap_or_default();
        if live {
            eprint!("{text}");
        }
        let mut bytes = Vec::new();
        let _ = td_engine::allocation::extend_from_slice_in(admission, &mut bytes, text.as_bytes());
        (1, bytes)
    };
    let script_line =
        match td_engine::allocation::format_in(admission, format_args!("exec 2>&1\n{script}")) {
            Ok(line) => line,
            Err(_) => return fail(std::io::ErrorKind::OutOfMemory.into()),
        };
    let mut cmd = Command::new("sh");
    // Cargo starts in the view. td-builder's own drivers start in the
    // checkout, which they judge, and are told where theirs is.
    let view = jobs.hidden.map(|(_, view)| view);
    let place = match view {
        Some(view) if script.starts_with("cargo ") => view,
        _ => root,
    };
    preflight_environment(&mut cmd, jobs);
    if let Some(view) = view.filter(|_| place == root) {
        cmd.env(VIEW_ENV, view);
    }
    crate::rustc_cache::configure(&mut cmd, place, script, jobs.libraries);
    cmd.arg("-c")
        .arg(script_line)
        .current_dir(place)
        .stdin(Stdio::null());
    let result = if live {
        live_cargo(
            admission,
            &mut cmd,
            &mut std::io::stdout(),
            // What a view's step says is searched for a missing file.
            script == WORKSPACE_TESTS || view.is_some(),
        )
    } else {
        cmd.output()
    };
    match result {
        Ok(out) => (out.status.code().unwrap_or(1), out.stdout),
        Err(e) => fail(e),
    }
}

/// A preflight's verdict from its exit status and output: the workspace
/// suite must also report a positive passing count. A standalone crate can
/// legitimately contain no tests.
pub(crate) fn preflight_status(command: &str, status: i32, output: &[u8]) -> i32 {
    if status == 0
        && command == WORKSPACE_TESTS
        && !crate::cargo_test_reported_nonzero_tests(output)
    {
        return 1;
    }
    status
}

/// Resolve `bin` in a `:`-joined PATH fragment (the form `stage0::provision_*`
/// return) to an absolute executable: the child runs under a provisioned
/// toolchain PATH, so the binary must come from THERE, not an ambient lookup.
fn find_in_frags(frags: &str, bin: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    frags.split(':').filter(|f| !f.is_empty()).find_map(|d| {
        let p = Path::new(d).join(bin);
        // A non-executable file earlier on PATH must not shadow the tool.
        let ok = std::fs::metadata(&p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        ok.then_some(p)
    })
}

/// td-feed's own completion predicate -- the marker it renames in only once the
/// whole locked closure is published, AND the lock digest that marker carries.
///
/// Presence alone reads both an interrupted warm and a SUPERSEDED one as done.
/// The second is the one that bites quietly: after a dependency bump the marker
/// still sits there, this reader would report the vendor complete, the retry
/// and the report are both suppressed, and the build then fails the vendor
/// gate's set-equality check every run with nothing here saying why.
pub(crate) fn vendor_is_complete(root: &Path, dest: &str, lock: Option<&str>) -> bool {
    let marker = vendored_set(root, dest).join(".warm-complete");
    // Require a regular marker entry and bound the actual read as well.
    let Ok(meta) = std::fs::symlink_metadata(&marker) else {
        return false;
    };
    if !meta.is_file() || meta.len() > 4096 {
        return false;
    }
    use std::io::Read;
    let Ok(file) = std::fs::File::open(&marker) else {
        return false;
    };
    let mut marked = String::new();
    if file.take(4097).read_to_string(&mut marked).is_err() || marked.len() > 4096 {
        return false;
    }
    // No lock named means nothing can vouch for the marker; treat it as cold
    // rather than trust a bare file, which is the fail-open being closed here.
    let Some(lock) = lock else {
        return false;
    };
    let Ok(want) = crate::sha256::sha256_file(&root.join(lock)) else {
        return false;
    };
    marked.lines().next().map(str::trim) == Some(want.as_str())
}

fn vendored_set(root: &Path, dest: &str) -> PathBuf {
    root.join(".td-build-cache/crate-vendor")
        .join(dest)
        .join("vendor")
}

struct NativeVendor(PathBuf);

impl Drop for NativeVendor {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl NativeVendor {
    fn directory(&self) -> PathBuf {
        self.0.join("sources")
    }
}

/// Where the archives of a lock come from. Each is verified by its checksum.
#[derive(Clone, Copy)]
enum Crates<'a> {
    /// Any vendored set, also one of another lock, or else the host's copies.
    Any(Option<&'a Path>),
    /// The vendored set alone, whole for the lock and with nothing more.
    Set,
}

fn extract_native_vendor(root: &Path) -> Result<NativeVendor, String> {
    extract_vendor(root, "td-net", "net/Cargo.lock")
}

/// The registry sources a lock names, checked and unpacked. A local
/// closure names none, and gives an empty directory: there Cargo finds nothing
/// from outside.
fn extract_vendor(root: &Path, destination: &str, lock_path: &str) -> Result<NativeVendor, String> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty());
    let shared = home.map(|home| Path::new(&home).join(".td/crates"));
    extract_locked(root, destination, lock_path, Crates::Any(shared.as_deref()))
}

fn extract_locked(
    root: &Path,
    destination: &str,
    lock_path: &str,
    crates: Crates<'_>,
) -> Result<NativeVendor, String> {
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let scratch = root.join(format!(
        ".td-build-cache/native-vendor-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let refused = |e| format!("create native vendor {}: {e}", scratch.display());
    if let Some(cache) = scratch.parent() {
        std::fs::create_dir_all(cache).map_err(refused)?;
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&scratch)
        .map_err(refused)?;
    let prepared = NativeVendor(scratch);
    let lock = std::fs::read_to_string(root.join(lock_path))
        .map_err(|e| format!("read {lock_path}: {e}"))?;
    crate::build::validate_cargo_lock_sources(&lock)?;
    let archives = prepared.0.join("archives");
    // td-feed publishes archives. Verify private copies before extraction.
    let vendor = vendored_set(root, destination);
    let want = crate::cargo_lock::parse_lock_checksums(&lock);
    let staged = match crates {
        // Both local TLS consumers can have a lock with no archives.
        _ if want.is_empty()
            && matches!(destination, "td-net" | "td-crypto")
            && lock.lines().any(|line| {
                line.strip_prefix("name = \"")
                    .and_then(|name| name.strip_suffix('"'))
                    == Some(destination)
            })
            && lock.lines().any(|line| line == "name = \"td-tls\"") =>
        {
            Ok(0)
        }
        _ if want.is_empty() => Err("its lock names nothing from outside".into()),
        Crates::Any(shared) => {
            let dirs = [vendor.as_path(), shared.unwrap_or(&vendor)];
            crate::stage_locked_crates(&dirs, &lock, &want, &archives)
        }
        Crates::Set if vendor_is_complete(root, destination, Some(lock_path)) => {
            crate::stage_verified_vendor(&vendor, &lock, &archives, false)
        }
        Crates::Set => Err("it is not marked whole for this lock".into()),
    };
    staged.map_err(|e| {
        format!(
            "{destination} vendor is incomplete or stale ({e}); prepare its locked sources first"
        )
    })?;
    let sources = prepared.directory();
    std::fs::create_dir(&sources).map_err(|e| format!("create native Cargo sources: {e}"))?;
    for (index, (name, version, checksum)) in want.iter().enumerate() {
        let nv = format!("{name}-{version}");
        let unpack = prepared.0.join(format!("unpack-{index}"));
        std::fs::create_dir(&unpack).map_err(|e| format!("create crate unpack directory: {e}"))?;
        crate::tar::extract_tar_gz(&archives.join(format!("{nv}.crate")), &unpack)?;
        let package = unpack.join(&nv);
        let entries = std::fs::read_dir(&unpack)
            .map_err(|e| format!("inspect unpacked crate {nv}: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("read unpacked crate {nv}: {e}"))?;
        if entries.len() != 1
            || !std::fs::symlink_metadata(&package)
                .map(|m| m.is_dir())
                .unwrap_or(false)
        {
            return Err(format!(
                "crate {nv} must unpack to exactly its own directory"
            ));
        }
        let checksum_path = package.join(".cargo-checksum.json");
        // Never follow an archive-provided checksum symlink.
        match std::fs::remove_file(&checksum_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("replace crate {nv} checksum: {e}")),
        }
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&checksum_path)
            .map_err(|e| format!("create crate {nv} checksum: {e}"))?;
        write!(file, "{{\"files\":{{}},\"package\":\"{checksum}\"}}")
            .map_err(|e| format!("write crate {nv} checksum: {e}"))?;
        std::fs::rename(&package, sources.join(&nv))
            .map_err(|e| format!("publish private crate {nv}: {e}"))?;
    }
    Ok(prepared)
}

/// Keep Cargo's source identity stable without trusting a persisted digest.
/// Reconstruct from lock-verified archives, then compare the complete cached
/// tree before reuse. Same-UID concurrent mutation is not an isolation boundary.
pub(crate) fn prepare_native_vendor(root: &Path) -> Result<PathBuf, String> {
    prepare_vendor(root, extract_native_vendor(root)?)
}

/// Whether a host test finds each crate `lock` names, or what it lacks.
pub(crate) fn crates_at_hand(root: &Path, dest: &str, lock: &str) -> Result<(), String> {
    extract_vendor(root, dest, lock).map(drop)
}

/// The vendored set by itself: a snapshot carries it to a worker, and none of
/// this host's own copies.
pub(crate) fn verify_vendored_set(root: &Path, dest: &str, lock: &str) -> Result<(), String> {
    extract_locked(root, dest, lock, Crates::Set).map(drop)
}

/// Point Cargo only at the sources reconstructed from td-net's locked archives.
pub(crate) fn configure_net_vendor(
    admission: &td_engine::allocation::Alloc,
    root: &Path,
    cargo: &mut Command,
) -> Result<(), String> {
    let sources = prepare_native_vendor(root)?.canonicalize().map_err(|e| {
        td_engine::allocation::format_in(admission, format_args!("resolve native vendor: {e}"))
            .unwrap_or_default()
    })?;
    configure_sources(admission, &sources, cargo)
}

fn configure_sources(
    admission: &td_engine::allocation::Alloc,
    sources: &Path,
    cargo: &mut Command,
) -> Result<(), String> {
    let path = sources.to_str().ok_or_else(|| {
        td_engine::allocation::string_in(admission, "native vendor path is not UTF-8")
            .unwrap_or_default()
    })?;
    let quoted = td_engine::json::Quoted(path);
    const PREFIX: &str = "source.td-vendor.directory=";
    let length = quoted
        .encoded_len()
        .and_then(|n| n.checked_add(PREFIX.len()))
        .ok_or_else(String::new)?;
    let mut config = String::new();
    td_engine::allocation::reserve_string_in(admission, &mut config, length)
        .map_err(|_| String::new())?;
    td_engine::allocation::write_fmt_in(admission, &mut config, format_args!("{PREFIX}{quoted}"))
        .map_err(|_| String::new())?;
    cargo.args([
        "--config",
        "source.crates-io.replace-with=\"td-vendor\"",
        "--config",
        &config,
    ]);
    Ok(())
}

pub(crate) fn prepare_crypto_vendor(root: &Path) -> Result<PathBuf, String> {
    prepare_vendor(
        root,
        extract_vendor(root, "td-crypto", "td-crypto/Cargo.lock")?,
    )
}

fn prepare_vendor(root: &Path, prepared: NativeVendor) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let sources = prepared.directory();
    let digest = crate::sandbox::nar_hash_of(&sources)
        .map_err(|e| format!("hash verified native Cargo sources: {e}"))?;
    let digest = digest
        .strip_prefix("sha256:")
        .ok_or("native Cargo sources digest has no SHA-256 prefix")?;
    let cache = root.join(".td-build-cache/native-vendor");
    match std::fs::DirBuilder::new().mode(0o700).create(&cache) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create native Cargo cache: {e}")),
    }
    if !std::fs::symlink_metadata(&cache)
        .map_err(|e| format!("inspect native Cargo cache: {e}"))?
        .is_dir()
    {
        return Err("native Cargo cache must be a directory, not a symlink".into());
    }
    let destination = cache.join(digest);
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A competing publisher may win; only an identical complete tree
            // below can turn that rename failure into success.
            if let Err(e) = std::fs::rename(&sources, &destination) {
                if !destination.exists() {
                    return Err(format!("publish native Cargo cache: {e}"));
                }
            }
        }
        Err(e) => return Err(format!("inspect cached native Cargo sources: {e}")),
    }
    let actual = crate::sandbox::nar_hash_of(&destination)
        .map_err(|e| format!("verify cached native Cargo sources: {e}"))?;
    if actual.strip_prefix("sha256:") != Some(digest) {
        return Err(format!(
            "cached native Cargo sources differ from verified archives: {}; remove this cache entry and retry",
            destination.display()
        ));
    }
    Ok(destination)
}

/// Build the network preparation helper with the provisioned toolchain.
/// Only net/td-net is supported; both callers pin these arguments.
/// td uses its native GNU target; other hosts use musl and its bundled linker.
/// Both require an empty ELF startup closure before returning a helper. Static
/// GNU linkage does not rule out libc loading NSS modules during name lookup;
/// these helpers run on the build host, with its matching libc runtime.
///
/// Explicit --target keeps static target flags off host build scripts and proc
/// macros. Pin the compiler, C tools, wrappers, linker and highest-precedence
/// encoded flags so ambient Cargo settings cannot replace the selected tools.
/// Every cc-rs target spelling is pinned because target-specific settings take
/// precedence over plain CC/AR. Failure is reported before the caller's existing
/// fallback; a dynamically linked helper is never returned.
pub(crate) fn host_cargo_bin(
    admission: &td_engine::allocation::Alloc,
    root: &Path,
    dir: &str,
    bin: &str,
    deadline: Option<Instant>,
) -> Option<PathBuf> {
    let penv = crate::stage0::ProvisionEnv::from_env(root);
    let rustpath = match crate::stage0::provision_rust(&penv) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "td-builder check: static {bin}: no rust toolchain ({e}) — skipping host build"
            );
            return None;
        }
    };
    let ccpath = match crate::stage0::provision_c_compiler(&penv) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("td-builder check: static {bin}: no C toolchain ({e}) — skipping host build");
            return None;
        }
    };
    let Some(cargo) = find_in_frags(&rustpath, "cargo") else {
        eprintln!("td-builder check: static {bin}: no cargo on the provisioned rust toolchain — skipping host build");
        return None;
    };
    let Some(rustc) = find_in_frags(&rustpath, "rustc") else {
        eprintln!("td-builder check: static {bin}: no rustc on the provisioned rust toolchain — skipping host build");
        return None;
    };
    let Some(cc) = crate::stage0::host_c_compiler(&ccpath) else {
        eprintln!("td-builder check: static {bin}: no cc/gcc on the provisioned C toolchain — skipping host build");
        return None;
    };
    let Some(ar) = find_in_frags(&ccpath, "ar") else {
        eprintln!("td-builder check: static {bin}: no ar on the provisioned C toolchain — skipping host build");
        return None;
    };

    // Host triple (`rustc -vV`'s `host:` line): the triple cargo compiles the host
    // build scripts / proc-macros for — those link with the provisioned cc.
    let host_triple = match crate::stage0::rustc_host_triple(&rustc) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("td-builder check: static {bin}: {e} — skipping host build");
            return None;
        }
    };
    let target = crate::stage0::control_plane_target(&penv);
    // Target artifacts get static flags; host build scripts use the C linker.
    let host_linker_var = crate::stage0::target_linker_var(&host_triple);
    let encoded_rustflags = match crate::stage0::control_plane_flags(&penv, &cc) {
        Ok(flags) => flags,
        Err(error) => {
            eprintln!("td-builder check: static {bin}: {error} — skipping host build");
            return None;
        }
    };
    // Pin every cc-rs spelling, including target-specific overrides.
    let target_us = target.replace('-', "_");
    let cc_target = format!("CC_{target}");
    let cc_target_us = format!("CC_{target_us}");
    let ar_target = format!("AR_{target}");
    let ar_target_us = format!("AR_{target_us}");
    let ambient_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{rustpath}:{ccpath}:{ambient_path}");

    let mut command = Command::new(&cargo);
    command
        .args(["build", "--release", "--quiet", "--target", target])
        .current_dir(root.join(dir))
        .env("CARGO_TARGET_DIR", root.join(dir).join("target"))
        .env("PATH", &new_path)
        // Pin the compiler itself: an inherited RUSTC would build with a
        // different rustc than the one we read the triple from, and an inherited
        // RUSTC_WRAPPER (e.g. sccache) would interpose on the control-plane build.
        // Set the wrappers to "" (not env_remove): an ABSENT var lets cargo fall
        // back to a `.cargo/config.toml` `build.rustc-wrapper`, whereas an empty
        // value means "no wrapper" regardless of config (Agy review, PR #534).
        .env("RUSTC", &rustc)
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CC", &cc)
        .env("HOST_CC", &cc)
        .env("TARGET_CC", &cc)
        .env(&cc_target, &cc)
        .env(&cc_target_us, &cc)
        .env("AR", &ar)
        .env("HOST_AR", &ar)
        .env("TARGET_AR", &ar)
        .env(&ar_target, &ar)
        .env(&ar_target_us, &ar)
        .env(&host_linker_var, &cc)
        .env("CARGO_ENCODED_RUSTFLAGS", &encoded_rustflags)
        .stdin(Stdio::null());
    if penv.native_td {
        command.args(["--offline", "--frozen"]);
        if let Err(e) = configure_net_vendor(admission, root, &mut command) {
            eprintln!("td-builder check: static {bin}: {e}");
            return None;
        }
    }
    arm_check_child(&mut command);
    let child = command.spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "td-builder check: static {bin}: cannot spawn cargo ({e}) — skipping host build"
            );
            return None;
        }
    };
    if !wait_with_deadline(&mut child, deadline) {
        return None;
    }
    let p = root
        .join(dir)
        .join("target")
        .join(target)
        .join("release")
        .join(bin);
    if !p.is_file() {
        return None;
    }
    // Fail closed on a non-static result rather than hand a dynamic control-plane
    // binary to the warm (re #469).
    if let Err(e) = crate::elf::assert_static(&p) {
        eprintln!(
            "td-builder check: static {bin}: host build produced a non-static binary ({e}) — skipping"
        );
        return None;
    }
    Some(p)
}

/// The host td-net multicall itself (no applet link): the `provision-net` verb's
/// resolver, so a caller outside this binary — the evaluator's interactive source
/// warm — gets the SAME statically linked build the prelude uses rather than a
/// second copy of it. Applet dispatch is by argv there (`td-net feed …`), which is
/// why this returns the multicall and `host_net_applet` returns a link.
pub(crate) fn host_td_net(root: &Path) -> Option<PathBuf> {
    deployed_net_applet(root, "td-feed")
        .and_then(|applet| applet.canonicalize().ok())
        .or_else(|| {
            host_cargo_bin(
                &td_engine::allocation::Alloc::UNLIMITED,
                root,
                "net",
                "td-net",
                None,
            )
        })
}

/// The deployed td-net applet `name` on a td host: `host_cargo_bin` asks for
/// a C toolchain and its `cc` is td-link, so /bin's link to the image's
/// target-built multicall stands in. It is the deployed commit's td-net,
/// not the checkout's, so a checkout needing a newer td-feed verb fails in
/// that verb. None elsewhere, so a host with C builds net/. net/ compiles no C
/// itself, so this could go once a native build is proven on a td host: this
/// is how such a host reaches its next update, and only the integration tier runs it.
pub(crate) fn deployed_net_applet(root: &Path, name: &str) -> Option<PathBuf> {
    deployed_applet(&crate::stage0::ProvisionEnv::from_env(root), name)
}

fn deployed_applet(penv: &crate::stage0::ProvisionEnv, name: &str) -> Option<PathBuf> {
    if !penv.native_td
        || !matches!(
            crate::stage0::provision_c_compiler(penv),
            Err(crate::stage0::ProvisionErr::Unavailable(_))
        )
    {
        return None;
    }
    let applet = crate::stage0::find_in_path(&penv.search_path, name)?;
    let multicall = applet.canonicalize().ok()?;
    if multicall.file_name()? != "td-net" {
        return None;
    }
    static NOTE: std::sync::Once = std::sync::Once::new();
    NOTE.call_once(|| {
        eprintln!(
            "td-builder: the native net/ build needs a C toolchain, absent here; using the deployed {} \
             (the image's commit, not this checkout's)",
            multicall.display()
        )
    });
    Some(applet)
}

/// Wait for a warm child under an optional deadline: block when there is
/// none; past it (or on a wait error), kill the child and report failure —
/// a killed child is a failed warm step, never a failed check.
pub(crate) fn wait_with_deadline(
    child: &mut std::process::Child,
    deadline: Option<Instant>,
) -> bool {
    let Some(d) = deadline else {
        return child.wait().map(|st| st.success()).unwrap_or(false);
    };
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if Instant::now() >= d => {
                let _ = crate::sys::kill_child_recorded(
                    child,
                    "the warm step outlived its deadline (check-loop warm)",
                );
                let _ = child.wait();
                return false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = crate::sys::kill_child_recorded(
                    child,
                    &format!("waiting for the warm step failed: {e} (check-loop warm)"),
                );
                let _ = child.wait();
                return false;
            }
        }
    }
}

pub(crate) fn arm_check_child(cmd: &mut Command) {
    // Every child spawned before the final gate sandbox must die when this
    // hosted runner dies. PR_SET_PDEATHSIG is reset across fork, so arming only
    // the runner in check_host is not enough for provisioning and warm tools.
    crate::sandbox::die_with_parent(cmd);
}

#[cfg(test)]
mod deployed_applet_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn exec(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_td_host_without_c_uses_the_deployed_multicall() {
        let d = crate::test_temp::TempDir::new("deployed-applet").unwrap();
        let bin = d.join("bin");
        exec(&d.join("store/td-link/bin/td-link"));
        exec(&d.join("store/td-net/bin/td-net"));
        std::fs::create_dir_all(&bin).unwrap();
        symlink(d.join("store/td-link/bin/td-link"), bin.join("cc")).unwrap();
        symlink(d.join("store/td-net/bin/td-net"), bin.join("td-feed")).unwrap();
        let mut penv = crate::stage0::ProvisionEnv {
            rust_home: None,
            cc_home: None,
            rust_version: "1.101.0".to_string(),
            search_path: bin.to_string_lossy().into_owned(),
            native_td: true,
            has_usr: false,
            stage0_target: None,
        };
        assert_eq!(deployed_applet(&penv, "td-feed"), Some(bin.join("td-feed")));
        // A td system with a runtime's /usr is refused, not served.
        penv.has_usr = true;
        assert_eq!(deployed_applet(&penv, "td-feed"), None);
        penv.has_usr = false;
        // Only the multicall stands in for an applet.
        exec(&bin.join("td-other"));
        assert_eq!(deployed_applet(&penv, "td-other"), None);
        // Off td, or with a C compiler, net/ builds instead.
        penv.native_td = false;
        assert_eq!(deployed_applet(&penv, "td-feed"), None);
        penv.native_td = true;
        std::fs::remove_file(bin.join("cc")).unwrap();
        exec(&bin.join("cc"));
        assert_eq!(deployed_applet(&penv, "td-feed"), None);
    }
}

#[cfg(test)]
mod native_vendor_tests {
    use super::*;
    use std::fs;

    fn archive() -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, data) in [
            (
                "tinydep-0.1.0/Cargo.toml",
                "[package]\nname = \"tinydep\"\nversion = \"0.1.0\"\n",
            ),
            ("tinydep-0.1.0/src/lib.rs", "pub fn value() -> u8 { 7 }\n"),
        ] {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..108].copy_from_slice(b"0000644\0");
            header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
            header[148..156].fill(b' ');
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            tar.extend_from_slice(&header);
            tar.extend_from_slice(data.as_bytes());
            tar.resize(tar.len().div_ceil(512) * 512, 0);
        }
        tar.resize(tar.len() + 1024, 0);
        let len = u16::try_from(tar.len()).unwrap();
        let mut gzip = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255, 1];
        gzip.extend_from_slice(&len.to_le_bytes());
        gzip.extend_from_slice(&(!len).to_le_bytes());
        gzip.extend_from_slice(&tar);
        gzip.extend_from_slice(&crate::crc32::crc32(&tar).to_le_bytes());
        gzip.extend_from_slice(&(tar.len() as u32).to_le_bytes());
        gzip
    }

    fn fixture(tag: &str) -> crate::test_temp::TempDir {
        let root = crate::test_temp::TempDir::new(tag).unwrap();
        let vendor = root.join(".td-build-cache/crate-vendor/td-net/vendor");
        fs::create_dir_all(&vendor).unwrap();
        fs::create_dir_all(root.join("net/src")).unwrap();
        fs::write(vendor.join("tinydep-0.1.0.crate"), archive()).unwrap();
        let checksum = crate::sha256::sha256_file(&vendor.join("tinydep-0.1.0.crate")).unwrap();
        fs::write(root.join("net/Cargo.toml"), "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\n[dependencies]\ntinydep = \"=0.1.0\"\n[workspace]\n").unwrap();
        fs::write(
            root.join("net/src/lib.rs"),
            "pub fn value() -> u8 { tinydep::value() }\n",
        )
        .unwrap();
        let lock = format!("version = 4\n\n[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\ndependencies = [\"tinydep\"]\n\n[[package]]\nname = \"tinydep\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{checksum}\"\n");
        fs::write(root.join("net/Cargo.lock"), lock).unwrap();
        let lock_digest = crate::sha256::sha256_file(&root.join("net/Cargo.lock")).unwrap();
        fs::write(vendor.join(".warm-complete"), format!("{lock_digest}\n1\n")).unwrap();
        root
    }

    #[test]
    fn native_net_test_runs_offline_and_refuses_damaged_archives() {
        let root = fixture("net test's vendor");
        fs::write(
            root.join("net/src/lib.rs"),
            r#"
            #[test]
            fn dependency_and_trusted_root() {
                assert_eq!(tinydep::value(), 7);
                assert_eq!(env!("TD_TEST_TRUSTED_ROOT"), "1");
            }
        "#,
        )
        .unwrap();

        let output =
            crate::affected::net_test_cargo(&td_engine::allocation::Alloc::UNLIMITED, &root, true)
                .unwrap()
                .env("CARGO_HOME", root.join("cargo-home"))
                .env("CARGO_TARGET_DIR", root.join("target"))
                .env("TD_TEST_TRUSTED_ROOT", "overridden")
                .output()
                .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));

        fs::write(
            root.join(".td-build-cache/crate-vendor/td-net/vendor/tinydep-0.1.0.crate"),
            b"corrupt",
        )
        .unwrap();
        assert!(crate::affected::net_test_cargo(
            &td_engine::allocation::Alloc::UNLIMITED,
            &root,
            true
        )
        .unwrap_err()
        .contains("committed-lock"));
        assert!(crate::affected::net_test_cargo(
            &td_engine::allocation::Alloc::UNLIMITED,
            &root,
            false
        )
        .is_ok());
    }

    #[test]
    fn refused_vendor_quoting_leaves_the_command_untouched() {
        use td_engine::allocation::Alloc;
        {
            let path = Path::new("/cache/a' \"quoted\"\\dir\t\u{e}/é");
            use std::os::unix::ffi::OsStrExt;
            let mut cmd = Command::new("cargo");
            cmd.arg("test");
            assert!(configure_sources(&Alloc::new(0), path, &mut cmd)
                .unwrap_err()
                .is_empty());
            let invalid = Path::new(std::ffi::OsStr::from_bytes(b"/\xff"));
            for (limit, expected) in [(0, ""), (1, "native vendor path is not UTF-8")] {
                assert_eq!(
                    configure_sources(&Alloc::new(limit), invalid, &mut cmd).unwrap_err(),
                    expected
                );
                assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["test"]);
            }
            configure_sources(&Alloc::new(1), path, &mut cmd).unwrap();
            assert_eq!(
                cmd.get_args().collect::<Vec<_>>(),
                [
                    "test",
                    "--config",
                    "source.crates-io.replace-with=\"td-vendor\"",
                    "--config",
                    r#"source.td-vendor.directory="/cache/a' \"quoted\"\\dir\t\u000e/é""#,
                ]
            );
        }
    }

    /// The lock changed after its set was prepared.
    #[test]
    fn a_set_of_another_lock_serves_by_its_checksums() {
        let fixture = fixture("moved lock");
        let lock = fixture.join("net/Cargo.lock");
        let vendor = fixture.join(".td-build-cache/crate-vendor/td-net/vendor");
        let shared = fixture.join("crates");
        let from = Crates::Any(Some(&shared));
        let extract = || extract_locked(&fixture, "td-net", "net/Cargo.lock", from);
        let text = fs::read_to_string(&lock).unwrap();
        let local = "\n[[package]]\nname = \"sibling\"\nversion = \"0.1.0\"\n";
        fs::write(&lock, text + local).unwrap();
        // One crate it no longer names stays behind.
        fs::write(vendor.join("dropped-1.0.0.crate"), "x").unwrap();
        let prepared = extract().unwrap();
        let mut names = fs::read_dir(prepared.directory()).unwrap();
        assert_eq!(names.next().unwrap().unwrap().file_name(), "tinydep-0.1.0");
        assert!(names.next().is_none());
        // One it names anew is the host's copy, if that is the pinned one.
        fs::create_dir(&shared).unwrap();
        fs::rename(
            vendor.join("tinydep-0.1.0.crate"),
            shared.join("tinydep-0.1.0.crate"),
        )
        .unwrap();
        assert!(extract().is_ok());
        fs::write(shared.join("tinydep-0.1.0.crate"), "corrupt").unwrap();
        assert!(extract().err().unwrap().contains("committed-lock"));
        fs::remove_file(shared.join("tinydep-0.1.0.crate")).unwrap();
        assert!(extract().err().unwrap().contains("incomplete or stale"));
    }

    /// No set is prepared here, nor anything else.
    #[test]
    fn a_fresh_tree_is_served_from_the_hosts_copies() {
        let fixture = fixture("fresh tree");
        let shared = fixture.join("crates");
        let cache = fixture.join(".td-build-cache");
        fs::rename(cache.join("crate-vendor/td-net/vendor"), &shared).unwrap();
        fs::remove_dir_all(&cache).unwrap();
        let from = Crates::Any(Some(&shared));
        assert!(extract_locked(&fixture, "td-net", "net/Cargo.lock", from).is_ok());
    }

    /// The way of `net-test`, the crypto legs and `cargo-test`.
    #[test]
    fn no_crate_at_hand_is_fetched_for_a_host_test() {
        const CHILD: &str = "TD_TEST_HOST_CRATES";
        if let Some(root) = std::env::var_os(CHILD) {
            return host_crates_served(Path::new(&root));
        }
        let fixture = fixture("host crates");
        let set = |name| vendored_set(&fixture, name);
        fs::create_dir_all(set("td-crypto")).unwrap();
        fs::create_dir(fixture.join("td-crypto")).unwrap();
        for file in [".warm-complete", "tinydep-0.1.0.crate"] {
            fs::copy(set("td-net").join(file), set("td-crypto").join(file)).unwrap();
        }
        fs::copy(
            fixture.join("net/Cargo.lock"),
            fixture.join("td-crypto/Cargo.lock"),
        )
        .unwrap();
        // The host's copies are its home's, so the rest runs with another.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host_bin::native_vendor_tests::no_crate_at_hand_is_fetched_for_a_host_test",
            ])
            .env(CHILD, &*fixture)
            .env("HOME", fixture.join("home"))
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
    }

    fn host_crates_served(root: &Path) {
        type Prepare = fn(&Path) -> Result<PathBuf, String>;
        let crates: [(&str, &str, Prepare); 2] = [
            ("td-net", "net/Cargo.lock", prepare_native_vendor),
            ("td-crypto", "td-crypto/Cargo.lock", prepare_crypto_vendor),
        ];
        let warmed = std::cell::Cell::new(0);
        let ready = |dest, lock| {
            crate::check_loop::host_crates(root, dest, lock, |_| {
                warmed.set(warmed.get() + 1);
                Err("warmed".into())
            })
        };
        // Each lock moves by a path crate after its set was prepared.
        for (dest, lock, prepare) in crates {
            let path = root.join(lock);
            let text = fs::read_to_string(&path).unwrap();
            let local = "\n[[package]]\nname = \"sibling\"\nversion = \"0.1.0\"\n";
            fs::write(&path, text + local).unwrap();
            assert!(!vendor_is_complete(root, dest, Some(lock)));
            ready(dest, lock).unwrap();
            assert!(prepare(root).unwrap().join("tinydep-0.1.0").is_dir());
        }
        // Then nothing is prepared, and only the host has a copy.
        let shared = root.join("home/.td/crates");
        let cache = root.join(".td-build-cache");
        fs::create_dir_all(shared.parent().unwrap()).unwrap();
        fs::rename(vendored_set(root, "td-net"), &shared).unwrap();
        for (dest, lock, prepare) in crates {
            fs::remove_dir_all(&cache).unwrap();
            ready(dest, lock).unwrap();
            fs::remove_dir_all(&cache).unwrap();
            assert!(prepare(root).unwrap().join("tinydep-0.1.0").is_dir());
        }
        assert_eq!(warmed.get(), 0);
        // The pins of the crypto crates are judged before any crate is.
        let refused = crate::check_loop::host_crypto_crates(root).unwrap_err();
        assert_eq!(
            refused,
            crate::crypto_build::validate(root, "td-crypto").unwrap_err()
        );
        // A crate that is truly missing is fetched, and a refusal is told.
        fs::remove_dir_all(&shared).unwrap();
        for (dest, lock, prepare) in crates {
            assert_eq!(ready(dest, lock).unwrap_err(), "warmed");
            assert!(prepare(root).is_err());
        }
        assert_eq!(warmed.get(), 2);
    }

    /// What `warm-native` vouches for is copied without the host's copies.
    #[test]
    fn a_snapshots_set_stands_on_its_own() {
        let fixture = fixture("snapshot");
        let lock = fixture.join("net/Cargo.lock");
        let vendor = fixture.join(".td-build-cache/crate-vendor/td-net/vendor");
        let verify = || verify_vendored_set(&fixture, "td-net", "net/Cargo.lock");
        verify().unwrap();
        let extra = vendor.join("dropped-1.0.0.crate");
        fs::write(&extra, "x").unwrap();
        assert!(verify().unwrap_err().contains("is not pinned"));
        let warmed = crate::check_loop::warm_native(&fixture);
        assert!(warmed.unwrap_err().contains("is not pinned"));
        fs::remove_file(&extra).unwrap();
        let text = fs::read_to_string(&lock).unwrap();
        fs::write(&lock, format!("{text}\n")).unwrap();
        assert!(verify().unwrap_err().contains("not marked whole"));
        fs::write(&lock, text).unwrap();
        verify().unwrap();
        fs::remove_file(vendor.join("tinydep-0.1.0.crate")).unwrap();
        assert!(verify().unwrap_err().contains("is missing"));
    }

    #[test]
    fn native_crypto_vendor_uses_its_own_lock_and_rejects_tampering() {
        let fixture = fixture("crypto");
        assert!(prepare_crypto_vendor(&fixture).is_err());
        fs::rename(fixture.join("net"), fixture.join("td-crypto")).unwrap();
        fs::rename(
            fixture.join(".td-build-cache/crate-vendor/td-net"),
            fixture.join(".td-build-cache/crate-vendor/td-crypto"),
        )
        .unwrap();
        let prepared = prepare_crypto_vendor(&fixture).unwrap();
        assert!(prepared.join("tinydep-0.1.0/src/lib.rs").is_file());
        assert!(prepare_native_vendor(&fixture).is_err());
        fs::write(prepared.join("tinydep-0.1.0/src/lib.rs"), "changed").unwrap();
        assert!(prepare_crypto_vendor(&fixture).is_err());
        fs::remove_dir_all(prepared).unwrap();
        let archive =
            fixture.join(".td-build-cache/crate-vendor/td-crypto/vendor/tinydep-0.1.0.crate");
        fs::write(&archive, "corrupt").unwrap();
        assert!(prepare_crypto_vendor(&fixture).is_err());
        fs::remove_file(archive).unwrap();
        assert!(prepare_crypto_vendor(&fixture).is_err());
        let local = "version = 4\n\n[[package]]\nname = \"td-crypto\"\nversion = \"0.1.0\"\n";
        let lock = fixture.join("td-crypto/Cargo.lock");
        fs::write(&lock, local).unwrap();
        let refused = prepare_crypto_vendor(&fixture).unwrap_err();
        assert!(refused.contains("nothing from outside"), "{refused}");
        let local = format!("{local}\n[[package]]\nname = \"td-tls\"\nversion = \"0.1.0\"\n");
        fs::write(&lock, &local).unwrap();
        fs::create_dir(fixture.join("net")).unwrap();
        fs::write(fixture.join("net/Cargo.lock"), &local).unwrap();
        assert!(prepare_native_vendor(&fixture).is_err());
        let local_net = local.replace("td-crypto", "td-net");
        fs::write(fixture.join("net/Cargo.lock"), local_net).unwrap();
        let native = prepare_native_vendor(&fixture).unwrap();
        assert_eq!(fs::read_dir(native).unwrap().count(), 0);
        let prepared = prepare_crypto_vendor(&fixture).unwrap();
        assert_eq!(fs::read_dir(&prepared).unwrap().count(), 0);
        fs::write(prepared.join("smuggled"), "").unwrap();
        assert!(prepare_crypto_vendor(&fixture).is_err());
    }

    #[test]
    fn prepared_archives_resolve_in_cargo_offline_and_cleanup() {
        let fixture = fixture("resolve");
        let prepared = extract_native_vendor(&fixture).unwrap();
        let path = prepared.directory();
        assert!(path.join("tinydep-0.1.0/src/lib.rs").is_file());
        let cargo_home = fixture.join("cargo-home");
        fs::create_dir(&cargo_home).unwrap();
        let directory = td_engine::json::Json::Str(path.to_str().unwrap().into()).to_json_string();
        let output = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args([
                "metadata",
                "--offline",
                "--frozen",
                "--format-version=1",
                "--config",
                "source.crates-io.replace-with=\"td-vendor\"",
                "--config",
                &format!("source.td-vendor.directory={directory}"),
            ])
            .current_dir(fixture.join("net"))
            .env("CARGO_HOME", cargo_home)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("tinydep"));
        drop(prepared);
        assert!(!path.exists());
    }

    #[test]
    fn stable_verified_sources_keep_cargo_dependencies_fresh() {
        let fixture = fixture("fresh");
        let first = prepare_native_vendor(&fixture).unwrap();
        let build = |sources: &Path| {
            let directory =
                td_engine::json::Json::Str(sources.to_str().unwrap().into()).to_json_string();
            let output = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
                .args([
                    "build",
                    "--offline",
                    "--frozen",
                    "--verbose",
                    "--config",
                    "source.crates-io.replace-with=\"td-vendor\"",
                    "--config",
                    &format!("source.td-vendor.directory={directory}"),
                ])
                .current_dir(fixture.join("net"))
                .env("CARGO_HOME", fixture.join("cargo-home"))
                .env("CARGO_TARGET_DIR", fixture.join("target"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stderr).unwrap()
        };
        assert!(build(&first).contains("Compiling tinydep"));
        let source = first.join("tinydep-0.1.0/src/lib.rs");
        let before = fs::metadata(&source).unwrap().modified().unwrap();
        let second = prepare_native_vendor(&fixture).unwrap();
        assert_eq!(first, second);
        assert_eq!(before, fs::metadata(&source).unwrap().modified().unwrap());
        assert!(build(&second).contains("Fresh tinydep"));
        fs::write(
            fixture.join("net/src/lib.rs"),
            "pub fn value() -> u8 { tinydep::value() + 1 }\n",
        )
        .unwrap();
        let changed = build(&second);
        assert!(changed.contains("Compiling consumer"));
        assert!(changed.contains("Fresh tinydep"));
    }

    #[test]
    fn stable_cache_never_authenticates_corrupt_archives_or_sources() {
        let fixture = fixture("corrupt-cache");
        let sources = prepare_native_vendor(&fixture).unwrap();
        let archive_path =
            fixture.join(".td-build-cache/crate-vendor/td-net/vendor/tinydep-0.1.0.crate");
        fs::write(&archive_path, b"corrupt").unwrap();
        assert!(prepare_native_vendor(&fixture)
            .unwrap_err()
            .contains("committed-lock"));
        fs::write(&archive_path, archive()).unwrap();
        fs::write(sources.join("tinydep-0.1.0/src/lib.rs"), "corrupt").unwrap();
        assert!(prepare_native_vendor(&fixture)
            .unwrap_err()
            .contains("differ from verified"));
        fs::remove_dir_all(&sources).unwrap();
        assert_eq!(prepare_native_vendor(&fixture).unwrap(), sources);
        fs::write(sources.join("extra"), "corrupt").unwrap();
        assert!(prepare_native_vendor(&fixture).is_err());
        fs::remove_dir_all(&sources).unwrap();
        std::os::unix::fs::symlink(fixture.join("net"), &sources).unwrap();
        assert!(prepare_native_vendor(&fixture).is_err());
    }

    #[test]
    fn concurrent_preparations_publish_one_complete_tree() {
        let fixture = fixture("concurrent");
        let first_root = fixture.to_path_buf();
        let second_root = fixture.to_path_buf();
        let first = std::thread::spawn(move || prepare_native_vendor(&first_root));
        let second = std::thread::spawn(move || prepare_native_vendor(&second_root));
        assert_eq!(
            first.join().unwrap().unwrap(),
            second.join().unwrap().unwrap()
        );
    }

    #[test]
    fn prepared_archives_refuse_missing_and_tampered_inputs() {
        let fixture = fixture("refusals");
        let vendor = fixture.join(".td-build-cache/crate-vendor/td-net/vendor");
        let archive_path = vendor.join("tinydep-0.1.0.crate");
        fs::write(&archive_path, b"tampered").unwrap();
        assert!(prepare_native_vendor(&fixture)
            .err()
            .unwrap()
            .contains("committed-lock"));
        fs::remove_file(&archive_path).unwrap();
        assert!(prepare_native_vendor(&fixture).is_err());
        assert!(fs::read_dir(fixture.join(".td-build-cache"))
            .unwrap()
            .all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("native-vendor-")));
    }
}
