#![forbid(unsafe_code)]

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

mod admin;
mod apply;
#[path = "../../engine/src/boot_info.rs"]
#[allow(dead_code, reason = "the updater writes deployment metadata")]
mod boot_info;
#[path = "../../engine/src/boot_info_source.rs"]
mod boot_info_source;
#[path = "../../engine/src/cpio.rs"]
#[allow(dead_code, reason = "the updater writes a data appendix")]
mod cpio;
#[path = "../../engine/src/native_cache.rs"]
mod native_cache;
#[path = "../../td-boot/src/protocol.rs"]
#[allow(dead_code, reason = "shared boot deployment contract")]
mod protocol;
#[path = "../../engine/src/sha256.rs"]
#[allow(dead_code, reason = "shared streaming SHA-256 implementation")]
mod sha256;
#[path = "../../td-fs/src/private_dir.rs"]
mod td_fs;
#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
#[allow(dead_code, reason = "shared test scratch owner")]
mod temp_dir;
mod upstream;

// The service bundle installer and the shared source it mounts, which names
// these modules at the crate root (SERVICES.md).
#[path = "../../td-alloc/src/lib.rs"]
#[allow(dead_code, reason = "the installer grows its text through td-alloc")]
mod allocation;
#[path = "../../engine/src/bundle_tree.rs"]
#[allow(dead_code, reason = "the installer checks an exported tree alone")]
mod bundle_tree;
#[path = "../../engine/src/nar.rs"]
#[allow(dead_code, reason = "the installer passes its own allowance")]
mod nar;
#[path = "../../engine/src/service_bundle.rs"]
#[allow(dead_code, reason = "shared service bundle manifest and tree rules")]
mod service_bundle;
mod service_store;
#[cfg(test)]
use temp_dir as test_temp;

type Result<T> = std::result::Result<T, String>;
const SOURCE: &str = "/run/td-volume/td/source";
// Linux x86_64; std opens File descriptors close-on-exec.
const O_NOFOLLOW: i32 = 0x20000;
const O_NONBLOCK: i32 = 0x800;
const TARGET: &str = "x86_64-unknown-linux-gnu";
const HELP: &str = "usage: td-update [install | build | init | trust-image DIRECTORY SHA256]\n\n  install  Build this checkout and request installation (the default).\n  build    Build without installing.\n  init     Clone the bundled release into ~/src/td if absent.\n  trust-image DIRECTORY SHA256  Request one exact image installation; publisher trust is unchanged.\n\nInstallation requires secure-attention confirmation. Restart afterwards to boot it.\n";

fn io<T>(result: std::io::Result<T>, action: &str) -> Result<T> {
    result.map_err(|e| format!("{action}: {e}"))
}

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("inspect {}: {e}", path.display())),
    }
}

fn source_lock(home: &Path) -> Result<File> {
    let uid = io(fs::metadata("/proc/self"), "read current UID")?.uid();
    let state = home.join(".td-update");
    td_fs::private_dir(&state).map_err(|e| format!("source state: {e}"))?;
    let file = io(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(state.join("source.lock")),
        "open source initialization lock",
    )?;
    let metadata = io(file.metadata(), "inspect source initialization lock")?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err("source initialization lock has an unexpected owner, type or mode".into());
    }
    file.try_lock()
        .map_err(|e| format!("source initialization or a Git worker is still active: {e}"))?;
    Ok(file)
}

fn git(tool: &Path, directory: &Path) -> Command {
    let mut command = Command::new(tool);
    command
        .env_clear()
        .env("PATH", "/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["--no-replace-objects", "-C"])
        .arg(directory)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "init.templateDir=",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "submodule.recurse=false",
            "-c",
            "transfer.fsckObjects=true",
        ]);
    command
}

fn run_git(command: &mut Command, lease: &File, action: &str) -> Result<String> {
    let mut diagnostics = io(lease.try_clone(), "retain Git worker lease")?;
    io(diagnostics.set_len(0), "clear Git diagnostics")?;
    io(diagnostics.rewind(), "rewind Git diagnostics")?;
    // Workers retain this same lock even if initialization is interrupted.
    command
        .stdin(Stdio::from(io(lease.try_clone(), "retain source lease")?))
        .stderr(Stdio::from(diagnostics));
    let mut child = io(command.stdout(Stdio::piped()).spawn(), action)?;
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .ok_or("Git stdout was not captured".to_string())
        .and_then(|stdout| {
            io(
                stdout.take(4097).read_to_end(&mut bytes),
                "read Git metadata",
            )
        });
    if result.is_err() || bytes.len() > 4096 {
        let _ = child.kill();
        let _ = child.wait();
        result?;
        return Err(format!("{action} returned oversized metadata"));
    }
    let status = io(child.wait(), "wait for Git")?;
    if !status.success() {
        return Err(format!(
            "{action} failed ({status}); see ~/.td-update/source.lock"
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("{action} returned non-UTF-8 metadata"))
}

fn revision(source: &Path) -> Result<String> {
    let file = io(
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(source.join("revision")),
        "open release revision",
    )?;
    if !io(file.metadata(), "inspect release revision")?.is_file() {
        return Err("release revision must be a regular file".into());
    }
    let mut bytes = Vec::new();
    io(
        file.take(66).read_to_end(&mut bytes),
        "read release revision",
    )?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "release revision is not UTF-8")?;
    let commit = text
        .strip_suffix('\n')
        .ok_or("release revision is not newline terminated")?;
    if !matches!(commit.len(), 40 | 64)
        || !commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("release revision must be a lowercase Git commit ID".into());
    }
    Ok(commit.to_string())
}

fn sync_tree(path: &Path, remaining: &mut usize, depth: usize) -> Result<()> {
    if depth > 64 || *remaining == 0 {
        return Err("source checkout exceeds initialization tree bounds".into());
    }
    *remaining -= 1;
    let metadata = io(fs::symlink_metadata(path), "inspect source checkout")?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in io(fs::read_dir(path), "enumerate source checkout")? {
            sync_tree(
                &io(entry, "read source entry")?.path(),
                remaining,
                depth + 1,
            )?;
        }
    } else if !metadata.is_file() {
        return Err("source checkout contains a special file".into());
    }
    io(
        File::open(path).and_then(|f| f.sync_all()),
        "sync source checkout",
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Initialization {
    Unavailable,
    Existing,
    Created,
}

fn initialize(source: &Path, home: &Path, tool: &Path) -> Result<Initialization> {
    let destination = home.join("src/td");
    if present(&destination)? {
        return Ok(Initialization::Existing);
    }
    if !present(source)? {
        return Ok(Initialization::Unavailable);
    }
    let lease = source_lock(home)?;
    if present(&destination)? {
        return Ok(Initialization::Existing);
    }
    let commit = revision(source)?;
    let upstream = upstream::read(source)?;
    let bundle = source.join("repository.bundle");
    if !io(fs::symlink_metadata(&bundle), "inspect release bundle")?.is_file() {
        return Err("release bundle must be a regular file".into());
    }
    let parent = home.join("src");
    match DirBuilder::new().mode(0o700).create(&parent) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && parent.is_dir() => {}
        Err(error) => return Err(format!("create source parent: {error}")),
    }
    let staging = parent.join(".td-update-source.tmp");
    if present(&staging)? {
        if !io(
            fs::symlink_metadata(&staging),
            "inspect interrupted source checkout",
        )?
        .is_dir()
        {
            return Err("reserved source staging path is not a directory".into());
        }
        io(
            fs::remove_dir_all(&staging),
            "remove interrupted source checkout",
        )?;
    }
    let heads = run_git(
        git(tool, home).args(["bundle", "list-heads"]).arg(&bundle),
        &lease,
        "inspect release bundle heads",
    )?;
    if heads != format!("{commit} HEAD\n") {
        return Err("release bundle does not name the recorded commit".into());
    }
    run_git(
        git(tool, home)
            .args(["clone", "--no-checkout", "--no-hardlinks", "--"])
            .arg(&bundle)
            .arg(&staging),
        &lease,
        "clone bundled source",
    )?;
    let branch = upstream
        .as_ref()
        .map(|value| value.branch.as_str())
        .unwrap_or("main");
    run_git(
        git(tool, &staging).args(["switch", "--create", branch, &commit]),
        &lease,
        "check out release source",
    )?;
    run_git(
        git(tool, &staging).args(["remote", "remove", "origin"]),
        &lease,
        "remove bootstrap-only Git remote",
    )?;
    if let Some(upstream) = &upstream {
        run_git(
            git(tool, &staging).args(["remote", "add", "origin", &upstream.origin]),
            &lease,
            "configure source origin",
        )?;
        for (key, value) in [
            (format!("branch.{branch}.remote"), "origin".to_string()),
            (
                format!("branch.{branch}.merge"),
                format!("refs/heads/{branch}"),
            ),
        ] {
            run_git(
                git(tool, &staging).args(["config", "--local", &key, &value]),
                &lease,
                "configure source tracking branch",
            )?;
        }
    }
    let actual = run_git(
        git(tool, &staging).args(["rev-parse", "HEAD"]),
        &lease,
        "verify source commit",
    )?;
    if actual != format!("{commit}\n") {
        return Err("cloned source does not match the release commit".into());
    }
    sync_tree(&staging, &mut 200_000, 0)?;
    if present(&destination)? {
        io(
            fs::remove_dir_all(&staging),
            "remove superseded source staging",
        )?;
        return Ok(Initialization::Existing);
    }
    io(
        fs::rename(&staging, &destination),
        "publish release source checkout",
    )?;
    io(
        File::open(&parent).and_then(|f| f.sync_all()),
        "sync source parent",
    )?;
    Ok(Initialization::Created)
}

fn command(program: &Path, directory: &Path, home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(directory)
        .env_clear()
        .env("PATH", "/bin")
        .env("HOME", home)
        .env("TMPDIR", "/tmp")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    command
}

fn success(command: &mut Command, action: &str) -> Result<()> {
    let status = io(command.status(), action)?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{action} failed ({status})"))
    }
}

fn installed_profile() -> Result<&'static str> {
    let release = admin::read(Path::new("/etc/os-release"), 4096)?;
    profile_from_os_release(&release)
}

fn profile_from_os_release(release: &str) -> Result<&'static str> {
    let mut variants = release
        .lines()
        .filter_map(|line| line.strip_prefix("VARIANT_ID="));
    match (variants.next(), variants.next()) {
        (Some("system-x86-64"), None) => Ok("system-x86-64"),
        (Some("server-x86-64"), None) => Ok("server-x86-64"),
        (Some("builder-server-x86-64"), None) => Ok("builder-server-x86-64"),
        (Some("forge-server-x86-64"), None) => Ok("forge-server-x86-64"),
        _ => Err("expected one supported VARIANT_ID in /etc/os-release".into()),
    }
}

fn build(root: &Path, home: &Path) -> Result<PathBuf> {
    let profile = installed_profile()?;
    let source = boot_info_source::capture(root)?;
    let target = root
        .join(".td-build-cache/update-tools")
        .join(native_cache::key(&[
            Path::new("/bin/cargo"),
            Path::new("/bin/rustc"),
            Path::new("/bin/cc"),
        ])?);
    let deployment = build_with_tools(
        root,
        home,
        Path::new("/bin/cargo"),
        Path::new("/bin/td-feed"),
        &target,
        profile,
    )?;
    let info = boot_info_source::finish(root, &source)?;
    let parent = root.join(".td-build-cache/update-deployments");
    td_fs::private_dir(&parent).map_err(|e| format!("deployment assembly directory: {e}"))?;
    eprintln!("td-update: assembling {}", info.label()?);
    let output = boot_info_source::cached(&deployment, &parent, &info)?;
    eprintln!("td-update: built deployment {}", output.display());
    Ok(output)
}

fn build_with_tools(
    root: &Path,
    home: &Path,
    cargo: &Path,
    feed: &Path,
    target: &Path,
    profile: &str,
) -> Result<PathBuf> {
    for path in [
        "builder/Cargo.toml",
        "recipes/Cargo.toml",
        "net/Cargo.lock",
        "Cargo.lock",
        "AGENTS.md",
    ] {
        if !root.join(path).is_file() {
            return Err("run ./update build from the td checkout root".into());
        }
    }
    eprintln!("td-update: preparing build tools from this checkout");
    // Stage0 placement, inside `warm`, wants this builder too: built with
    // its settings, Cargo there finds the work done.
    let mut tools = command(cargo, root, home);
    native_cache::configure(&mut tools, Path::new("/bin/cc"))?;
    success(
        tools
            .args([
                "build",
                "--offline",
                "--frozen",
                "--release",
                "--workspace",
                "--bin",
                "td-builder",
                "--bin",
                "td-recipe-eval",
                "--target",
                TARGET,
                "--target-dir",
            ])
            .arg(target)
            .env("RUSTC", "/bin/rustc")
            .env("RUSTDOC", "/bin/rustdoc"),
        "build native update tools",
    )?;
    let bin = target.join(TARGET).join("release");
    // The new fetch tool needs its locked sources before it can warm the graph.
    eprintln!("td-update: fetching build-tool dependencies");
    success(
        command(feed, root, home)
            .args(["warm", "crate-local", "net", "td-net"])
            .env("TD_ROOT", root)
            .env("TD_BUILDER_SELF", bin.join("td-builder")),
        "fetch native td-net dependencies",
    )?;
    eprintln!("td-update: preparing system sources and the fetch tool");
    success(
        command(&bin.join("td-recipe-eval"), root, home)
            .args(["warm", profile])
            .env("TD_BUILDER_SELF", bin.join("td-builder"))
            .env(native_cache::STAGE0_TARGET_ENV, target),
        "warm system",
    )?;
    eprintln!("td-update: building the system image");
    // The check host's memory grant sizes the build and reserves its memory.
    let builder = bin.join("td-builder");
    let mut child = io(
        command(&builder, root, home)
            .arg("build-with-budget")
            .arg(bin.join("td-recipe-eval"))
            .args(["build-run", profile])
            .env("TD_BUILDER_SELF", &builder)
            .stdout(Stdio::piped())
            .spawn(),
        "build system",
    )?;
    let result = child
        .stdout
        .take()
        .ok_or("missing build output".into())
        .and_then(|stdout| {
            build_output(
                BufReader::new(stdout),
                &mut std::io::stdout().lock(),
                profile,
            )
        });
    if result.is_err() {
        let _ = child.kill();
    }
    let status = io(child.wait(), "wait for system build")?;
    let output = result.map_err(|error| format!("{error} (system build status: {status})"))?;
    if !status.success() {
        return Err(format!("build system failed ({status})"));
    }
    Ok(output.join("deployment"))
}

fn build_output(
    mut input: impl BufRead,
    output: &mut impl Write,
    profile: &str,
) -> Result<PathBuf> {
    let mut deployment = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = io(
            input.by_ref().take(65537).read_until(b'\n', &mut line),
            "read build output",
        )?;
        if count == 0 {
            break;
        }
        if count > 65536 {
            return Err("system build emitted an oversized output line".into());
        }
        io(output.write_all(&line), "display build output")?;
        if let Some(receipt) = line.strip_prefix(b"TD_RECIPE_RUN_OUT ") {
            let path = receipt
                .strip_prefix(profile.as_bytes())
                .and_then(|suffix| suffix.strip_prefix(b" "))
                .ok_or("system build returned a receipt for an unexpected profile")?;
            if deployment.is_some() {
                return Err("system build returned duplicate output receipts".into());
            }
            let text = std::str::from_utf8(path).map_err(|_| "build output path is not UTF-8")?;
            let text = text
                .strip_suffix('\n')
                .ok_or("incomplete build output receipt")?;
            let path = Path::new(text);
            if !path.is_absolute()
                || text.contains('\0')
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err("invalid system build output path".into());
            }
            deployment = Some(path.to_path_buf());
        }
    }
    deployment.ok_or_else(|| "system build returned no output receipt".into())
}

fn install(root: &Path, home: &Path) -> Result<()> {
    let source = build(root, home)?;
    let deployment = deployment_digest(&source)?;
    request_install(root, home, &source, &deployment)
}

fn deployment_digest(source: &Path) -> Result<String> {
    let manifest = io(
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(source.join("manifest")),
        "open built manifest",
    )?;
    let metadata = io(manifest.metadata(), "inspect built manifest")?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > 4096 {
        return Err("built manifest is not a bounded regular file".into());
    }
    let mut bytes = Vec::new();
    io(
        manifest.take(4097).read_to_end(&mut bytes),
        "read built manifest",
    )?;
    if bytes.len() > 4096 {
        return Err("built manifest grew while reading".into());
    }
    Ok(sha256::hex_digest(&bytes))
}

fn request_install(root: &Path, home: &Path, source: &Path, deployment: &str) -> Result<()> {
    eprintln!("td-update: requesting installation of {deployment}");
    success(
        command(Path::new("/bin/td-authd"), root, home)
            .arg("request-update")
            .arg(source)
            .arg(deployment),
        "request system installation",
    )
}

fn run(args: &[String]) -> Result<()> {
    if let [verb, source, expected] = args {
        if verb == "trust-image" {
            if !protocol::valid_digest(expected.as_bytes()) {
                return Err("trust-image requires the exact deployment SHA-256".into());
            }
            let source = io(Path::new(source).canonicalize(), "resolve image directory")?;
            if deployment_digest(&source)? != *expected {
                return Err("image manifest differs from the explicitly trusted deployment".into());
            }
            let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
            return request_install(Path::new("/"), &home, &source, expected);
        }
    }
    if args.first().map(String::as_str) == Some("apply-operation") {
        let [_, expected] = args else {
            return Err("apply-operation requires exactly one approved deployment ID".into());
        };
        return apply::run(expected);
    }
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) && args.len() == 1 {
        return io(std::io::stdout().write_all(HELP.as_bytes()), "write help");
    }
    if args.len() > 1
        || !matches!(
            args.first().map(String::as_str),
            None | Some("init" | "build" | "install")
        )
    {
        return Err(HELP.into());
    }
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let home = io(home.canonicalize(), "resolve home")?;
    match args.first().map(String::as_str) {
        Some("init") if args.len() == 1 => {
            match initialize(Path::new(SOURCE), &home, Path::new("/bin/git"))? {
                Initialization::Unavailable => println!("td-update: no bundled source on this volume"),
                Initialization::Existing => println!("td-update: preserving ~/src/td"),
                Initialization::Created => println!("td-update: release source ready in ~/src/td; use git remote -v to inspect its update origin"),
            }
            Ok(())
        }
        Some("build") if args.len() == 1 => build(
            &io(std::env::current_dir(), "read current directory")?,
            &home,
        )
        .map(|_| ()),
        None | Some("install") => install(
            &io(std::env::current_dir(), "read current directory")?,
            &home,
        ),
        _ => Err(HELP.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let administrator = std::env::args().next().is_some_and(|name| {
        Path::new(&name)
            .file_name()
            .is_some_and(|name| name == "td-admin")
    });
    let result = if administrator {
        admin::run(&args)
    } else {
        run(&args)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let name = if administrator {
                "td-admin"
            } else {
                "td-update"
            };
            eprintln!("{name}: {error}");
            ExitCode::FAILURE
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
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn host_git() -> PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("git"))
            .find(|path| path.is_file())
            .expect("host Git")
    }

    struct Fixture(PathBuf, #[allow(dead_code)] Option<temp_dir::TempDir>);
    impl Fixture {
        fn new() -> Self {
            let owned = temp_dir::TempDir::new("td-update").unwrap();
            Self(owned.path().to_path_buf(), Some(owned))
        }
        fn git(&self, args: &[&str]) -> String {
            let output = Command::new("git")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        }
        fn export(&self, format: &str) -> PathBuf {
            self.git(&["init", "-b", "release", "--object-format", format]);
            fs::write(self.0.join("tracked"), "release source").unwrap();
            self.git(&["add", "tracked"]);
            self.git(&[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "-m",
                "release",
            ]);
            let source = self.0.join(".git/export");
            fs::create_dir(&source).unwrap();
            self.git(&[
                "bundle",
                "create",
                source.join("repository.bundle").to_str().unwrap(),
                "HEAD",
            ]);
            fs::write(source.join("revision"), self.git(&["rev-parse", "HEAD"])).unwrap();
            source
        }
    }
    #[test]
    #[ignore = "requires host rustc"]
    fn build_uses_fresh_helpers_and_stops_at_each_failed_phase() {
        let fixture = Fixture::new();
        for marker in [
            "builder/Cargo.toml",
            "recipes/Cargo.toml",
            "net/Cargo.lock",
            "Cargo.lock",
            "AGENTS.md",
        ] {
            let path = fixture.0.join(marker);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "fixture").unwrap();
        }
        let source = fixture.0.join("helper.rs");
        fs::write(&source, r#"
use std::{env, fs, io::Write, path::PathBuf};
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let root = env::current_dir().unwrap();
    assert_eq!(PathBuf::from(env::var_os("HOME").unwrap()), root);
    assert_eq!(env::var("PATH").unwrap(), "/bin");
    let bin = root.join(".td-build-cache/update-tools/x86_64-unknown-linux-gnu/release");
    let phase = if env::current_exe().unwrap().file_name().unwrap() == "cargo" {
        assert_eq!(&args[..13], ["build", "--offline", "--frozen", "--release", "--workspace",
            "--bin", "td-builder", "--bin", "td-recipe-eval", "--target",
            "x86_64-unknown-linux-gnu", "--target-dir", root.join(".td-build-cache/update-tools").to_str().unwrap()]);
        assert_eq!(args.len(), 13);
        assert_eq!(env::var("RUSTC").unwrap(), "/bin/rustc");
        assert_eq!(env::var("CARGO_PROFILE_RELEASE_LTO").unwrap(), "off");
        assert_eq!(env::var("RUSTC_WRAPPER").unwrap(), "");
        assert_eq!(env::var("RUSTC_WORKSPACE_WRAPPER").unwrap(), "");
        assert!(env::var("CARGO_ENCODED_RUSTFLAGS").unwrap().split('\u{1f}')
            .any(|flag| flag == "-Clinker=/bin/cc"));
        assert_eq!(env::var("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER").unwrap(), "/bin/cc");
        fs::create_dir_all(&bin).unwrap();
        for helper in ["td-builder", "td-recipe-eval"] {
            fs::copy(env::current_exe().unwrap(), bin.join(helper)).unwrap();
        }
        "cargo"
    } else if env::current_exe().unwrap().file_name().unwrap() == "td-feed" {
        assert_eq!(args, ["warm", "crate-local", "net", "td-net"]);
        assert_eq!(PathBuf::from(env::var_os("TD_ROOT").unwrap()), root);
        assert_eq!(PathBuf::from(env::var_os("TD_BUILDER_SELF").unwrap()), bin.join("td-builder"));
        "vendor"
    } else {
        let wrapped = env::current_exe().unwrap().file_name().unwrap() == "td-builder";
        let args = if wrapped {
            assert_eq!(&args[..2], ["build-with-budget", bin.join("td-recipe-eval").to_str().unwrap()]);
            &args[2..]
        } else {
            &args[..]
        };
        assert_eq!(args.len(), 2);
        assert_eq!(args[1], fs::read_to_string(root.join("profile")).unwrap());
        assert!(matches!(args[0].as_str(), "warm" | "build-run"), "unknown evaluator verb");
        assert_eq!(args[0] == "build-run", wrapped, "only the image build holds a compiler grant");
        assert_eq!(PathBuf::from(env::var_os("TD_BUILDER_SELF").unwrap()), bin.join("td-builder"));
        assert!(bin.join("td-builder").is_file());
        assert_eq!(env::var_os("TD_STAGE0_TARGET_DIR").map(PathBuf::from),
            (args[0] == "warm").then(|| root.join(".td-build-cache/update-tools")));
        args[0].as_str()
    };
    let mut log = fs::OpenOptions::new().append(true).create(true).open(root.join("calls")).unwrap();
    writeln!(log, "{phase}").unwrap();
    if fs::read_to_string(root.join("fail-phase")).unwrap_or_default() == phase {
        std::process::exit(7);
    }
    if phase == "build-run" { println!("TD_RECIPE_RUN_OUT {} {}", args.last().unwrap(), root.join("result").display()); }
}
"#).unwrap();
        let cargo = fixture.0.join("cargo");
        assert!(Command::new("rustc")
            .arg("-Clinker-features=-lld")
            .arg(&source)
            .arg("-o")
            .arg(&cargo)
            .status()
            .unwrap()
            .success());
        let feed = fixture.0.join("td-feed");
        fs::copy(&cargo, &feed).unwrap();
        for (profile, failure, calls) in [
            ("system-x86-64", "cargo", "cargo\n"),
            ("system-x86-64", "vendor", "cargo\nvendor\n"),
            ("system-x86-64", "warm", "cargo\nvendor\nwarm\n"),
            (
                "system-x86-64",
                "build-run",
                "cargo\nvendor\nwarm\nbuild-run\n",
            ),
            ("system-x86-64", "", "cargo\nvendor\nwarm\nbuild-run\n"),
            ("server-x86-64", "", "cargo\nvendor\nwarm\nbuild-run\n"),
            (
                "builder-server-x86-64",
                "",
                "cargo\nvendor\nwarm\nbuild-run\n",
            ),
            (
                "forge-server-x86-64",
                "",
                "cargo\nvendor\nwarm\nbuild-run\n",
            ),
        ] {
            fs::write(fixture.0.join("profile"), profile).unwrap();
            fs::write(fixture.0.join("calls"), "").unwrap();
            fs::write(fixture.0.join("fail-phase"), failure).unwrap();
            let result = build_with_tools(
                &fixture.0,
                &fixture.0,
                &cargo,
                &feed,
                &fixture.0.join(".td-build-cache/update-tools"),
                profile,
            );
            assert_eq!(result.is_ok(), failure.is_empty(), "{result:?}");
            if failure == "build-run" {
                let error = result.as_ref().unwrap_err();
                assert!(error.contains("no output receipt"), "{error}");
                assert!(error.contains("exit status: 7"), "{error}");
            }
            assert_eq!(fs::read_to_string(fixture.0.join("calls")).unwrap(), calls);
        }
    }

    #[test]
    fn native_cache_separates_reinstalled_runtime_and_preserves_old_outputs() {
        let fixture = Fixture::new();
        let old = fixture.0.join("old-linker");
        let new = fixture.0.join("new-linker");
        let cc = fixture.0.join("cc");
        fs::write(&old, "old runtime closure").unwrap();
        fs::write(&new, "new runtime closure").unwrap();
        symlink(&old, &cc).unwrap();
        let before = native_cache::key(&[&cc])
            .map(|key| fixture.0.join(".td-build-cache/update-tools").join(key))
            .unwrap();
        fs::create_dir_all(&before).unwrap();
        fs::write(before.join("build-script"), "missing old loader").unwrap();
        assert_eq!(
            native_cache::key(&[&cc])
                .map(|key| fixture.0.join(".td-build-cache/update-tools").join(key))
                .unwrap(),
            before
        );
        fs::remove_file(&cc).unwrap();
        symlink(&new, &cc).unwrap();
        let after = native_cache::key(&[&cc])
            .map(|key| fixture.0.join(".td-build-cache/update-tools").join(key))
            .unwrap();
        assert_ne!(after, before);
        assert!(!after.exists());
        assert!(before.join("build-script").exists());
        fs::remove_file(&new).unwrap();
        assert!(native_cache::key(&[&cc])
            .map(|key| fixture.0.join(".td-build-cache/update-tools").join(key))
            .is_err());
    }

    #[test]
    fn build_receipt_is_bounded_complete_and_required() {
        for bytes in [
            b"ordinary log\n".as_slice(),
            b"TD_RECIPE_RUN_OUT system-x86-64 relative\n",
            b"TD_RECIPE_RUN_OUT system-x86-64 /tmp/../other\n",
            b"TD_RECIPE_RUN_OUT system-x86-64 /output",
            b"TD_RECIPE_RUN_OUT system-x86-64 /one\nTD_RECIPE_RUN_OUT system-x86-64 /two\n",
        ] {
            assert!(build_output(
                std::io::Cursor::new(bytes),
                &mut Vec::new(),
                "system-x86-64"
            )
            .is_err());
        }
        assert!(build_output(
            std::io::Cursor::new(vec![b'x'; 65537]),
            &mut Vec::new(),
            "system-x86-64"
        )
        .is_err());
        let input = b"working\nTD_RECIPE_RUN_OUT system-x86-64 /output with spaces\n";
        let mut output = Vec::new();
        assert_eq!(
            build_output(std::io::Cursor::new(input), &mut output, "system-x86-64").unwrap(),
            PathBuf::from("/output with spaces")
        );
        assert_eq!(output, input);
        assert!(build_output(input.as_slice(), &mut Vec::new(), "server-x86-64").is_err());
        let server = b"TD_RECIPE_RUN_OUT server-x86-64 /server\n";
        assert_eq!(
            build_output(server.as_slice(), &mut Vec::new(), "server-x86-64").unwrap(),
            Path::new("/server")
        );
    }

    #[test]
    fn installed_variant_is_unique_and_known() {
        for variant in [
            "system-x86-64",
            "server-x86-64",
            "forge-server-x86-64",
            "builder-server-x86-64",
        ] {
            let text = format!("ID=td\nVARIANT_ID={variant}\nBUILD_ID=abc\n");
            assert_eq!(profile_from_os_release(&text).unwrap(), variant);
            assert!(profile_from_os_release(&format!("{text}VARIANT_ID={variant}\n")).is_err());
        }
        assert!(profile_from_os_release("ID=td\n").is_err());
        assert!(profile_from_os_release("VARIANT_ID=other\n").is_err());
    }

    #[test]
    fn internal_apply_arity_refuses_before_resolving_home_or_opening_state() {
        for args in [
            vec!["apply-operation".into()],
            vec!["apply-operation".into(), "id".into(), "extra".into()],
        ] {
            assert_eq!(
                run(&args),
                Err("apply-operation requires exactly one approved deployment ID".into())
            );
        }
    }

    #[test]
    fn invalid_arguments_report_usage_without_resolving_home() {
        for args in [
            vec!["unknown".to_string()],
            vec!["init".into(), "extra".into()],
        ] {
            assert_eq!(run(&args), Err(HELP.to_string()));
        }
    }

    #[test]
    fn one_image_recovery_refuses_a_wrong_digest_before_contacting_authority() {
        let scratch = temp_dir::TempDir::new("trust-one-image").unwrap();
        fs::write(scratch.path().join("manifest"), b"exact deployment\n").unwrap();
        assert_eq!(
            deployment_digest(scratch.path()).unwrap(),
            sha256::hex_digest(b"exact deployment\n")
        );
        let args = vec![
            "trust-image".into(),
            scratch.path().to_str().unwrap().into(),
            "0".repeat(64),
        ];
        assert_eq!(
            run(&args),
            Err("image manifest differs from the explicitly trusted deployment".into())
        );
        let args = vec!["trust-image".into(), "/absent".into(), "bad".into()];
        assert_eq!(
            run(&args),
            Err("trust-image requires the exact deployment SHA-256".into())
        );
    }

    #[test]
    #[ignore = "requires host Git"]
    fn git_diagnostics_restart_at_zero_after_previous_output() {
        let home = Fixture::new();
        let lease = source_lock(&home.0).unwrap();
        lease
            .try_clone()
            .unwrap()
            .write_all(b"old diagnostics")
            .unwrap();
        assert!(run_git(
            git(&host_git(), &home.0).arg("not-a-git-verb"),
            &lease,
            "rejected Git command"
        )
        .is_err());
        let diagnostics = fs::read(home.0.join(".td-update/source.lock")).unwrap();
        assert!(!diagnostics.is_empty());
        assert!(!diagnostics.contains(&0));
    }

    #[test]
    fn absent_bundle_and_existing_work_are_never_modified() {
        let fixture = Fixture::new();
        let source = fixture.0.join("absent");
        assert_eq!(
            initialize(&source, &fixture.0, Path::new("/absent/git")).unwrap(),
            Initialization::Unavailable
        );
        assert!(!fixture.0.join("src").exists());
        fs::create_dir_all(fixture.0.join("src/td")).unwrap();
        fs::write(fixture.0.join("src/td/private"), "keep this").unwrap();
        assert_eq!(
            initialize(&source, &fixture.0, Path::new("/absent/git")).unwrap(),
            Initialization::Existing
        );
        assert_eq!(
            fs::read_to_string(fixture.0.join("src/td/private")).unwrap(),
            "keep this"
        );
        fs::remove_dir_all(fixture.0.join("src/td")).unwrap();
        symlink("/does-not-exist", fixture.0.join("src/td")).unwrap();
        assert_eq!(
            initialize(&source, &fixture.0, Path::new("/absent/git")).unwrap(),
            Initialization::Existing
        );
        assert_eq!(
            fs::read_link(fixture.0.join("src/td")).unwrap(),
            Path::new("/does-not-exist")
        );
    }

    #[test]
    fn malformed_revision_and_untrusted_state_refuse_initialization() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        for invalid in [
            "",
            "abc\n",
            "../evil\n",
            &format!("{}\nextra", "a".repeat(40)),
            &format!("{}\n", "A".repeat(40)),
        ] {
            fs::write(source.join("revision"), invalid).unwrap();
            assert!(revision(&source).is_err());
        }
        fs::remove_file(source.join("revision")).unwrap();
        symlink("/dev/zero", source.join("revision")).unwrap();
        assert!(revision(&source).is_err());
        fs::create_dir(fixture.0.join("other")).unwrap();
        symlink("other", fixture.0.join(".td-update")).unwrap();
        assert!(source_lock(&fixture.0).is_err());
    }

    #[test]
    fn source_lease_remains_exclusive_across_descriptor_copies() {
        let fixture = Fixture::new();
        let lease = source_lock(&fixture.0).unwrap();
        let inherited = lease.try_clone().unwrap();
        drop(lease);
        assert!(source_lock(&fixture.0).is_err());
        drop(inherited);
        // A concurrent test's fork can retain CLOEXEC descriptors until exec.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match source_lock(&fixture.0) {
                Ok(_) => break,
                Err(error) if std::time::Instant::now() >= deadline => panic!("{error}"),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        fs::set_permissions(
            fixture.0.join(".td-update/source.lock"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(source_lock(&fixture.0).is_err());
    }

    #[test]
    #[ignore = "requires host Git"]
    fn bundled_upstream_configures_tracking_without_fetching_and_preserves_user_settings() {
        let repository = Fixture::new();
        let source = repository.export("sha1");
        let settings =
            upstream::Upstream::new("https://example.invalid/td.git", "releases/stable").unwrap();
        fs::write(source.join(upstream::NAME), settings.encode()).unwrap();
        let home = Fixture::new();
        assert_eq!(
            initialize(&source, &home.0, &host_git()).unwrap(),
            Initialization::Created
        );
        let checkout = Fixture(home.0.join("src/td"), None);
        assert_eq!(
            checkout.git(&["branch", "--show-current"]),
            "releases/stable\n"
        );
        assert_eq!(
            checkout.git(&["config", "remote.origin.url"]),
            format!("{}\n", settings.origin)
        );
        assert_eq!(
            checkout.git(&["config", "branch.releases/stable.remote"]),
            "origin\n"
        );
        assert_eq!(
            checkout.git(&["config", "branch.releases/stable.merge"]),
            "refs/heads/releases/stable\n"
        );
        assert_eq!(
            checkout.git(&["rev-parse", "HEAD"]),
            repository.git(&["rev-parse", "HEAD"])
        );
        assert!(!checkout.0.join(".git/FETCH_HEAD").exists());
        checkout.git(&[
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/my-fork.git",
        ]);
        fs::write(source.join(upstream::NAME), "invalid replacement").unwrap();
        assert_eq!(
            initialize(&source, &home.0, Path::new("/absent/git")).unwrap(),
            Initialization::Existing
        );
        assert_eq!(
            checkout.git(&["config", "remote.origin.url"]),
            "https://example.invalid/my-fork.git\n"
        );
        let other = Fixture::new();
        assert!(initialize(&source, &other.0, Path::new("/absent/git")).is_err());
        assert!(!other.0.join("src/td").exists());
        fs::remove_file(source.join(upstream::NAME)).unwrap();
        symlink("repository.bundle", source.join(upstream::NAME)).unwrap();
        assert!(upstream::read(&source).is_err());
        fs::remove_file(source.join(upstream::NAME)).unwrap();
        fs::write(source.join(upstream::NAME), vec![b'x'; 4097]).unwrap();
        assert!(upstream::read(&source).is_err());
    }

    #[test]
    #[ignore = "requires host Git"]
    fn offline_checkout_is_complete_and_existing_edits_survive_retry() {
        for format in ["sha1", "sha256"] {
            let repository = Fixture::new();
            let source = repository.export(format);
            let home = Fixture::new();
            let original_parent_mode = if format == "sha1" {
                fs::create_dir_all(home.0.join("src/.td-update-source.tmp")).unwrap();
                fs::write(
                    home.0.join("src/.td-update-source.tmp/interrupted"),
                    "old attempt",
                )
                .unwrap();
                Some(fs::metadata(home.0.join("src")).unwrap().mode() & 0o777)
            } else {
                None
            };
            assert_eq!(
                initialize(&source, &home.0, &host_git()).unwrap(),
                Initialization::Created
            );
            assert_eq!(
                fs::metadata(home.0.join("src")).unwrap().mode() & 0o777,
                original_parent_mode.unwrap_or(0o700)
            );
            let checkout = Fixture(home.0.join("src/td"), None);
            assert_eq!(
                checkout.git(&["rev-parse", "HEAD"]),
                repository.git(&["rev-parse", "HEAD"])
            );
            assert_eq!(checkout.git(&["branch", "--show-current"]), "main\n");
            assert_eq!(checkout.git(&["remote"]), "");
            fs::write(checkout.0.join("tracked"), "my edits").unwrap();
            fs::write(checkout.0.join("untracked"), "my notes").unwrap();
            assert_eq!(
                initialize(&source, &home.0, Path::new("/absent/git")).unwrap(),
                Initialization::Existing
            );
            assert_eq!(
                fs::read_to_string(checkout.0.join("tracked")).unwrap(),
                "my edits"
            );
            assert_eq!(
                fs::read_to_string(checkout.0.join("untracked")).unwrap(),
                "my notes"
            );
        }
    }

    #[test]
    #[ignore = "requires host Git"]
    fn mismatched_or_damaged_bundle_never_publishes_a_checkout() {
        let repository = Fixture::new();
        let source = repository.export("sha1");
        let home = Fixture::new();
        let correct = fs::read(source.join("revision")).unwrap();
        fs::write(source.join("revision"), format!("{}\n", "0".repeat(40))).unwrap();
        assert!(initialize(&source, &home.0, &host_git()).is_err());
        assert!(!home.0.join("src/td").exists());
        fs::write(source.join("revision"), correct).unwrap();
        fs::write(source.join("repository.bundle"), "corrupt").unwrap();
        assert!(initialize(&source, &home.0, &host_git()).is_err());
        assert!(!home.0.join("src/td").exists());
    }
}
