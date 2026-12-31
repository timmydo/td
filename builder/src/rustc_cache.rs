//! Compiled td libraries for the Cargo preflights (`BUILD-CACHE.md`,
//! "Compiled libraries"), shared by a host's worktrees, or in forge mode by
//! the crates of one run.
//!
//! Cargo runs this binary as its `RUSTC_WRAPPER`. Cargo names a path crate
//! by its absolute path, so its own artifacts never move between worktrees;
//! here a library is keyed on what the compiler read instead. Anything not
//! understood runs the compiler exactly as Cargo asked, and only a clean
//! compile is kept. Engine-side with `host_bin.rs`, which sets it up: a
//! crate leg's pass rests on it.

use crate::sha256::{hex_digest, reader_digest, to_base16};
use std::borrow::Cow;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime};
use td_engine::allocation::{self, Alloc};

/// The cache directory, and the checkout whose libraries it may answer.
const DIR_ENV: &str = "TD_RUSTC_CACHE";
const ROOT_ENV: &str = "TD_RUSTC_CACHE_ROOT";

/// An entry unused this long is collected, and the oldest beyond the size.
const IDLE: Duration = Duration::from_secs(3 * 24 * 60 * 60);
const MAX_BYTES: u64 = 8 << 30;
const SWEEP_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// Stand-ins inside an entry for the checkout, the output directory and
/// Cargo's file name suffix. No path Cargo passes holds a control byte.
const ROOT: &str = "\u{1}R/";
const OUT: &str = "\u{1}O/";
const SUFFIX: &str = "\u{1}S";

fn unlimited() -> Alloc {
    Alloc::UNLIMITED
}

macro_rules! text {
    ($($arg:tt)*) => { allocation::format_in(&unlimited(), format_args!($($arg)*)).ok() };
}

fn swap(text: &str, from: &str, to: &str) -> Option<String> {
    if from.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut parts = text.split(from);
    allocation::push_str_in(&unlimited(), &mut out, parts.next()?).ok()?;
    for part in parts {
        allocation::push_str_in(&unlimited(), &mut out, to).ok()?;
        allocation::push_str_in(&unlimited(), &mut out, part).ok()?;
    }
    Some(out)
}

/// `text` with a stand-in for the directory `dir`, but not for a sibling
/// whose name only starts the same.
fn general(text: &str, dir: &str) -> Option<String> {
    swap(text, &text!("{}/", dir.trim_end_matches('/'))?, ROOT)
}

fn special(text: &str, dir: &str) -> Option<String> {
    swap(text, ROOT, &text!("{}/", dir.trim_end_matches('/'))?)
}

fn file_digest(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    Some(to_base16(&reader_digest(file).ok()?))
}

fn read(path: &Path) -> Option<String> {
    let mut out = String::new();
    let mut file = File::open(path).ok()?;
    let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
    allocation::reserve_string_in(&unlimited(), &mut out, len.checked_add(1)?).ok()?;
    file.read_to_string(&mut out).ok()?;
    Some(out)
}

fn child(base: &Path, name: &str) -> Option<PathBuf> {
    Some(text!("{}/{name}", base.to_str()?.trim_end_matches('/'))?.into())
}

fn private_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.uid() == crate::sys::getuid() && m.mode() & 0o022 == 0)
}

/// Whether libraries may come from the cache at all. A wrapper the caller
/// chose stays theirs, and so does a compiler that is not a rustc; td's own
/// cargo names one that is. TD_CHECK_FULL compiles everything.
fn enabled() -> bool {
    std::env::var_os("TD_CHECK_FULL").is_none()
        && ["RUSTC", "CARGO_BUILD_RUSTC"].iter().all(|key| {
            std::env::var_os(key).is_none_or(|rustc| {
                Path::new(&rustc)
                    .file_name()
                    .is_some_and(|name| name == "rustc")
            })
        })
        && !std::env::var_os("LD_LIBRARY_PATH").is_some_and(|dirs| replaces_compiler(&dirs))
        && ![
            "LD_PRELOAD",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
}

/// Whether a loader path holds compiler libraries, which would run in place
/// of those the key names. Cargo sets one for whatever it runs, without any.
fn replaces_compiler(dirs: &std::ffi::OsStr) -> bool {
    std::env::split_paths(dirs)
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten())
        .any(|entry| {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            name.starts_with(b"librustc_driver") || name.starts_with(b"libLLVM")
        })
}

/// Have a preflight line that is itself a Cargo command take unchanged
/// libraries of `root` from the cache: the host's, or in forge mode only
/// the one this run made. A td-builder verb runs Cargo its own way, under a
/// sysroot or tools of its own.
pub(crate) fn configure(command: &mut Command, root: &Path, script: &str, own: Option<&Path>) {
    detach(command);
    if !script.starts_with("cargo ") || !enabled() {
        return;
    }
    // A unit test's own binary, or one replaced since it started, cannot
    // answer as td-builder.
    let Ok(wrapper) = std::env::current_exe() else {
        return;
    };
    if wrapper.file_name().is_some_and(|name| name == "td-builder") && wrapper.exists() {
        let _ = cache_dir(own).and_then(|dir| configure_in(command, root, &dir, &wrapper));
    }
}

/// Never the host's in forge mode, nor a run's `own` outside it.
fn cache_dir(own: Option<&Path>) -> Option<Cow<'_, Path>> {
    if crate::stage0::forge_mode() {
        return own.map(Cow::Borrowed);
    }
    host_dir(Path::new(&std::env::var_os("HOME")?)).map(Cow::Owned)
}

/// The cache every worktree of the host shares.
fn host_dir(home: &Path) -> Option<PathBuf> {
    if !home.is_absolute() || !private_dir(home) {
        return None;
    }
    let td = child(home, ".td")?;
    let dir = child(&td, "rustc-libs-v1")?;
    for dir in [&td, &dir] {
        let _ = DirBuilder::new().mode(0o700).create(dir);
        private_dir(dir).then_some(())?;
    }
    sweep_when_due(&dir);
    Some(dir)
}

fn configure_in(command: &mut Command, root: &Path, dir: &Path, wrapper: &Path) -> Option<()> {
    let root = fs::canonicalize(root).ok()?;
    let dir = fs::canonicalize(dir).ok()?;
    private_dir(&dir).then_some(())?;
    command
        .env("RUSTC_WRAPPER", wrapper)
        .env(DIR_ENV, dir)
        .env(ROOT_ENV, root);
    Some(())
}

/// The cache of one forge-mode run, which no other run writes or reads: it
/// is made empty when the run's Cargo commands start and goes with them.
pub(crate) struct RunCache(PathBuf);

/// A `RunCache`'s place beside the views of the run's crates.
const RUN_DIR: &str = "forge-rustc-libs";

impl RunCache {
    /// None outside forge mode, where everything must compile, and where
    /// the directory is there already: it may hold another run's work.
    pub(crate) fn create(views: &Path) -> Option<Self> {
        (crate::stage0::forge_mode() && enabled()).then_some(())?;
        let dir = child(views, RUN_DIR)?;
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => Some(Self(dir)),
            Err(error) => {
                eprintln!("td-builder: compiling every library: {RUN_DIR}: {error}");
                None
            }
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.0
    }
}

impl Drop for RunCache {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Keep the cache from a test binary Cargo runs: a test that runs Cargo
/// itself expects a plain environment.
pub(crate) fn detach(command: &mut Command) {
    for key in VARIABLES {
        if sets(key.as_ref()) {
            command.env_remove(key);
        }
    }
}

pub(crate) const VARIABLES: &[&str] = &["RUSTC_WRAPPER", DIR_ENV, ROOT_ENV];

/// Whether this environment's `key` is the cache's, not the caller's.
pub(crate) fn sets(key: &std::ffi::OsStr) -> bool {
    VARIABLES.iter().any(|name| key == *name) && std::env::var_os(DIR_ENV).is_some()
}

/// Answer as Cargo's compiler wrapper when `args` are one: the program
/// Cargo wants run comes first, which no td-builder verb is named like.
/// Whatever is not answered here, the compiler is run for.
pub(crate) fn wrapper(args: &[String]) -> Option<ExitCode> {
    let program = args.get(1)?;
    let name = Path::new(program).file_name()?.to_str()?;
    // Under the cache any other path is still a compiler Cargo was given.
    let path = program.contains('/') && std::env::var_os(DIR_ENV).is_some();
    if !path && !matches!(name, "rustc" | "clippy-driver") {
        return None;
    }
    let rest = args.get(2..)?;
    let answer = || {
        let dir = std::env::var_os(DIR_ENV)?;
        let root = std::env::var_os(ROOT_ENV)?;
        let cwd = std::env::current_dir().ok()?;
        Library::read(program, rest, Path::new(&root), &cwd)?.answer(Path::new(&dir))
    };
    if name == "rustc" {
        if let Some(code) = answer() {
            return Some(code);
        }
    }
    let error = Command::new(program).args(rest).exec();
    eprintln!("td-builder: could not run {program}: {error}");
    Some(ExitCode::FAILURE)
}

/// One library compile of the checkout's, as Cargo asked for it.
struct Library<'a> {
    program: &'a str,
    /// Cargo's arguments without the crate hash it derives from the path.
    args: Vec<&'a str>,
    root: &'a str,
    cwd: &'a Path,
    name: &'a str,
    out: &'a str,
    suffix: &'a str,
    /// The suffix the compiler is given instead: it records its own in the
    /// metadata, and Cargo's differs from checkout to checkout.
    stable: String,
    /// Whether an rlib is written beside the metadata.
    link: bool,
    /// Whether Cargo waits to be told of each file written.
    announce: bool,
    /// Whether it waits for the list of unused dependencies.
    unused: bool,
    key: String,
}

/// The compiler's identity: the program and the driver library it loads,
/// which a toolchain's upgrade replaces. A proxy or a script that picks a
/// toolchain at run time has no driver beside it and is refused.
fn compiler(program: &str) -> Option<String> {
    let executable = |path: PathBuf| {
        let path = fs::canonicalize(path).ok()?;
        let meta = path.metadata().ok()?;
        (meta.is_file() && meta.mode() & 0o111 != 0).then_some(path)
    };
    let path = if program.contains('/') {
        executable(text!("{program}")?.into())?
    } else {
        let dirs = std::env::var_os("PATH")?;
        std::env::split_paths(&dirs)
            .all(|dir| dir.is_absolute())
            .then_some(())?;
        std::env::split_paths(&dirs).find_map(|dir| executable(child(&dir, program)?))?
    };
    let driver = fs::read_dir(child(path.parent()?.parent()?, "lib")?)
        .ok()?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            name.starts_with(b"librustc_driver") && name.ends_with(b".so")
        })
        .map(|entry| entry.path())
        .min()?;
    let mut identity = String::new();
    for path in [&path, &driver] {
        let meta = path.metadata().ok()?;
        let line = text!(
            "{} {} {}.{}\n",
            path.to_str()?,
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec()
        )?;
        allocation::push_str_in(&unlimited(), &mut identity, &line).ok()?;
    }
    Some(identity)
}

/// Variables the compiler obeys without naming them in its dep-info.
const COMPILER_ENV: &[&str] = &[
    "RUSTC_BOOTSTRAP",
    "RUSTC_FORCE_RUSTC_VERSION",
    "SOURCE_DATE_EPOCH",
];

/// Code generation options that change a library only through their text.
/// Any other, such as `incremental` or `save-temps`, writes or reads files.
const CODEGEN: &[&str] = &[
    "codegen-units",
    "debug-assertions",
    "debuginfo",
    "embed-bitcode",
    "force-frame-pointers",
    "force-unwind-tables",
    "link-arg",
    "linker",
    "lto",
    "opt-level",
    "overflow-checks",
    "panic",
    "relocation-model",
    "strip",
    "target-cpu",
    "target-feature",
];

const JOINED: &[&str] = &[
    "--allow=",
    "--cap-lints=",
    "--deny=",
    "--diagnostic-width=",
    "--edition=",
    "--error-format=",
    "--forbid=",
    "--force-warn=",
    "--warn=",
];

/// Take an argument that must be given exactly once.
fn once<'a>(slot: &mut Option<&'a str>, value: &'a str) -> Option<()> {
    slot.is_none().then_some(())?;
    *slot = Some(value);
    Some(())
}

impl<'a> Library<'a> {
    /// None for anything but a library compile spelled the way Cargo
    /// spells one: an argument not known here may write or read a file.
    fn read(program: &'a str, args: &'a [String], root: &'a Path, cwd: &'a Path) -> Option<Self> {
        let root_text = root.to_str()?;
        let inside = text!("{root_text}/")?;
        let mut key = String::new();
        let mut kept = Vec::new();
        let (mut name, mut out, mut suffix, mut source) = (None, None, None, None);
        let (mut kind, mut emit, mut json, mut metadata) = (None, None, None, None);
        // A path in the checkout reaches the key only in general form, below.
        let line = |key: &mut String, value: &str| {
            (!value.contains(&inside)).then_some(())?;
            let line = text!("{} {value}\n", value.len())?;
            allocation::push_str_in(&unlimited(), key, &line).ok()
        };
        line(&mut key, "rustc-libs-v1")?;
        line(&mut key, &compiler(program)?)?;
        // Target specifications the dep-info would not name.
        std::env::var_os("RUST_TARGET_PATH")
            .is_none()
            .then_some(())?;
        for name in COMPILER_ENV {
            line(&mut key, &env_digest(name)?)?;
        }
        let mut rest = args.iter().map(String::as_str);
        while let Some(arg) = rest.next() {
            let value = match arg {
                "-C" | "-L" | "--extern" | "--out-dir" | "--crate-name" | "--crate-type"
                | "--cfg" | "--check-cfg" | "--target" => Some(rest.next()?),
                _ => None,
            };
            match (arg, value) {
                // Cargo derives both from the crate's path; see `compile`.
                ("-C", Some(value)) if value.starts_with("metadata=") => {
                    once(&mut metadata, value)?;
                    continue;
                }
                ("-C", Some(value)) if value.starts_with("extra-filename=") => {
                    once(&mut suffix, value.strip_prefix("extra-filename=")?)?;
                    continue;
                }
                ("--out-dir", Some(value)) => {
                    once(&mut out, value)?;
                    continue;
                }
                ("-C", Some(value)) => {
                    let option = value.split('=').next()?;
                    CODEGEN.contains(&option).then_some(())?;
                }
                ("-L", Some(value)) => {
                    // A library can bring in a macro its dependent never
                    // names; Cargo keeps the two in one directory.
                    let dir = value.strip_prefix("dependency=")?;
                    dir.starts_with('/').then_some(())?;
                    for entry in fs::read_dir(dir).ok()? {
                        let name = entry.ok()?.file_name();
                        (!name.as_encoded_bytes().ends_with(b".so")).then_some(())?;
                    }
                }
                // The dependency's bytes, which name its own dependencies'.
                // A procedural macro may read what no dep-info lists.
                ("--extern", Some(value)) => {
                    let (name, file) = value.split_once('=')?;
                    (file.starts_with('/')
                        && (file.ends_with(".rmeta") || file.ends_with(".rlib")))
                    .then_some(())?;
                    line(&mut key, name)?;
                    line(&mut key, &file_digest(Path::new(file))?)?;
                }
                ("--crate-name", Some(value)) => once(&mut name, value)?,
                ("--crate-type", Some(value)) => once(&mut kind, value)?,
                // A specification file rather than a triple.
                ("--target", Some(value)) => (!value.ends_with(".json")).then_some(())?,
                (_, Some(_)) => {}
                (_, None) => {
                    if let Some(kinds) = arg.strip_prefix("--emit=") {
                        once(&mut emit, kinds)?;
                    } else if let Some(kinds) = arg.strip_prefix("--json=") {
                        once(&mut json, kinds)?;
                    } else if arg.ends_with(".rs") && !arg.starts_with(['-', '@']) {
                        once(&mut source, arg)?;
                    } else if !JOINED.iter().any(|known| arg.starts_with(known)) {
                        return None;
                    }
                }
            }
            allocation::push_in(&unlimited(), &mut kept, arg).ok()?;
            if let Some(value) = value {
                allocation::push_in(&unlimited(), &mut kept, value).ok()?;
            }
            if !matches!(arg, "-L" | "--extern") && source != Some(arg) {
                line(&mut key, arg)?;
                line(&mut key, value.unwrap_or_default())?;
            }
        }
        let link = match emit? {
            "dep-info,metadata,link" => true,
            "dep-info,metadata" => false,
            _ => return None,
        };
        matches!(kind?, "lib" | "rlib").then_some(())?;
        metadata?;
        // Cargo names a dependency's source absolutely and runs the compiler
        // in whichever crate it is building, which must not tell two apart.
        // A crate's own source is relative to that directory.
        let source = Path::new(source?);
        let within = |path: &Path| {
            path.starts_with(root)
                && !path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
        };
        let cwd = if source.is_absolute() {
            within(source).then_some(root)?
        } else {
            within(&child(cwd, source.to_str()?)?).then_some(cwd)?
        };
        for path in [&child(cwd, "")?, source] {
            line(&mut key, &general(path.to_str()?, root_text)?)?;
        }
        let key = hex_digest(key.as_bytes());
        // Names the compiler would escape in its dep-info or its messages.
        let plain = |text: &str| {
            !text
                .bytes()
                .any(|b| b <= b' ' || matches!(b, b'"' | b'\\' | b'#' | b'$' | 0x7f))
        };
        let out = out.filter(|out| out.starts_with('/') && plain(out))?;
        plain(root_text).then_some(())?;
        // Cargo's own form, which no source path holds by chance.
        let suffix = suffix.filter(|suffix| {
            suffix
                .strip_prefix('-')
                .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        })?;
        Some(Self {
            stable: text!("-{}", key.get(..16)?)?,
            program,
            args: kept,
            root: root_text,
            cwd,
            name: name?,
            out,
            suffix,
            link,
            announce: json.is_some_and(|kinds| kinds.split(',').any(|kind| kind == "artifacts")),
            unused: json.is_some_and(|kinds| {
                kinds
                    .split(',')
                    .any(|kind| kind.starts_with("unused-externs"))
            }) && args.iter().any(|arg| arg == UNUSED),
            key,
        })
    }

    /// Each file the compile writes: its name in an entry, what Cargo calls
    /// it, and where it goes under `suffix`. Announced in this order.
    fn outputs(&self, out: &str, suffix: &str) -> Option<Outputs> {
        let name = self.name;
        Some([
            Some(("dep", "dep-info", text!("{out}/{name}{suffix}.d")?.into())),
            Some((
                "rmeta",
                "metadata",
                text!("{out}/lib{name}{suffix}.rmeta")?.into(),
            )),
            match self.link {
                true => Some((
                    "rlib",
                    "link",
                    text!("{out}/lib{name}{suffix}.rlib")?.into(),
                )),
                false => None,
            },
        ])
    }

    fn answer(&self, dir: &Path) -> Option<ExitCode> {
        let entries = child(dir, &self.key)?;
        let outputs = self.outputs(self.out, self.suffix)?;
        if let Ok(found) = fs::read_dir(&entries) {
            for entry in found.flatten() {
                // One still being written has a name of its own.
                if entry.file_name().len() == 64 && self.restore(&entry.path(), &outputs).is_some()
                {
                    return Some(ExitCode::SUCCESS);
                }
            }
        }
        self.compile(&entries, &outputs)
    }

    fn restore(&self, entry: &Path, outputs: &Outputs) -> Option<()> {
        let inputs_path = child(entry, "inputs")?;
        let inputs = read(&inputs_path)?;
        let mut lines = inputs.lines();
        let sums = lines.next()?;
        let mut files = 0;
        for line in lines {
            let mut fields = line.splitn(3, ' ');
            let (kind, what, name) = (fields.next()?, fields.next()?, fields.next()?);
            let same = match kind {
                "file" => {
                    files += 1;
                    let path = special(name, self.root)?;
                    file_digest(Path::new(&path)).as_deref() == Some(what) && sole_module(&path)?
                }
                "env" => env_digest(name).as_deref() == Some(what),
                _ => false,
            };
            same.then_some(())?;
        }
        (files > 0).then_some(())?;
        let mut sums = sums.split(' ');
        for (kind, _, path) in outputs.iter().flatten() {
            let stored = child(entry, kind)?;
            let _ = fs::remove_file(path);
            if *kind == "dep" {
                let dep = read(&stored)?;
                (hex_digest(dep.as_bytes()) == sums.next()?).then_some(())?;
                fs::write(path, self.localized(&dep)?).ok()?;
                continue;
            }
            // Judge the copy: a sweep or a bad disk may have the original.
            fs::copy(&stored, path).ok()?;
            (file_digest(path)? == sums.next()?).then_some(())?;
        }
        if self.unused {
            eprintln!("{NO_UNUSED}");
        }
        for (_, emit, path) in outputs.iter().flatten() {
            self.announce(emit, path);
        }
        if let Ok(file) = OpenOptions::new().write(true).open(&inputs_path) {
            let _ = file.set_modified(SystemTime::now());
        }
        Some(())
    }

    /// Tell Cargo a file is written, as the compiler does. Quotes and
    /// backslashes would need escaping, and `read` refused them.
    fn announce(&self, emit: &str, path: &Path) {
        if let (true, Some(path)) = (self.announce, path.to_str()) {
            eprintln!("{ARTIFACT}\"artifact\":\"{path}\",\"emit\":\"{emit}\"}}");
        }
    }

    /// A stored dep-info as this checkout's compile would have written it.
    fn localized(&self, dep: &str) -> Option<String> {
        let dep = swap(dep, OUT, &text!("{}/", self.out)?)?;
        let dep = swap(&dep, SUFFIX, self.suffix)?;
        special(&dep, self.root)
    }

    fn compile(&self, entries: &Path, outputs: &Outputs) -> Option<ExitCode> {
        let started = SystemTime::now();
        // Not beside Cargo's files: it can compile one library twice at once
        // under two names.
        let scratch = Scratch::create(Path::new(self.out))?;
        let scratch_text = scratch.0.to_str()?;
        let written = Written(self.outputs(scratch_text, &self.stable)?);
        // Nothing the library records may depend on which checkout compiled
        // it: its bytes are part of its dependents' keys.
        let mut child = Command::new(self.program)
            .args(&self.args)
            .current_dir(self.cwd)
            .arg("--out-dir")
            .arg(&scratch.0)
            .arg("-C")
            .arg(text!("metadata={}", self.key)?)
            .arg("-C")
            .arg(text!("extra-filename={}", self.stable)?)
            .arg(text!("--remap-path-prefix={}/=", self.root)?)
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        let mut quiet = true;
        let mut early = false;
        if let Some(pipe) = child.stderr.take() {
            let mut pipe = BufReader::new(pipe);
            let mut line = Vec::new();
            loop {
                line.clear();
                match pipe.read_until(b'\n', &mut line) {
                    Ok(0) => break,
                    Ok(_) if line.starts_with(ARTIFACT.as_bytes()) => {
                        // Metadata is announced early, for dependents to
                        // start on; the rest waits for the exit below.
                        if line.ends_with(b"\"emit\":\"metadata\"}\n") {
                            if let [_, Some((_, emit, path)), _] = outputs {
                                early = written.publish("rmeta", path);
                                if early {
                                    self.announce(emit, path);
                                }
                            }
                        }
                    }
                    Ok(_) if line.strip_suffix(b"\n") == Some(NO_UNUSED.as_bytes()) => {
                        let _ = std::io::stderr().write_all(&line);
                    }
                    Ok(_) => {
                        quiet = false;
                        let _ = std::io::stderr().write_all(&line);
                    }
                    Err(_) => {
                        quiet = false;
                        break;
                    }
                }
            }
        }
        // Compiled or not, the answer is given: never run it a second time.
        let Ok(status) = child.wait() else {
            return Some(ExitCode::FAILURE);
        };
        if !status.success() {
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
            return Some(ExitCode::from(u8::try_from(code).unwrap_or(1)));
        }
        let dep = self.dep_info(&written, scratch_text);
        if self
            .deliver(&written, dep.as_deref(), outputs, early)
            .is_none()
        {
            eprintln!("td-builder: could not name {}'s compiled files", self.name);
            return Some(ExitCode::FAILURE);
        }
        if let (true, Some(dep)) = (quiet, &dep) {
            let _ = self.store(entries, &written.0, dep, started);
        }
        Some(ExitCode::SUCCESS)
    }

    /// The compiler's dep-info under the names Cargo asked for.
    fn dep_info(&self, written: &Written, scratch: &str) -> Option<String> {
        let (_, _, path) = written.0.first()?.as_ref()?;
        let dep = swap(
            &read(path)?,
            &text!("{scratch}/")?,
            &text!("{}/", self.out)?,
        )?;
        swap(&dep, &self.stable, self.suffix)
    }

    /// Give a finished compile's files the names Cargo asked for. Metadata
    /// published `early` may have readers by now, so it stays as it is.
    fn deliver(
        &self,
        written: &Written,
        dep: Option<&str>,
        outputs: &Outputs,
        early: bool,
    ) -> Option<()> {
        for (kind, emit, path) in outputs.iter().flatten() {
            if early && *kind == "rmeta" {
                continue;
            }
            if *kind == "dep" {
                let _ = fs::remove_file(path);
                fs::write(path, dep?).ok()?;
            } else if !written.publish(kind, path) {
                return None;
            }
            self.announce(emit, path);
        }
        Some(())
    }

    fn store(
        &self,
        entries: &Path,
        written: &Outputs,
        dep: &str,
        started: SystemTime,
    ) -> Option<()> {
        // An escaped name, or a stand-in's byte, is not worth reading.
        (!dep.contains(['\\', '\u{1}'])).then_some(())?;
        let inputs = self.inputs(dep, started)?;
        let dep = swap(dep, &text!("{}/", self.out)?, OUT)?;
        let dep = general(&swap(&dep, self.suffix, SUFFIX)?, self.root)?;

        let _ = DirBuilder::new().mode(0o700).create(entries);
        private_dir(entries).then_some(())?;
        let staged = Scratch::create(entries)?;
        let mut record = String::new();
        for (kind, _, path) in written.iter().flatten() {
            let stored = child(&staged.0, kind)?;
            let sum = if *kind == "dep" {
                fs::write(&stored, &dep).ok()?;
                hex_digest(dep.as_bytes())
            } else {
                fs::copy(path, &stored).ok()?;
                file_digest(&stored)?
            };
            if !record.is_empty() {
                allocation::push_str_in(&unlimited(), &mut record, " ").ok()?;
            }
            allocation::push_str_in(&unlimited(), &mut record, &sum).ok()?;
        }
        allocation::push_str_in(&unlimited(), &mut record, "\n").ok()?;
        allocation::push_str_in(&unlimited(), &mut record, &inputs).ok()?;
        fs::write(child(&staged.0, "inputs")?, &record).ok()?;
        // The name is taken by a racing compile of this content, where
        // either serves, or by an entry found damaged.
        let entry = child(entries, &hex_digest(inputs.as_bytes()))?;
        if fs::rename(&staged.0, &entry).is_err() && !self.whole(&entry, &record).unwrap_or(false) {
            let _ = fs::remove_dir_all(&entry);
            fs::rename(&staged.0, &entry).ok()?;
        }
        Some(())
    }

    /// Whether an entry holds this record and the files it names.
    fn whole(&self, entry: &Path, record: &str) -> Option<bool> {
        if read(&child(entry, "inputs")?)? != record {
            return Some(false);
        }
        let mut sums = record.lines().next()?.split(' ');
        for (kind, _, _) in self.outputs(self.out, self.suffix)?.iter().flatten() {
            if file_digest(&child(entry, kind)?)? != sums.next()? {
                return Some(false);
            }
        }
        Some(true)
    }

    /// What the compiler says it read, by content. None when the library
    /// cannot serve another checkout, or changed while it compiled.
    fn inputs(&self, dep: &str, started: SystemTime) -> Option<String> {
        // File times come from a coarser clock than `started`.
        let settled = started.checked_sub(Duration::from_millis(100))?;
        let mut inputs = String::new();
        let mut add = |kind: &str, digest: &str, name: &str| {
            let line = text!("{kind} {digest} {name}\n")?;
            allocation::push_str_in(&unlimited(), &mut inputs, &line).ok()
        };
        let mut files = 0;
        for line in dep.lines() {
            if let Some(env) = line.strip_prefix("# env-dep:") {
                let name = env.split('=').next()?;
                if matches!(name, "OUT_DIR" | "CARGO_MANIFEST_DIR")
                    || std::env::var(name).is_ok_and(|value| value.contains(self.root))
                {
                    return None;
                }
                add("env", &env_digest(name)?, name)?;
            } else if let Some(name) = line.strip_suffix(':') {
                let path = match name.starts_with('/') {
                    true => text!("{name}")?.into(),
                    false => child(self.cwd, name)?,
                };
                // Read, then dated: a file replaced before or during the
                // read is new by now.
                let digest = file_digest(&path)?;
                for meta in [path.metadata().ok()?, path.symlink_metadata().ok()?] {
                    let changed = SystemTime::UNIX_EPOCH
                        .checked_add(Duration::from_secs(u64::try_from(meta.ctime()).ok()?))?
                        .checked_add(Duration::from_nanos(
                            u64::try_from(meta.ctime_nsec()).ok()?,
                        ))?;
                    (changed < settled).then_some(())?;
                }
                add("file", &digest, &general(path.to_str()?, self.root)?)?;
                files += 1;
            }
        }
        (files > 0).then_some(inputs)
    }
}

/// Whether `x.rs` has no `x/mod.rs` beside it, or the reverse: the compiler
/// refuses a module with both, and its dep-info could not have named one
/// that came later.
fn sole_module(path: &str) -> Option<bool> {
    let other = match path.strip_suffix("/mod.rs") {
        Some(dir) => text!("{dir}.rs")?,
        None => match path.strip_suffix(".rs") {
            Some(stem) => text!("{stem}/mod.rs")?,
            None => return Some(true),
        },
    };
    Some(!Path::new(&other).exists())
}

/// A variable the source reads at compile time, unset told from empty.
fn env_digest(name: &str) -> Option<String> {
    match std::env::var_os(name) {
        Some(value) => Some(hex_digest(value.as_encoded_bytes())),
        None => text!("unset"),
    }
}

/// Each file of a compile: its name in an entry, its `--emit` kind and its
/// path. Dep-info, metadata, then the rlib if one is linked.
type Outputs = [Option<(&'static str, &'static str, PathBuf)>; 3];

const ARTIFACT: &str = "{\"$message_type\":\"artifact\",";

/// Cargo from 1.101 on asks for this lint, and then the compiler names the
/// dependencies a library has no use for, also where it has none to name.
const UNUSED: &str = "--force-warn=unused_crate_dependencies";
const NO_UNUSED: &str = "{\"$message_type\":\"unused_extern\",\"lint_level\":\"force-warn\",\
                         \"unused_extern_names\":[]}";

/// The compiler's own files, which Cargo is given its names for.
struct Written(Outputs);

impl Written {
    /// Link rather than rename: the compiler may still be reading it.
    fn publish(&self, kind: &str, path: &Path) -> bool {
        let written = self.0.iter().flatten().find(|(name, _, _)| *name == kind);
        let _ = fs::remove_file(path);
        written.is_some_and(|(_, _, from)| fs::hard_link(from, path).is_ok())
    }
}

/// A directory this process made, gone with it.
struct Scratch(PathBuf);

impl Scratch {
    /// Each gate has a PID namespace of its own, so a PID names no process
    /// among those sharing the cache; whoever creates a name owns it.
    fn create(parent: &Path) -> Option<Self> {
        for attempt in 0..64 {
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()?
                .as_nanos();
            let path = child(
                parent,
                &text!(".td-{}-{now}-{attempt}", std::process::id())?,
            )?;
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Some(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sweep_when_due(dir: &Path) {
    let Some(stamp) = child(dir, "swept") else {
        return;
    };
    let now = SystemTime::now();
    let recent = stamp
        .metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age < SWEEP_EVERY));
    if !recent && fs::write(&stamp, "").is_ok() {
        let _ = sweep(dir, now, IDLE, MAX_BYTES);
    }
}

/// Drop idle entries, then the least recently used past `max` bytes. An
/// entry taken from under a reader only makes that reader compile.
fn sweep(dir: &Path, now: SystemTime, idle: Duration, max: u64) -> Option<()> {
    let mut live: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for key in fs::read_dir(dir).ok()?.flatten() {
        let key = key.path();
        if !private_dir(&key) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&key) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry = entry.path();
            // A staged entry has no record yet; its directory dates it.
            let used = child(&entry, "inputs")?
                .metadata()
                .or_else(|_| entry.metadata())
                .and_then(|m| m.modified());
            let Ok(used) = used else { continue };
            if now.duration_since(used).is_ok_and(|age| age > idle) {
                let _ = fs::remove_dir_all(&entry);
                continue;
            }
            let Ok(files) = fs::read_dir(&entry) else {
                continue;
            };
            let bytes = files
                .flatten()
                .filter_map(|file| file.metadata().ok())
                .fold(0u64, |sum, m| {
                    sum.saturating_add(m.blocks().saturating_mul(512))
                });
            allocation::push_in(&unlimited(), &mut live, (used, bytes, entry)).ok()?;
        }
        let _ = fs::remove_dir(&key);
    }
    live.sort_unstable_by_key(|(used, _, _)| *used);
    let mut total = live
        .iter()
        .fold(0u64, |sum, (_, bytes, _)| sum.saturating_add(*bytes));
    for (_, bytes, entry) in &live {
        if total <= max {
            break;
        }
        let _ = fs::remove_dir_all(entry);
        total = total.saturating_sub(*bytes);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Two checkouts of one library, a cache, and a stand-in compiler that
    /// logs each run and writes what its source and arguments say.
    struct Fixture {
        dir: crate::test_temp::TempDir,
        rustc: String,
    }

    const COMPILER: &str = r#"#!/bin/sh
here=${0%/bin/rustc}
echo run >> "$here/runs"
while [ $# -gt 0 ]; do
    case "$1" in
        --out-dir) out=$2; shift ;;
        -C) case "$2" in
            metadata=*) meta=$2 ;;
            extra-filename=*) name=dep${2#extra-filename=} ;;
        esac; shift ;;
        --remap-path-prefix=*) meta="$meta ${1##*=}" ;;
        --force-warn=unused_crate_dependencies) unused=1 ;;
        *.rs) src=$1 ;;
    esac
    shift
done
read -r text < "$src"
[ "$text" = broken ] && exit 3
[ "$text" = warned ] && echo '{"$message_type":"diagnostic"}' >&2
[ "$text" = unused ] && names='"leaf"'
[ "$unused" ] && printf '{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":[%s]}\n' "$names" >&2
printf '%s %s %s' "$text" "$meta" "$name" > "$out/lib$name.rmeta"
printf 'code %s' "$text" > "$out/lib$name.rlib"
{
    printf '%s: %s\n\n%s:\n' "$out/$name.d" "$src" "$src"
    [ "$text" = reads ] && printf '\n# env-dep:TD_RUSTC_CACHE_TEST_UNSET\n'
    [ "$text" = home ] && printf '\n# env-dep:HOME=%s\n' "$HOME"
} > "$out/$name.d"
exit 0
"#;

    impl Fixture {
        fn new(tag: &str, text: &str) -> Self {
            let fixture = Self::without_sources(tag);
            fixture.source("one", text);
            fixture.source("two", text);
            fixture
        }

        fn without_sources(tag: &str) -> Self {
            let dir = crate::test_temp::TempDir::new(tag).unwrap();
            fs::create_dir(dir.join("bin")).unwrap();
            fs::create_dir(dir.join("lib")).unwrap();
            fs::write(dir.join("lib/librustc_driver-1.so"), "").unwrap();
            let rustc = dir.join("bin/rustc");
            fs::write(&rustc, COMPILER).unwrap();
            fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755)).unwrap();
            for root in ["one", "two"] {
                fs::create_dir_all(dir.join(root).join("dep/src")).unwrap();
                fs::create_dir_all(dir.join(root).join("out")).unwrap();
            }
            DirBuilder::new()
                .mode(0o700)
                .create(dir.join("cache"))
                .unwrap();
            let rustc = rustc.to_str().unwrap().to_string();
            Self { dir, rustc }
        }

        fn source(&self, root: &str, text: &str) {
            let path = self.dir.join(root).join("dep/src/lib.rs");
            fs::write(path, format!("{text}\n")).unwrap();
            Self::settle_sources();
        }

        fn settle_sources() {
            // Past the margin that tells a settled file from a changing one.
            std::thread::sleep(Duration::from_millis(150));
        }

        fn args(&self, root: &str, suffix: &str) -> Vec<String> {
            let root = self.dir.join(root);
            let root = root.to_str().unwrap();
            [
                "--crate-name",
                "dep",
                &format!("{root}/dep/src/lib.rs"),
                "--json=diagnostic-rendered-ansi,artifacts",
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "-C",
                &format!("metadata={suffix}"),
                "-C",
                &format!("extra-filename=-{suffix}"),
                "--out-dir",
                &format!("{root}/out"),
                "-L",
                &format!("dependency={root}/out"),
            ]
            .map(String::from)
            .to_vec()
        }

        fn compile(&self, root: &str, args: &[String]) -> Option<ExitCode> {
            self.compile_for(root, "dep", args)
        }

        /// As Cargo does it while building `crate_dir`.
        fn compile_for(&self, root: &str, crate_dir: &str, args: &[String]) -> Option<ExitCode> {
            let root = self.dir.join(root);
            Library::read(&self.rustc, args, &root, &root.join(crate_dir))?
                .answer(&self.dir.join("cache"))
        }

        /// The one entry `args` compiled to.
        fn entry(&self, root: &str, args: &[String]) -> PathBuf {
            let root = self.dir.join(root);
            let key = Library::read(&self.rustc, args, &root, &root).unwrap().key;
            let mut found = fs::read_dir(self.dir.join("cache").join(key)).unwrap();
            found.next().unwrap().unwrap().path()
        }

        fn runs(&self) -> usize {
            fs::read_to_string(self.dir.join("runs")).map_or(0, |runs| runs.lines().count())
        }

        fn output(&self, root: &str, name: &str) -> String {
            fs::read_to_string(self.dir.join(root).join("out").join(name)).unwrap()
        }
    }

    /// Whatever the toolchain here has its Cargo say of a library must be
    /// known, or each preflight compiles every library again.
    #[test]
    fn a_library_as_this_machines_cargo_compiles_it_is_kept() {
        let f = Fixture::without_sources("rustc-cache-real");
        let root = f.dir.join("one");
        for (name, uses, rest) in [
            (
                "dep",
                "leaf::f()",
                "[dependencies]\nleaf = { path = \"../leaf\" }\n",
            ),
            (
                "leaf",
                "base::f()",
                "[dependencies]\nbase = { path = \"../base\" }\n",
            ),
            ("base", "", "[lints.clippy]\npanic = \"deny\"\n"),
        ] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            let source = format!("pub fn f() {{ {uses} }}\n");
            fs::write(root.join(name).join("src/lib.rs"), source).unwrap();
            let package = "version = \"0.0.0\"\nedition = \"2021\"\n";
            fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\n{package}{rest}"),
            )
            .unwrap();
        }
        // A fast Cargo can finish before the new sources have settled.
        Fixture::settle_sources();
        // One this process wrote could be busy when Cargo runs it: a sibling
        // test's child holds the descriptor until it runs its own program.
        let wrapper = f.dir.join("wrapper");
        let log = f.dir.join("log");
        let script = "#!/bin/sh\nfor arg; do printf '%s\\0' \"$arg\" >> \"$TD_LOG\"; done\n\
                      printf '\\n\\0' >> \"$TD_LOG\"\nexec \"$@\"\n";
        let written = Command::new("/bin/sh")
            .args(["-c", "printf %s \"$2\" > \"$1\" && chmod 700 \"$1\"", "sh"])
            .arg(&wrapper)
            .arg(script)
            .status()
            .unwrap();
        assert!(written.success());
        let mut cargo = Command::new("cargo");
        detach(&mut cargo);
        let output = cargo
            .args(["build", "--offline", "--jobs", "1"])
            .current_dir(root.join("dep"))
            .env("RUSTC_WRAPPER", &wrapper)
            .env("TD_LOG", &log)
            .env("CARGO_TARGET_DIR", f.dir.join("target"))
            // The preflights compile without it as well.
            .env("CARGO_INCREMENTAL", "0")
            .env_remove("CARGO_BUILD_TARGET")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
        let log = fs::read_to_string(log).unwrap();
        let package = root.join("dep");
        // The compiler itself, where a proxy stands in for it.
        let sysroot = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        let sysroot = String::from_utf8(sysroot.stdout).unwrap();
        let rustc = format!("{}/bin/rustc", sysroot.trim_end());
        let cache = f.dir.join("cache");
        let mut libraries = 0;
        for run in log.split("\n\0") {
            let args: Vec<_> = run.split_terminator('\0').map(String::from).collect();
            if args.iter().any(|arg| arg.starts_with("--emit=")) {
                let args = args.get(1..).unwrap();
                let library = Library::read(&rustc, args, &root, &package);
                let library = library.unwrap_or_else(|| panic!("{args:?}"));
                assert!(library.answer(&cache).is_some());
                libraries += 1;
                assert_eq!(fs::read_dir(&cache).unwrap().count(), libraries, "{args:?}");
            }
        }
        assert_eq!(libraries, 3, "{log:?}");
    }

    #[test]
    fn a_library_compiled_in_one_checkout_serves_another() {
        let f = Fixture::new("rustc-cache-serves", "text");
        assert!(f
            .compile("one", &f.args("one", "aaaaaaaaaaaaaaaa"))
            .is_some());
        assert!(f
            .compile_for("two", "leaf", &f.args("two", "bbbbbbbbbbbbbbbb"))
            .is_some());
        assert_eq!(f.runs(), 1);
        for kind in ["rmeta", "rlib"] {
            assert_eq!(
                f.output("one", &format!("libdep-aaaaaaaaaaaaaaaa.{kind}")),
                f.output("two", &format!("libdep-bbbbbbbbbbbbbbbb.{kind}"))
            );
        }
        // Cargo reads the dep-info for freshness, so it names this checkout,
        // compiled or restored, and nothing else is left behind.
        for (name, suffix) in [("one", "aaaaaaaaaaaaaaaa"), ("two", "bbbbbbbbbbbbbbbb")] {
            let root = f.dir.join(name);
            let at = root.to_str().unwrap();
            assert_eq!(
                f.output(name, &format!("dep-{suffix}.d")),
                format!("{at}/out/dep-{suffix}.d: {at}/dep/src/lib.rs\n\n{at}/dep/src/lib.rs:\n")
            );
            assert_eq!(fs::read_dir(root.join("out")).unwrap().count(), 3);
        }
    }

    #[test]
    fn independent_compiles_of_one_library_give_the_same_bytes() {
        let f = Fixture::new("rustc-cache-same", "text");
        assert!(f
            .compile("one", &f.args("one", "aaaaaaaaaaaaaaaa"))
            .is_some());
        fs::remove_dir_all(f.dir.join("cache")).unwrap();
        fs::create_dir(f.dir.join("cache")).unwrap();
        assert!(f
            .compile("two", &f.args("two", "bbbbbbbbbbbbbbbb"))
            .is_some());
        assert_eq!(f.runs(), 2);
        assert_eq!(
            f.output("one", "libdep-aaaaaaaaaaaaaaaa.rmeta"),
            f.output("two", "libdep-bbbbbbbbbbbbbbbb.rmeta")
        );
    }

    #[test]
    fn what_the_compiler_read_or_was_told_decides_a_hit() {
        let f = Fixture::new("rustc-cache-key", "text");
        let one = f.args("one", "aaaaaaaaaaaaaaaa");
        assert!(f.compile("one", &one).is_some());
        f.source("two", "other");
        let two = f.args("two", "bbbbbbbbbbbbbbbb");
        assert!(f.compile("two", &two).is_some());
        assert_eq!(f.runs(), 2);
        assert_eq!(
            f.output("two", "libdep-bbbbbbbbbbbbbbbb.rlib"),
            "code other"
        );
        f.source("two", "text");
        assert!(f.compile("two", &two).is_some());
        assert_eq!(f.runs(), 2);

        let mut featured = two.clone();
        featured.extend(["--cfg".into(), "feature=\"x\"".into()]);
        assert!(f.compile("two", &featured).is_some());
        assert_eq!(f.runs(), 3);

        // A dependency is its bytes, not its file name.
        for (root, text) in [("one", "same"), ("two", "same"), ("two", "changed")] {
            let lib = f.dir.join(root).join(format!("libd-{root}.rmeta"));
            fs::write(&lib, text).unwrap();
            let mut args = f.args(root, "cccccccccccccccc");
            args.extend(["--extern".into(), format!("d={}", lib.display())]);
            assert!(f.compile(root, &args).is_some());
        }
        assert_eq!(f.runs(), 5);

        // A second file for a module the compiler would now refuse.
        let twin = f.dir.join("two/dep/src/lib/mod.rs");
        fs::create_dir(twin.parent().unwrap()).unwrap();
        fs::write(&twin, "").unwrap();
        assert!(f.compile("two", &two).is_some());
        assert_eq!(f.runs(), 6);
        fs::remove_dir_all(twin.parent().unwrap()).unwrap();

        // A toolchain upgraded in place is another compiler.
        fs::write(f.dir.join("lib/librustc_driver-1.so"), "new").unwrap();
        assert!(f.compile("two", &two).is_some());
        assert_eq!(f.runs(), 7);
    }

    #[test]
    fn an_entry_still_being_written_is_not_read() {
        let f = Fixture::new("rustc-cache-partial", "text");
        let one = f.args("one", "aaaaaaaaaaaaaaaa");
        assert!(f.compile("one", &one).is_some());
        let entry = f.entry("one", &one);
        // Another content's files, with the record's inputs yet to come.
        let inputs = fs::read_to_string(entry.join("inputs")).unwrap();
        let sums = inputs.lines().next().unwrap();
        fs::write(entry.join("inputs"), format!("{sums}\n")).unwrap();
        assert!(f
            .compile("two", &f.args("two", "bbbbbbbbbbbbbbbb"))
            .is_some());
        assert_eq!(f.runs(), 2);
        // Which replaced it. Whole, but not yet under its own name.
        assert_eq!(fs::read_to_string(entry.join("inputs")).unwrap(), inputs);
        let entry = f.entry("one", &one);
        fs::rename(&entry, entry.with_file_name(".77")).unwrap();
        assert!(f
            .compile("two", &f.args("two", "bbbbbbbbbbbbbbbb"))
            .is_some());
        assert_eq!(f.runs(), 3);
    }

    #[test]
    fn scratch_directories_belong_to_whoever_made_them() {
        let dir = crate::test_temp::TempDir::new("rustc-cache-scratch").unwrap();
        let first = Scratch::create(&dir).unwrap();
        let second = Scratch::create(&dir).unwrap();
        assert_ne!(first.0, second.0);
        drop(second);
        assert!(first.0.exists());
        assert!(Scratch::create(&dir.join("absent")).is_none());
        drop(first);
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 0);
    }

    #[test]
    fn a_damaged_entry_compiles_again() {
        let f = Fixture::new("rustc-cache-damage", "text");
        let one = f.args("one", "aaaaaaaaaaaaaaaa");
        assert!(f.compile("one", &one).is_some());
        let entry = f.entry("one", &one);
        for kind in ["rlib", "rmeta", "dep"] {
            let runs = f.runs();
            fs::write(entry.join(kind), "damaged").unwrap();
            // The compile that finds it damaged replaces it.
            for _ in 0..2 {
                assert!(f
                    .compile("two", &f.args("two", "bbbbbbbbbbbbbbbb"))
                    .is_some());
                assert_eq!(f.runs(), runs + 1, "{kind}");
                assert_eq!(f.output("two", "libdep-bbbbbbbbbbbbbbbb.rlib"), "code text");
            }
        }
    }

    #[test]
    fn only_a_clean_compile_is_kept() {
        for (text, kept) in [("warned", false), ("broken", false), ("reads", true)] {
            let f = Fixture::new("rustc-cache-clean", text);
            for root in ["one", "two"] {
                assert!(f.compile(root, &f.args(root, "aaaaaaaaaaaaaaaa")).is_some());
            }
            assert_eq!(f.runs(), if kept { 1 } else { 2 }, "{text}");
        }
        // A list of unused dependencies is a warning unless it is empty.
        for (text, kept) in [("text", true), ("unused", false)] {
            let f = Fixture::new("rustc-cache-unused", text);
            for root in ["one", "two"] {
                let mut args = f.args(root, "aaaaaaaaaaaaaaaa");
                args.push(UNUSED.into());
                assert!(f.compile(root, &args).is_some());
            }
            assert_eq!(f.runs(), if kept { 1 } else { 2 }, "{text}");
        }
        // A variable naming the checkout ties the library to it; one that
        // does not is part of what was read.
        let f = Fixture::new("rustc-cache-env", "home");
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(!home.starts_with(f.dir.to_str().unwrap()));
        for root in ["one", "two"] {
            assert!(f.compile(root, &f.args(root, "aaaaaaaaaaaaaaaa")).is_some());
        }
        assert_eq!(f.runs(), 1);
        let root = f.dir.join("one");
        let args = f.args("one", "aaaaaaaaaaaaaaaa");
        let mut library = Library::read(&f.rustc, &args, &root, &root).unwrap();
        library.root = home.as_str();
        let dep = format!(
            "{}/x: y\n\n{0}/dep/src/lib.rs:\n# env-dep:HOME=x\n",
            root.display()
        );
        assert_eq!(library.inputs(&dep, SystemTime::now()), None);
    }

    #[test]
    fn a_source_that_may_have_changed_meanwhile_is_not_kept() {
        let f = Fixture::new("rustc-cache-moving", "text");
        let root = f.dir.join("one");
        let args = f.args("one", "aaaaaaaaaaaaaaaa");
        let library = Library::read(&f.rustc, &args, &root, &root).unwrap();
        let dep = format!("o: s\n\n{}/dep/src/lib.rs:\n", root.display());
        let now = SystemTime::now();
        assert!(library.inputs(&dep, now).is_some());
        let before = now.checked_sub(Duration::from_secs(60)).unwrap();
        assert_eq!(library.inputs(&dep, before), None);
    }

    #[test]
    fn other_compiles_are_left_to_the_compiler() {
        let f = Fixture::new("rustc-cache-others", "text");
        let root = f.dir.join("one");
        let read = |args: &[String]| Library::read(&f.rustc, args, &root, &root).is_some();
        let library = f.args("one", "aaaaaaaaaaaaaaaa");
        assert!(read(&library));
        let without = |at: &str| {
            let mut args = library.clone();
            let at = args.iter().position(|a| a == at).unwrap();
            args.drain(at..at + 2);
            args
        };
        let with = |from: &str, to: &str| {
            let mut args = library.clone();
            for arg in &mut args {
                if arg == from {
                    *arg = to.into();
                }
            }
            args
        };
        assert!(!read(&without("--out-dir")));
        assert!(!read(&without("--crate-type")));
        assert!(!read(&without("--crate-name")));
        let mut silent = library.clone();
        silent.retain(|arg| !arg.starts_with("--emit="));
        assert!(!read(&silent));
        assert!(!read(&with("lib", "bin")));
        assert!(!read(&with("lib", "proc-macro")));
        assert!(!read(&with(
            "extra-filename=-aaaaaaaaaaaaaaaa",
            "extra-filename="
        )));
        assert!(!read(&with(
            "--emit=dep-info,metadata,link",
            "--emit=dep-info,metadata,link,asm"
        )));
        for extra in [
            &["--test"][..],
            &["-Cincremental=x"],
            &["-C", "incremental=x"],
            &["-C", "save-temps"],
            &["-C", "metadata=twice"],
            &["-L", "native=/lib"],
            &["-L", "dependency=target"],
            &["--extern", "derive=/bin/sh"],
            &["-l", "static=x"],
            &["-o", "x"],
            &["@args"],
            &["--print=link-args"],
            &["--sysroot", "/x"],
            &["--target", "x.json"],
            &["--crate-type", "cdylib"],
            &["--emit=asm"],
            &["other.rs"],
        ] {
            let mut args = library.clone();
            args.extend(extra.iter().map(|arg| arg.to_string()));
            assert!(!read(&args), "{extra:?}");
        }
        for known in [
            &["--cfg", "other.rs"][..],
            &["--cap-lints=warn"],
            &["-C", "opt-level=3"],
        ] {
            let mut args = library.clone();
            args.extend(known.iter().map(|arg| arg.to_string()));
            assert!(read(&args), "{known:?}");
        }
        // A value naming the checkout compiles to other code elsewhere.
        let mut args = library.clone();
        args.extend(["--cfg".into(), format!("at=\"{}/x\"", root.display())]);
        assert!(!read(&args));
        // A macro among the dependencies, which any of them may bring in.
        let so = root.join("out/libderive.so");
        fs::write(&so, "").unwrap();
        assert!(!read(&library));
        fs::remove_file(so).unwrap();
        assert!(read(&library));
        // A script choosing a toolchain, with none beside it.
        fs::remove_file(f.dir.join("lib/librustc_driver-1.so")).unwrap();
        assert!(!read(&library));
        fs::write(f.dir.join("lib/librustc_driver-1.so"), "").unwrap();
        // Another project's library, or a sibling checkout's.
        assert!(!read(&f.args("two", "aaaaaaaaaaaaaaaa")));
        fs::create_dir_all(f.dir.join("one-more/dep/src")).unwrap();
        assert!(!read(&f.args("one-more", "aaaaaaaaaaaaaaaa")));
        assert_eq!(
            general("/a/one-more/x /a/one/x", "/a/one").unwrap(),
            "/a/one-more/x \u{1}R/x"
        );
        // The wrapper answers only for a compiler's name.
        for verb in [&["td-builder", "check"][..], &["td-builder"]] {
            let args: Vec<String> = verb.iter().map(|a| a.to_string()).collect();
            assert!(wrapper(&args).is_none());
        }
    }

    #[test]
    fn a_sweep_drops_idle_entries_then_the_oldest_past_the_bound() {
        let dir = crate::test_temp::TempDir::new("rustc-cache-sweep").unwrap();
        let now = SystemTime::now();
        let hour = Duration::from_secs(3600);
        for (name, age) in [("a", 1), ("b", 2), ("c", 3), ("d", 100)] {
            let entry = dir.join(name).join("entry");
            DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&entry)
                .unwrap();
            fs::write(entry.join("rlib"), vec![1u8; 1 << 20]).unwrap();
            let inputs = File::create(entry.join("inputs")).unwrap();
            inputs
                .set_modified(now.checked_sub(hour * age).unwrap())
                .unwrap();
        }
        let left = |max| {
            sweep(&dir, now, hour * 72, max).unwrap();
            ["a", "b", "c", "d"].map(|name| dir.join(name).join("entry").exists())
        };
        assert_eq!(left(u64::MAX), [true, true, true, false]);
        assert_eq!(left(5 << 19), [true, true, false, false]);
    }

    #[test]
    fn a_preflight_uses_the_cache_unless_everything_must_compile() {
        let home = crate::test_temp::TempDir::new("rustc-cache-home").unwrap();
        let mut command = Command::new("cargo");
        let wrapper = Path::new("/builder/td-builder");
        let dir = host_dir(&home).unwrap();
        configure_in(&mut command, &home, &dir, wrapper).unwrap();
        let set = |key: &str| {
            command
                .get_envs()
                .find_map(|(k, v)| (k == key).then(|| PathBuf::from(v.unwrap())))
        };
        assert_eq!(
            set(DIR_ENV),
            fs::canonicalize(home.join(".td/rustc-libs-v1")).ok()
        );
        assert_eq!(set(ROOT_ENV), fs::canonicalize(&*home).ok());
        assert_eq!(set("RUSTC_WRAPPER").as_deref(), Some(wrapper));

        // Anyone else able to write there could choose what the tests link.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o770)).unwrap();
        let mut command = Command::new("cargo");
        assert!(host_dir(&home).is_none());
        assert!(configure_in(&mut command, &home, &dir, wrapper).is_none());
        assert_eq!(command.get_envs().count(), 0);
    }

    /// A forge-mode run's libraries come from a directory it made, never
    /// one it found, and go when it ends; a run that must compile
    /// everything, or is not the forge's, makes none.
    #[test]
    fn forge_mode_takes_libraries_only_from_its_own_run() {
        crate::forge_manifest::in_both_modes(
            "rustc_cache::tests::forge_mode_takes_libraries_only_from_its_own_run",
            |forge| {
                let root = crate::test_temp::TempDir::new("rustc-cache-run").unwrap();
                let dir = root.join(RUN_DIR);
                assert!(enabled());
                let home = PathBuf::from(std::env::var_os("HOME").unwrap());
                assert_eq!(
                    cache_dir(None).as_deref(),
                    (!forge).then_some(&*home.join(".td/rustc-libs-v1"))
                );
                let run = RunCache::create(&root);
                assert_eq!(run.is_some(), forge);
                assert_eq!(dir.exists(), forge);
                let Some(run) = run else { return };
                assert_eq!(run.dir(), dir);
                assert_eq!(cache_dir(Some(run.dir())).as_deref(), Some(&*dir));
                assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
                assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
                assert!(RunCache::create(&root).is_none(), "one run's, twice");
                assert!(dir.exists());
                drop(run);
                assert!(!dir.exists());
                // Left by another run, or a link to somewhere else.
                fs::create_dir(&dir).unwrap();
                fs::write(dir.join("planted"), "").unwrap();
                assert!(RunCache::create(&root).is_none());
                assert!(dir.join("planted").exists());
                fs::remove_dir_all(&dir).unwrap();
                fs::create_dir(root.join("elsewhere")).unwrap();
                std::os::unix::fs::symlink(root.join("elsewhere"), &dir).unwrap();
                assert!(RunCache::create(&root).is_none());
                fs::remove_file(&dir).unwrap();
                std::env::set_var("TD_CHECK_FULL", "1");
                assert!(RunCache::create(&root).is_none());
                assert!(!dir.exists());
            },
        );
    }

    #[test]
    fn a_loader_path_with_a_compiler_in_it_is_noticed() {
        let dir = crate::test_temp::TempDir::new("rustc-cache-loader").unwrap();
        fs::write(dir.join("libstd-1.so"), "").unwrap();
        let dirs = std::env::join_paths([Path::new("/absent"), &*dir]).unwrap();
        assert!(!replaces_compiler(&dirs));
        fs::write(dir.join("libLLVM.so.1"), "").unwrap();
        assert!(replaces_compiler(&dirs));
    }

    #[test]
    fn only_a_cargo_line_takes_the_cache() {
        let mut command = Command::new("sh");
        for line in ["td-builder cargo test", "sh -n x"] {
            configure(&mut command, Path::new("."), line, None);
        }
        assert_eq!(command.get_envs().count(), 0);
    }
}
