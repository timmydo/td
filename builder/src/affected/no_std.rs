//! Report standalone library promises and compile their native production graphs
//! with only core, alloc and compiler_builtins available to target crates.
use crate::host_bin::BuildJobs;
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use td_engine::allocation::{self, Alloc};

type Result<T> = std::result::Result<T, String>;

fn message(admission: &Alloc, args: fmt::Arguments<'_>) -> String {
    allocation::format_in(admission, args).unwrap_or_default()
}

fn path(admission: &Alloc, parent: &Path, tail: fmt::Arguments<'_>) -> Result<PathBuf> {
    let parent = parent.to_str().ok_or("no-std requires UTF-8 paths")?;
    allocation::format_in(admission, format_args!("{parent}/{tail}"))
        .map(PathBuf::from)
        .map_err(|_| String::new())
}

fn output(admission: &Alloc, cmd: &mut Command) -> Result<Output> {
    crate::host_bin::arm_check_child(cmd);
    cmd.output().map_err(|e| {
        message(
            admission,
            format_args!("start {:?}: {e}", cmd.get_program()),
        )
    })
}

fn text_output(admission: &Alloc, cmd: &mut Command) -> Result<String> {
    let result = output(admission, cmd)?;
    if !result.status.success() {
        return Err(message(
            admission,
            format_args!(
                "{:?} {}: {}",
                cmd.get_program(),
                result.status,
                String::from_utf8_lossy(&result.stderr).trim()
            ),
        ));
    }
    String::from_utf8(result.stdout).map_err(|_| {
        message(
            admission,
            format_args!("{:?} produced non-UTF-8 output", cmd.get_program()),
        )
    })
}

// The roster admits bare table headers and single-line values. Resolve the
// two Cargo settings that can move or disable the implicit src/lib.rs.
#[derive(Debug, PartialEq)]
struct LibTarget<'a> {
    source: &'a str,
    explicit: bool,
    target_library: bool,
}
fn manifest_library(text: &str) -> Result<Option<LibTarget<'_>>> {
    let mut table = "";
    let mut explicit = false;
    let mut auto = true;
    let mut source = "src/lib.rs";
    let mut target_library = true;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let header = line.split('#').next().unwrap_or_default().trim();
            let (open, close) = if header.starts_with("[[") {
                ("[[", "]]")
            } else {
                ("[", "]")
            };
            let inner = header
                .strip_prefix(open)
                .and_then(|h| h.strip_suffix(close))
                .ok_or("malformed manifest table header")?
                .trim();
            if !inner.split('.').all(|segment| {
                let segment = segment.trim();
                !segment.is_empty()
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            }) {
                return Err("expected a bare manifest table header".into());
            }
            table = if open == "[[" {
                "array of tables"
            } else {
                inner
            };
            explicit |= table == "lib";
            continue;
        }
        if !matches!(table, "" | "package" | "lib") {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.contains('\\') {
            return Err("cannot resolve escaped manifest key for library discovery".into());
        }
        let key = crate::crate_policy::toml_string(key).unwrap_or(key);
        let first = key
            .split('.')
            .next()
            .unwrap_or(key)
            .trim()
            .trim_matches(['\'', '"']);
        if table.is_empty() && matches!(first, "lib" | "package") {
            return Err("declare library selection under the bare [lib] or [package] table".into());
        }
        if table == "lib" && matches!(key, "crate-type" | "crate_type") {
            // A host proc-macro never receives the restricted target sysroot.
            // Unknown or multiline crate-type settings cannot certify a row.
            let types = value.split('#').next().unwrap_or_default().trim();
            target_library &= types
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .is_some_and(|types| {
                    types
                        .trim_end_matches(|c: char| c.is_ascii_whitespace() || c == ',')
                        .split(',')
                        .all(|v| {
                            matches!(
                                crate::crate_policy::toml_string(v),
                                Some("lib" | "rlib" | "staticlib" | "cdylib" | "dylib")
                            )
                        })
                });
        }
        if table == "lib" && matches!(key, "proc-macro" | "proc_macro") {
            target_library &= value.split('#').next().unwrap_or_default().trim() == "false";
        }
        if table == "lib" && key == "path" {
            source = crate::crate_policy::toml_string(value)
                .filter(|s| !Path::new(s).is_absolute())
                .ok_or("expected a quoted relative [lib] path")?;
        }
        if table == "package" && key == "autolib" {
            auto = match value.split('#').next().unwrap_or_default().trim() {
                "true" => true,
                "false" => false,
                _ => return Err("expected a boolean package.autolib".into()),
            };
        }
    }
    Ok((auto || explicit).then_some(LibTarget {
        source,
        explicit,
        target_library,
    }))
}

// Inspect components before following "..": an intermediate link (including
// a dangling one) or non-directory must never resolve into a different tree.
fn roster_file(
    admission: &Alloc,
    root: &Path,
    name: &str,
    relative: &str,
) -> Result<Option<PathBuf>> {
    use std::path::Component;
    let mut current = allocation::string_in(
        admission,
        root.to_str().ok_or("no-std requires UTF-8 paths")?,
    )
    .map(PathBuf::from)
    .map_err(|_| String::new())?;
    let mut components = Path::new(name)
        .components()
        .chain(Path::new(relative).components())
        .filter(|component| *component != Component::CurDir)
        .peekable();
    while let Some(component) = components.next() {
        match component {
            Component::ParentDir if current != root => {
                current.pop();
            }
            Component::Normal(part) => {
                current = path(
                    admission,
                    &current,
                    format_args!("{}", part.to_str().ok_or("invalid library path encoding")?),
                )?;
            }
            _ => {
                return Err(message(
                    admission,
                    format_args!("{name}/{relative} escapes the repository"),
                ))
            }
        }
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(message(
                    admission,
                    format_args!("{}: {e}", current.display()),
                ))
            }
        };
        let expected = if components.peek().is_some() {
            meta.is_dir()
        } else {
            meta.is_file()
        };
        if !expected {
            return Err(message(
                admission,
                format_args!(
                    "{}: expected a regular file under real directories",
                    current.display()
                ),
            ));
        }
    }
    Ok(Some(current))
}

fn library_path(admission: &Alloc, root: &Path, name: &str) -> Result<Option<(PathBuf, bool)>> {
    let manifest =
        roster_file(admission, root, name, "Cargo.toml")?.ok_or("missing roster manifest")?;
    let text = fs::read_to_string(&manifest)
        .map_err(|e| message(admission, format_args!("{}: {e}", manifest.display())))?;
    let Some(spec) = manifest_library(&text)
        .map_err(|e| message(admission, format_args!("{}: {e}", manifest.display())))?
    else {
        return Ok(None);
    };
    match roster_file(admission, root, name, spec.source)? {
        Some(source) => Ok(Some((source, spec.target_library))),
        None if spec.explicit => Err(message(
            admission,
            format_args!("missing declared library {name}/{}", spec.source),
        )),
        None => Ok(None),
    }
}

// Most crate roots open with line docs, simple attributes, and the first
// use or module. Resolve complete lines in the first read without scanning
// the rest of the source. Complex trivia takes the shared Rust lexer path.
fn simple_preamble(text: &str) -> Option<bool> {
    for line in text.split_inclusive('\n') {
        if !line.ends_with('\n') {
            return None;
        }
        let s = line.trim();
        if s.is_empty()
            || s.starts_with("//")
            || matches!(s, "#![forbid(unsafe_code)]" | "#![deny(unsafe_code)]")
        {
            continue;
        }
        if matches!(s, "#![no_std]" | "#![cfg_attr(not(test), no_std)]") {
            return Some(true);
        }
        if s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) || s.starts_with("#[") {
            return Some(false);
        }
        return None;
    }
    None
}

fn source_declares(source: &str) -> Result<bool> {
    use td_engine::embed_scan::{blank_literals, strip_comments};
    if !source.contains("no_std") {
        return Ok(false);
    }
    let code = blank_literals(&strip_comments(source));
    let mut rest = code.trim_start_matches('\u{feff}');
    if rest
        .strip_prefix("#!")
        .is_some_and(|rest| !rest.trim_start().starts_with('['))
    {
        rest = rest.split_once('\n').map_or("", |(_, next)| next);
    }
    loop {
        let Some(start) = rest
            .trim_start()
            .strip_prefix('#')
            .and_then(|s| s.trim_start().strip_prefix('!'))
            .and_then(|s| s.trim_start().strip_prefix('['))
        else {
            return Ok(false);
        };
        let mut depth = 1usize;
        let end = start
            .char_indices()
            .find_map(|(pos, c)| {
                match c {
                    '[' => depth += 1,
                    ']' => depth -= 1,
                    _ => {}
                }
                (depth == 0).then_some(pos)
            })
            .ok_or("unterminated crate attribute")?;
        let (attr, tail) = start.split_at(end);
        let bytes = || attr.bytes().filter(|b| !b.is_ascii_whitespace());
        if [
            "no_std",
            "cfg_attr(not(test),no_std)",
            "cfg_attr(not(test),no_std,)",
        ]
        .iter()
        .any(|spelling| bytes().eq(spelling.bytes()))
        {
            return Ok(true);
        }
        if attr
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| word == "no_std")
        {
            return Err("use #![no_std] or #![cfg_attr(not(test), no_std)] for a production library promise".into());
        }
        rest = tail.strip_prefix(']').ok_or("invalid crate attribute")?;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Library {
    Std,
    NoStd,
    UnsupportedNoStd,
}

fn declaration(admission: &Alloc, root: &Path, name: &str) -> Result<Option<Library>> {
    let Some((source, target_library)) = library_path(admission, root, name)? else {
        return Ok(None);
    };
    use std::io::Read;
    let io = |e| message(admission, format_args!("{}: {e}", source.display()));
    let mut first = [0u8; 4096];
    let count = fs::File::open(&source)
        .and_then(|mut f| f.read(&mut first))
        .map_err(io)?;
    let prefix = first.get(..count).ok_or("invalid crate-root read length")?;
    let prefix = match std::str::from_utf8(prefix) {
        Ok(s) => s,
        Err(e) => std::str::from_utf8(prefix.get(..e.valid_up_to()).unwrap_or_default())
            .map_err(|_| "invalid crate-root encoding")?,
    };
    let classify = |promise| {
        Some(match (promise, target_library) {
            (false, _) => Library::Std,
            (true, true) => Library::NoStd,
            (true, false) => Library::UnsupportedNoStd,
        })
    };
    if let Some(answer) = simple_preamble(prefix) {
        return Ok(classify(answer));
    }
    let text = fs::read_to_string(&source)
        .map_err(|e| message(admission, format_args!("{}: {e}", source.display())))?;
    source_declares(&text)
        .map(classify)
        .map_err(|e| message(admission, format_args!("{}: {e}", source.display())))
}

pub(super) fn declares(admission: &Alloc, root: &Path, name: &str) -> Result<bool> {
    Ok(matches!(
        declaration(admission, root, name)?,
        Some(Library::NoStd | Library::UnsupportedNoStd)
    ))
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(admission: &Alloc, root: &Path) -> Result<Self> {
        let parent = path(admission, root, format_args!("target"))?;
        let io = |e| message(admission, format_args!("create no-std scratch: {e}"));
        fs::create_dir_all(&parent).map_err(io)?;
        for n in 0..128 {
            let name = path(
                admission,
                &parent,
                format_args!("no-std-{}-{n}", std::process::id()),
            )?;
            match fs::DirBuilder::new().mode(0o700).create(&name) {
                Ok(()) => return Ok(Self(name)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io(e)),
            }
        }
        Err("no-std scratch names exhausted".into())
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("remove {}: {e}", self.0.display());
        }
    }
}

struct Probe {
    _scratch: Scratch,
    host: String,
    flags: String,
    target_dir: PathBuf,
    rustc: std::ffi::OsString,
}
impl Probe {
    fn new(admission: &Alloc, root: &Path) -> Result<Self> {
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let host = text_output(
            admission,
            Command::new(&rustc)
                .current_dir(root)
                .args(["--print", "host-tuple"]),
        )?;
        let host = host.trim();
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("invalid rustc host triple".into());
        }
        let libs = text_output(
            admission,
            Command::new(&rustc).current_dir(root).args([
                "--target",
                host,
                "--print",
                "target-libdir",
            ]),
        )?;
        let io = |e| message(admission, format_args!("set up no-std sysroot: {e}"));
        let scratch = Scratch::new(admission, root)?;
        let dir = path(
            admission,
            &scratch.0,
            format_args!("lib/rustlib/{host}/lib"),
        )?;
        fs::create_dir_all(&dir).map_err(io)?;
        let mut found = [false; 3];
        for entry in fs::read_dir(libs.trim()).map_err(io)? {
            let entry = entry.map_err(io)?;
            let file = entry.file_name();
            let Some(file) = file.to_str() else { continue };
            let Some((kind, suffix)) = file.split_once('-') else {
                continue;
            };
            let Some((hash, ext)) = suffix.split_once('.') else {
                continue;
            };
            if hash.is_empty()
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                || !matches!(ext, "rlib" | "rmeta")
            {
                continue;
            }
            if let Some((_, have)) = ["libcore", "liballoc", "libcompiler_builtins"]
                .into_iter()
                .zip(found.iter_mut())
                .find(|(k, _)| *k == kind)
            {
                symlink(entry.path(), path(admission, &dir, format_args!("{file}"))?)
                    .map_err(io)?;
                *have |= ext == "rlib";
            }
        }
        if !found.into_iter().all(|f| f) {
            return Err("rustc sysroot lacks core, alloc or compiler_builtins".into());
        }
        if scratch.0.as_os_str().as_encoded_bytes().contains(&0x1f) {
            return Err("no-std scratch path contains the Cargo rustflag separator".into());
        }
        let flags = allocation::format_in(
            admission,
            format_args!("--sysroot\x1f{}", scratch.0.display()),
        )
        .map_err(|_| String::new())?;
        let target_dir = path(admission, &scratch.0, format_args!("artifacts"))?;
        let host = allocation::string_in(admission, host).map_err(|_| String::new())?;
        Ok(Self {
            _scratch: scratch,
            host,
            flags,
            target_dir,
            rustc,
        })
    }

    fn check(
        &self,
        admission: &Alloc,
        root: &Path,
        name: &str,
        jobs: Option<BuildJobs<'_>>,
    ) -> Result<()> {
        for profile in ["dev", "release"] {
            self.check_profile(admission, root, name, profile, jobs)?;
        }
        Ok(())
    }

    fn check_profile(
        &self,
        admission: &Alloc,
        root: &Path,
        name: &str,
        profile: &str,
        jobs: Option<BuildJobs<'_>>,
    ) -> Result<()> {
        let manifest = path(admission, root, format_args!("{name}/Cargo.toml"))?;
        let mut cmd = Command::new("cargo");
        if let Some(jobs) = jobs {
            crate::host_bin::preflight_environment(&mut cmd, jobs);
        }
        let result = output(
            admission,
            cmd.current_dir(root)
                .args([
                    "check",
                    "--profile",
                    profile,
                    "--frozen",
                    "--lib",
                    "--message-format=json",
                    "--manifest-path",
                ])
                .arg(manifest)
                .arg("--target")
                .arg(&self.host)
                .arg("--target-dir")
                .arg(&self.target_dir)
                .env("CARGO_ENCODED_RUSTFLAGS", &self.flags)
                .env("RUSTC", &self.rustc)
                .env("CARGO_TERM_COLOR", "never"),
        )?;
        if result.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&result.stderr);
        let mut first_error = None;
        let stdout = std::str::from_utf8(&result.stdout)
            .map_err(|_| "invalid UTF-8 in Cargo diagnostics")?;
        for record in stdout.lines() {
            let data = crate::json::parse(record)?;
            if data.get("reason").and_then(|f| f.as_str()) != Some("compiler-message") {
                continue;
            }
            let Some(diagnostic) = data
                .get("message")
                .filter(|m| m.get("level").and_then(|f| f.as_str()) == Some("error"))
            else {
                continue;
            };
            let detail = diagnostic
                .get("message")
                .and_then(|f| f.as_str())
                .ok_or("missing rustc diagnostic text")?;
            let owner = data
                .get("package_id")
                .and_then(|f| f.as_str())
                .ok_or("missing Cargo diagnostic package")?;
            let code = diagnostic
                .get("code")
                .and_then(|f| f.get("code"))
                .and_then(|f| f.as_str());
            if needs_std(code, detail) {
                return Err(message(
                    admission,
                    format_args!("requires std ({profile}): {owner}: {detail}"),
                ));
            }
            if first_error.is_none() {
                first_error = Some(message(
                    admission,
                    format_args!("{profile} check failed: {owner}: {detail}"),
                ));
            }
        }
        if let Some(detail) = first_error {
            return Err(detail);
        }
        if let Some(reason) = stderr.lines().find(|line| {
            line.starts_with("error:") && line.contains("lock file") && line.contains("--frozen")
        }) {
            return Err(message(admission, format_args!("lockfile: {reason}")));
        }
        let first = stderr
            .lines()
            .find(|line| line.starts_with("error:"))
            .unwrap_or(stderr.trim());
        Err(message(
            admission,
            format_args!("{profile} check failed ({}): {first}", result.status),
        ))
    }
}

fn needs_std(code: Option<&str>, text: &str) -> bool {
    match code {
        Some("E0463") => text == "can't find crate for `std`",
        Some("E0432") => {
            text == "unresolved import `std`" || text.starts_with("unresolved import `std::")
        }
        Some("E0433") => {
            text.contains("`std`")
                && (text.contains("unlinked crate")
                    || text.contains("undeclared crate")
                    || text.contains("cannot find module or crate"))
        }
        _ => false,
    }
}

/// One probe for every library a run checks: a dependency is compiled for
/// the first that needs it, and its artifacts go when the run does. The
/// first check makes it, in a directory that did not exist.
#[derive(Default)]
pub(super) struct Shared(std::sync::OnceLock<Result<Probe>>);

impl Shared {
    fn probe(&self, admission: &Alloc, root: &Path) -> Result<&Probe> {
        self.0
            .get_or_init(|| Probe::new(admission, root))
            .as_ref()
            .map_err(|e| message(admission, format_args!("{e}")))
    }
}

pub(super) fn run(admission: &Alloc, root: &Path, selected: Option<&str>) -> Result<()> {
    let report = &mut std::io::stdout().lock();
    inventory(admission, root, selected, &Shared::default(), None, report)
}

/// One preflight command: check `name` with the run's probe and jobs.
pub(super) fn preflight(
    admission: &Alloc,
    root: &Path,
    name: &str,
    shared: &Shared,
    jobs: BuildJobs<'_>,
    report: &mut impl Write,
) -> Result<()> {
    inventory(admission, root, Some(name), shared, Some(jobs), report)
}

fn inventory(
    admission: &Alloc,
    root: &Path,
    selected: Option<&str>,
    shared: &Shared,
    jobs: Option<BuildJobs<'_>>,
    report: &mut impl Write,
) -> Result<()> {
    let crates = crate::crate_policy::discover_gate_crates(root)?;
    let selected_library = if let Some(name) = selected {
        if !crates.iter().any(|c| c.name == name) {
            return Err(message(
                admission,
                format_args!("unknown roster crate {name}"),
            ));
        }
        match declaration(admission, root, name)? {
            Some(library @ (Library::NoStd | Library::UnsupportedNoStd)) => Some(library),
            _ => {
                return Err(message(
                    admission,
                    format_args!("{name} has no declared no_std library"),
                ))
            }
        }
    } else {
        None
    };
    let probe = shared.probe(admission, root)?;
    let io = |e| message(admission, format_args!("write no-std inventory: {e}"));
    writeln!(
        report,
        "Library\tDeclaration\tProduction check ({}, dev and release)",
        probe.host
    )
    .map_err(io)?;
    let mut failed = false;
    for krate in crates
        .iter()
        .filter(|c| selected.is_none_or(|s| s == c.name))
    {
        let name = &krate.name;
        let lib = match selected_library {
            Some(lib) => Some(lib),
            None => declaration(admission, root, name)?,
        };
        match lib {
            Some(Library::UnsupportedNoStd) => {
                writeln!(
                    report,
                    "{name}\tno_std\tFAIL host-only or unsupported library crate type"
                )
                .map_err(io)?;
                failed = true;
            }
            Some(Library::NoStd) => match probe.check(admission, root, name, jobs) {
                Ok(()) => writeln!(report, "{name}\tno_std\tPASS").map_err(io)?,
                Err(e) => {
                    writeln!(report, "{name}\tno_std\tFAIL {}", super::error_text(&e))
                        .map_err(io)?;
                    failed = true;
                }
            },
            Some(Library::Std) => writeln!(report, "{name}\tstd\t—").map_err(io)?,
            None => (),
        }
    }
    report.flush().map_err(io)?;
    if failed {
        Err("declared no_std library failed its production build".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_root_promises_ignore_comments_strings_and_nested_modules() {
        for source in [
            "#![no_std]",
            "#!/usr/bin/env rustc\n#![no_std]",
            "/* law */ # // gap\n ! [ cfg_attr( not(test), no_std, ) ]",
            "#![doc = r#\"a ] in documentation\"#]\n#![no_std]",
        ] {
            assert_eq!(source_declares(source).unwrap(), true, "{source}");
        }
        for source in [
            "//! #![no_std]\nuse std::fs;",
            "#![doc = r#\"#![no_std]\"#]\npub fn f() {}",
            "mod inner { #![no_std] }",
        ] {
            assert_eq!(source_declares(source).unwrap(), false, "{source}");
        }
        assert!(source_declares("#![cfg_attr(unix, no_std)]").is_err());
    }

    #[test]
    fn cargo_library_selection_honors_custom_root_and_package_autolib() {
        assert_eq!(manifest_library("[package]\nautolib=false").unwrap(), None);
        assert_eq!(manifest_library("[package]\nautolib=false\n[ lib ]\n'path' = 'pure#.rs' # root\n[[bin]]\npath='main.rs'").unwrap(), Some(LibTarget { source:"pure#.rs", explicit:true, target_library:true }));
        assert_eq!(
            manifest_library("[package]\n[[bin]]\npath='main.rs'").unwrap(),
            Some(LibTarget {
                source: "src/lib.rs",
                explicit: false,
                target_library: true
            })
        );
        for header in ["[lib", "[[lib]", "[lib]]", "[]", "[lib] x"] {
            assert!(manifest_library(header).is_err(), "{header}");
        }
        assert!(manifest_library("lib.path = 'other.rs'").is_err());
        assert!(manifest_library("\"lib\".path = 'other.rs'").is_err());
        for mode in ["proc-macro = true", "crate-type = ['proc-macro']"] {
            assert!(
                !manifest_library(&format!("[lib]\n{mode}"))
                    .unwrap()
                    .unwrap()
                    .target_library
            );
        }
        assert!(manifest_library("[lib]\npath = 9").is_err());
        assert!(manifest_library("[lib]\npath = '/absolute'").is_err());
    }

    fn krate(root: &Path, name: &str, tables: &str, source: &str) {
        let dir = root.join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"),format!("[package]\nname=\"{name}\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[workspace]\n{tables}")).unwrap();
        fs::write(dir.join("src/lib.rs"), source).unwrap();
    }

    #[test]
    fn resolves_in_tree_parents_and_refuses_escapes_links_and_nonregular_files() {
        use std::os::fd::AsRawFd;

        let root = crate::test_temp::TempDir::new("td-no-std-root-paths").unwrap();
        let policy = &Alloc::UNLIMITED;
        krate(&root, "td-a", "[lib]\npath = '../td-b/src/lib.rs'\n", "");
        krate(&root, "td-b", "", "#![no_std]\n");
        assert!(declares(policy, &root, "td-a").unwrap());
        let resolve = |rel| roster_file(policy, &root, "td-a", rel);
        let a = root.join("td-a");
        symlink("../td-b/src/lib.rs", a.join("link.rs")).unwrap();
        symlink("../td-b/src", a.join("linked-dir")).unwrap();
        // A disk-backed TMPDIR can exceed the Unix socket address length.
        let dir = fs::File::open(&a).unwrap();
        let socket = format!("/proc/self/fd/{}/socket", dir.as_raw_fd());
        std::os::unix::net::UnixListener::bind(socket).unwrap();
        for bad in [
            "../../outside.rs",
            "link.rs",
            "linked-dir/lib.rs",
            "linked-dir/../src/lib.rs",
            "socket",
            "src",
            ".",
        ] {
            assert!(resolve(bad).is_err(), "{bad}");
        }
        assert!(resolve("src/missing.rs").unwrap().is_none());
    }

    #[test]
    fn inventory_validates_selection_before_output_and_propagates_write_failures() {
        let root = crate::test_temp::TempDir::new("td-no-std-report").unwrap();
        let policy = &Alloc::UNLIMITED;
        krate(&root, "td-host", "", "pub fn hello() {}\n");
        let shared = Shared::default();
        let mut buffer = Vec::new();
        for (name, reason) in [
            ("td-missing", "unknown roster"),
            ("td-host", "no declared no_std"),
        ] {
            let red = inventory(policy, &root, Some(name), &shared, None, &mut buffer).unwrap_err();
            assert!(red.contains(reason), "{red}");
            assert!(buffer.is_empty());
            assert!(!root.join("target").exists());
        }
        krate(
            &root,
            "td-macro",
            "[lib]\nproc-macro = true\n",
            &format!("//! {}\n#![no_std]\n", "p".repeat(4200)),
        );
        let mut full = fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        assert!(
            inventory(policy, &root, Some("td-macro"), &shared, None, &mut full)
                .unwrap_err()
                .contains("write no-std inventory")
        );
        assert!(inventory(policy, &root, None, &shared, None, &mut buffer).is_err());
        let report = std::str::from_utf8(&buffer).unwrap();
        assert!(report.contains("td-host\tstd\t—"));
        assert!(report.contains("td-macro\tno_std\tFAIL host-only"));
    }

    #[test]
    fn native_production_closure_excludes_dev_dependencies_and_refuses_std_and_stale_locks() {
        let root = crate::test_temp::TempDir::new("td-no-std-probe").unwrap();
        let admission = &Alloc::UNLIMITED;
        krate(
            &root,
            "td-leaf",
            "",
            "#![no_std]\nextern crate alloc;\npub use alloc::vec::Vec;",
        );
        krate(&root, "td-host", "", "pub use std::fs::File;");
        krate(&root,"td-app","[dependencies]\ntd-leaf = { path = \"../td-leaf\" }\n[dev-dependencies]\ntd-host = { path = \"../td-host\" }\n","#![cfg_attr(not(test), no_std)]\npub use td_leaf::Vec;");
        let probe = Probe::new(admission, &root).unwrap();
        let check = || probe.check(admission, &root, "td-app", None);
        let app = root.join("td-app");
        fs::write(app.join("build.rs"),r#"fn main() { println!("cargo:rustc-env=CHECKED_BUILD_RS={}", std::env::var("PROFILE").unwrap()); }"#).unwrap();
        fs::write(app.join("src/lib.rs"),"#![no_std]\npub use td_leaf::Vec;\npub const HOST_PROFILE: &str = env!(\"CHECKED_BUILD_RS\");").unwrap();
        assert!(check().unwrap_err().contains("lockfile:"));
        assert!(Command::new("cargo")
            .current_dir(&app)
            .args(["generate-lockfile", "--offline"])
            .status()
            .unwrap()
            .success());
        check().unwrap();
        fs::write(
            root.join("td-leaf/src/lib.rs"),
            "#![no_std]\n#[cfg(all(target_os=\"linux\",not(debug_assertions)))] extern crate std;\nextern crate alloc; pub use alloc::vec::Vec;",
        )
        .unwrap();
        let red = check().unwrap_err();
        assert!(
            red.contains("requires std (release)") && red.contains("td-leaf"),
            "{red}"
        );
        for import in [
            "pub use std as host;",
            "pub fn now() { let _ = std::time::SystemTime::now(); }",
        ] {
            fs::write(
                root.join("td-leaf/src/lib.rs"),
                format!("#![no_std]\nextern crate alloc; pub use alloc::vec::Vec;\n{import}"),
            )
            .unwrap();
            let red = check().unwrap_err();
            assert!(
                red.contains("requires std (dev)") && red.contains("td-leaf"),
                "{red}"
            );
        }
        fs::write(root.join("td-leaf/src/lib.rs"),"#![no_std]\n#[deprecated(note=\"error in warning\")] pub fn old() {}\npub fn bad() -> u8 { old(); false }").unwrap();
        let red = check().unwrap_err();
        assert!(
            red.contains("td-leaf") && red.contains("mismatched types"),
            "{red}"
        );
        fs::write(root.join("td-app/Cargo.lock"), "version = 4\n").unwrap();
        assert!(check().unwrap_err().contains("lockfile:"));
        assert_eq!(
            fs::read_to_string(app.join("Cargo.lock")).unwrap(),
            "version = 4\n"
        );
    }

    /// A run's `no-std` commands check through one probe, so a dependency
    /// two libraries share is compiled once for each profile, and each
    /// still answers for its own library: one that needs std fails alone.
    #[test]
    fn preflight_checks_share_one_probe_and_fail_apart() {
        use crate::affected as runner;
        let root = crate::test_temp::TempDir::new("td-no-std-shared").unwrap();
        krate(&root, "td-leaf", "", "#![no_std]\npub fn leaf() {}\n");
        let leaf = "[dependencies]\ntd-leaf = { path = \"../td-leaf\" }\n";
        for (name, source) in [
            ("td-bad", "#![no_std]\npub use std::fs::File;\n"),
            ("td-good", "#![no_std]\npub use td_leaf::leaf;\n"),
            ("td-more", "#![no_std]\npub use td_leaf::leaf;\n"),
        ] {
            krate(&root, name, leaf, source);
            fs::write(
                root.join(name).join("build.rs"),
                "fn main() { std::fs::write(\"ran\", \"\").unwrap(); }",
            )
            .unwrap();
            assert!(Command::new("cargo")
                .current_dir(root.join(name))
                .args(["generate-lockfile", "--offline"])
                .status()
                .unwrap()
                .success());
        }
        let tools = runner::SharedTools::default();
        let jobs = BuildJobs {
            count: "1",
            makeflags: None,
            libraries: None,
            hidden: None,
        };
        for (name, code, answer) in [
            ("td-bad", 1, "td-bad\tno_std\tFAIL requires std (dev): "),
            ("td-good", 0, "td-good\tno_std\tPASS\n"),
            ("td-more", 0, "td-more\tno_std\tPASS\n"),
        ] {
            let line = format!("td-builder no-std --manifest-path {name}/Cargo.toml");
            let leg =
                runner::CargoLeg::member(&Alloc::UNLIMITED, name, runner::CargoAction::NoStd, line)
                    .unwrap();
            let (got, output) = runner::run_cargo_captured(
                &Alloc::UNLIMITED,
                &root,
                &leg,
                jobs,
                &tools,
                &mut crate::native_tests::NativeTimes::default(),
                false,
            );
            let output = String::from_utf8(output).unwrap();
            assert_eq!(got, code, "{output}");
            assert!(output.contains(answer), "{output}");
        }
        fn metadata(dir: &Path, count: &mut usize) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let name = entry.file_name();
                let name = name.to_str().unwrap();
                *count += usize::from(name.starts_with("libtd_leaf-") && name.ends_with(".rmeta"));
                if entry.file_type().unwrap().is_dir() {
                    metadata(&entry.path(), count);
                }
            }
        }
        let probes = || fs::read_dir(root.join("target")).unwrap().count();
        assert_eq!(probes(), 1);
        let mut compiled = 0;
        metadata(&root.join("target"), &mut compiled);
        assert_eq!(compiled, 2, "once for each profile");
        drop(tools);
        assert_eq!(probes(), 0, "the run's artifacts outlived it");

        // The runner goes on to the libraries after one that fails.
        for name in ["td-bad", "td-good", "td-more"] {
            fs::remove_file(root.join(name).join("ran")).unwrap();
        }
        let lines = ["td-bad", "td-good", "td-more"]
            .map(|name| format!("td-builder no-std --manifest-path {name}/Cargo.toml"));
        assert_eq!(runner::run_cargo_groups_with(&root, &lines, false, None), 1);
        assert!(root.join("td-more/ran").exists());
        assert_eq!(probes(), 0);
    }
}
