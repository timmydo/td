//! Opt-in filesystem identity fixture for tests inside rootless namespaces.
//! This preserves ambient files, not a filesystem security isolation boundary.

use crate::sandbox::{self, Bind};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};

pub const ENV: &str = "TD_TEST_TRUSTED_ROOT";

pub fn enabled(value: Option<&std::ffi::OsStr>) -> io::Result<bool> {
    match value {
        None => Ok(false),
        Some(value)
            if value == "1"
                || value == "private"
                || value == "mail"
                || value == "https"
                || value == "shell"
                || value == "kvm"
                || value == "private-kvm" =>
        {
            Ok(true)
        }
        Some(_) => Err(io::Error::other(
            "TD_TEST_TRUSTED_ROOT must be absent or 1, private, mail, https, shell, kvm, or private-kvm",
        )),
    }
}

fn text(path: &Path) -> io::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("trusted test root requires UTF-8 paths"))
}

struct Scratch(PathBuf);

impl Scratch {
    fn new_in(parent: &Path) -> io::Result<Self> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for attempt in 0..128 {
            let path = parent.join(format!(
                "td-test-root-{}-{stamp:x}-{attempt}",
                std::process::id()
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other(
            "trusted test root scratch names exhausted",
        ))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Only our exclusive fixture; namespace mounts are already gone.
        let _ = sandbox::remove_scratch_tree(&self.0);
    }
}

fn bind(path: &Path) -> io::Result<Bind> {
    Ok(Bind {
        src: text(path)?,
        dest: None,
        readonly: false,
        ro_optional: false,
    })
}

fn resolvable(path: &Path) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        match fs::metadata(path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                eprintln!(
                    "trusted test root: omitting dangling root link {}",
                    path.display()
                );
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

fn temporary_source_root(cwd: &Path) -> io::Result<PathBuf> {
    for ancestor in cwd.ancestors() {
        if !ancestor.starts_with("/tmp") || ancestor == Path::new("/tmp") {
            break;
        }
        let marker = ancestor.join(".git");
        match fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_file() || metadata.is_dir() => {
                return Ok(ancestor.to_owned());
            }
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "invalid worktree Git marker {}",
                    marker.display()
                )))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("worktree Git marker {}: {error}", marker.display()),
                ))
            }
        }
    }
    Ok(cwd.to_owned())
}

fn bindings<'a>(
    cwd: &Path,
    programs: impl IntoIterator<Item = &'a PathBuf>,
    temporary: &Path,
    shell: bool,
) -> io::Result<Vec<Bind>> {
    if cwd == Path::new("/tmp") {
        return Err(io::Error::other(
            "trusted test root requires a working directory other than /tmp",
        ));
    }
    let mut paths = Vec::new();
    // A login shell must not run the host's interactive startup during conformance.
    let dirs: &[&str] = if shell { &["/", "/etc"] } else { &["/"] };
    for dir in dirs {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            // host_shell supplies private procfs, minimal /dev and scratch /tmp.
            if shell && matches!(path.to_str(), Some("/etc" | "/etc/profile")) {
                continue;
            }
            if !matches!(path.to_str(), Some("/proc" | "/dev" | "/tmp" | "/oldroot"))
                && resolvable(&path)?
            {
                paths.push(path);
            }
        }
    }
    paths.sort();
    let source_root = temporary_source_root(cwd)?;
    if cwd.starts_with("/tmp") {
        paths.push(source_root.clone());
    }
    for program in programs {
        if program.starts_with("/tmp")
            && !(cwd.starts_with("/tmp") && program.starts_with(&source_root))
            && !paths.contains(program)
        {
            paths.push(program.to_owned());
        }
    }
    let mut binds = vec![Bind {
        src: text(temporary)?,
        dest: Some("/tmp".into()),
        readonly: false,
        ro_optional: false,
    }];
    for path in paths {
        binds.push(bind(&path)?);
    }
    Ok(binds)
}

// A private /tmp can hide a separate Cargo target. Keep the service's
// own CLI and, for mail, the TLS peer from the same build.
enum Service {
    Https,
    Mail(PathBuf),
}

fn service_helpers(program: &Path, service: Service) -> io::Result<[Option<PathBuf>; 2]> {
    let deps = program
        .parent()
        .filter(|path| path.ends_with("deps"))
        .ok_or_else(|| io::Error::other("missing test directory"))?;
    let profile = deps
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| io::Error::other("missing or non-UTF-8 test profile"))?;
    let (name, peer) = match service {
        Service::Https => ("td-https", None),
        Service::Mail(peer) if peer.parent() == Some(deps) => ("td-mta", Some(peer)),
        Service::Mail(_) => return Err(io::Error::other("unexpected mail fixture directory")),
    };
    let cli = td_engine::allocation::format_in(
        &td_engine::allocation::Alloc::UNLIMITED,
        format_args!("{profile}/{name}"),
    )
    .map(PathBuf::from)
    .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    let helpers = [Some(cli), peer];
    for path in helpers.iter().flatten() {
        let meta = path.symlink_metadata()?;
        if !meta.is_file() || meta.mode() & 0o111 == 0 {
            return Err(io::Error::other("invalid service test helper"));
        }
    }
    Ok(helpers)
}

pub fn run(program: &str, args: &[String]) -> io::Result<ExitStatus> {
    let cwd = std::env::current_dir()?;
    let program = fs::canonicalize(program)?;
    let supervisor = fs::canonicalize(std::env::current_exe()?)?;
    let scratch = Scratch::new_in(Path::new("/tmp"))?;
    // The pivot must sit below the hidden /tmp, outside the ambient root binds.
    // Only the private /tmp's contents use the caller's temporary filesystem.
    let parent = std::env::var_os("TMPDIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let backing = Scratch::new_in(&fs::canonicalize(parent)?)?;
    let temporary = backing.0.join("tmp");
    fs::create_dir(&temporary)?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o1777))?;
    let mode = std::env::var_os(ENV);
    let private_kvm = mode.as_deref() == Some("private-kvm".as_ref());
    let mail = mode.as_deref() == Some("mail".as_ref());
    let https = mode.as_deref() == Some("https".as_ref());
    let helpers = if (mail || https) && program.starts_with("/tmp") {
        let service = if mail {
            let peer = std::env::var_os("TD_MTA_TEST_TLS_PEER")
                .ok_or_else(|| io::Error::other("missing mail test peer"))?;
            Service::Mail(PathBuf::from(peer))
        } else {
            Service::Https
        };
        service_helpers(&program, service)?
    } else {
        [None, None]
    };
    let binds = bindings(
        &cwd,
        [&program, &supervisor]
            .into_iter()
            .chain(helpers.iter().flatten()),
        &temporary,
        mode.as_deref() == Some("shell".as_ref()),
    )?;
    let mut env = Vec::new();
    for (key, value) in std::env::vars_os() {
        if key == ENV || key == "TMPDIR" {
            continue;
        }
        let key = key
            .into_string()
            .map_err(|_| io::Error::other("non-UTF-8 test environment key"))?;
        let value = value
            .into_string()
            .map_err(|_| io::Error::other("non-UTF-8 test environment value"))?;
        env.push((key, value));
    }
    let mut child_args = vec!["test-root-child".into()];
    if mail || https || private_kvm || mode.as_deref() == Some("private".as_ref()) {
        child_args.push("--private-directories".into());
    }
    child_args.push(text(&program)?);
    child_args.extend_from_slice(args);
    sandbox::host_shell(
        &text(&supervisor)?,
        &child_args,
        &binds,
        &[],
        &std::env::var("PATH").unwrap_or_default(),
        &std::env::var("HOME").unwrap_or_else(|_| "/".into()),
        &text(&cwd)?,
        Some(&env),
        &[],
        &scratch.0,
        private_kvm || mode.as_deref() == Some("kvm".as_ref()),
    )
}

pub fn exit_code(status: ExitStatus) -> ExitCode {
    use std::os::unix::process::ExitStatusExt;
    let code = status
        .code()
        .unwrap_or_else(|| 128i32.saturating_add(status.signal().unwrap_or(1)));
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// Namespace PID 1 supervises an ordinary child, preserving default signals.
pub fn child(args: &[String]) -> ExitCode {
    let args = if args
        .first()
        .is_some_and(|arg| arg == "--private-directories")
    {
        if let Err(error) = private_directories() {
            eprintln!("td-builder test-root-child: private directories: {error}");
            return ExitCode::FAILURE;
        }
        args.get(1..).unwrap_or_default()
    } else {
        args
    };
    let Some((program, rest)) = args.split_first() else {
        eprintln!("td-builder test-root-child: missing test executable");
        return ExitCode::FAILURE;
    };
    match crate::run_capped::test_command(program, rest).status() {
        Ok(status) => exit_code(status),
        Err(error) => {
            eprintln!("td-builder test-root-child: {error}");
            ExitCode::FAILURE
        }
    }
}

fn private_directories() -> io::Result<()> {
    let owner = crate::sys::getuid();
    for path in ["/", "/tmp"] {
        let metadata = fs::symlink_metadata(path)?;
        if owner == 0 || !metadata.is_dir() || metadata.uid() != owner {
            return Err(io::Error::other("fixture directories must be caller-owned"));
        }
    }
    fs::set_permissions("/", fs::Permissions::from_mode(0o755))?;
    fs::set_permissions("/tmp", fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    use std::process::Command;

    #[test]
    fn opt_in_is_explicit_and_invalid_values_fail_closed() {
        assert!(!enabled(None).unwrap());
        assert!(enabled(Some("1".as_ref())).unwrap());
        assert!(enabled(Some("private".as_ref())).unwrap());
        assert!(enabled(Some("mail".as_ref())).unwrap());
        assert!(enabled(Some("https".as_ref())).unwrap());
        assert!(enabled(Some("shell".as_ref())).unwrap());
        assert!(enabled(Some("kvm".as_ref())).unwrap());
        assert!(enabled(Some("private-kvm".as_ref())).unwrap());
        for value in ["", "0", "true", "yes"] {
            assert!(enabled(Some(value.as_ref())).is_err());
        }
    }

    #[test]
    fn shell_fixture_omits_the_system_profile_but_keeps_account_data() {
        let binds = bindings(Path::new("/"), &[], Path::new("/tmp"), true).unwrap();
        assert!(!binds
            .iter()
            .any(|bind| matches!(bind.src.as_str(), "/etc" | "/etc/profile")));
        if Path::new("/etc/passwd").exists() {
            assert!(binds.iter().any(|bind| bind.src == "/etc/passwd"));
        }
    }

    #[test]
    fn private_tmp_binding_precedes_worktree_and_external_executables() {
        let temporary = Path::new("/tmp/fixture/tmp");
        let cwd = Path::new("/tmp/project");
        let programs = [
            PathBuf::from("/tmp/artifacts/test"),
            PathBuf::from("/tmp/runner"),
        ];
        let binds = bindings(cwd, &programs, temporary, false).unwrap();
        assert_eq!(binds.first().unwrap().dest.as_deref(), Some("/tmp"));
        assert_eq!(binds.first().unwrap().src, "/tmp/fixture/tmp");
        for path in ["/tmp/project", "/tmp/artifacts/test", "/tmp/runner"] {
            assert!(binds.iter().any(|b| b.src == path));
        }
        assert!(!binds
            .iter()
            .any(|b| matches!(b.src.as_str(), "/tmp" | "/proc" | "/dev" | "/oldroot")));
        assert!(bindings(Path::new("/tmp"), &programs, temporary, false).is_err());
        assert!(bindings(Path::new("/"), &programs, temporary, false)
            .unwrap()
            .iter()
            .any(|b| b.src == "/tmp/artifacts/test"));
    }

    #[test]
    fn services_keep_only_their_own_executables_in_a_separate_target() {
        let target = crate::test_temp::TempDir::new_in(Path::new("/tmp"), "mail-helpers").unwrap();
        let profile = target.path();
        let deps = profile.join("deps");
        fs::create_dir(&deps).unwrap();
        let program = deps.join("test");
        let peer = deps.join("crypto");
        let cli = profile.join("td-mta");
        let https = profile.join("td-https");
        let make = |path: &Path| {
            fs::write(path, b"").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        let retained = |service| {
            let helpers = service_helpers(&program, service).unwrap();
            let binds = bindings(
                Path::new("/"),
                helpers.iter().flatten(),
                Path::new("/tmp/private"),
                false,
            )
            .unwrap();
            assert!(!binds.iter().any(|b| Path::new(&b.src) == profile));
            binds
        };
        make(&https);
        let gateway = retained(Service::Https);
        assert!(gateway.iter().any(|b| Path::new(&b.src) == https));
        fs::remove_file(&https).unwrap();
        make(&peer);
        make(&cli);
        let mail = retained(Service::Mail(peer.clone()));
        for path in [&peer, &cli] {
            assert!(mail.iter().any(|b| Path::new(&b.src) == path));
        }
        assert!(service_helpers(&program, Service::Mail(cli.clone())).is_err());
        symlink(&cli, &https).unwrap();
        assert!(service_helpers(&program, Service::Https).is_err());
        fs::set_permissions(&peer, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(service_helpers(&program, Service::Mail(peer)).is_err());
    }

    #[test]
    fn nested_crate_preserves_the_worktree_and_sibling_sources() {
        if let Some(path) = std::env::var_os("TD_TEST_ROOT_SIBLING") {
            assert_eq!(fs::read(path).unwrap(), b"shared source");
            assert_eq!(
                std::env::current_dir().unwrap(),
                PathBuf::from(std::env::var_os("TD_TEST_ROOT_CWD").unwrap())
            );
            return;
        }
        let directory =
            crate::test_temp::TempDir::new_in(Path::new("/tmp"), "td-test-root").unwrap();
        let tree = directory.path().join("worktree");
        let cwd = tree.join("consumer");
        let sibling = tree.join("provider");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir(&sibling).unwrap();
        fs::write(tree.join(".git"), b"gitdir: trusted external admin\n").unwrap();
        let source = sibling.join("source.rs");
        fs::write(&source, b"shared source").unwrap();
        let binds = bindings(&cwd, &[], &directory.path().join("tmp"), false).unwrap();
        assert!(binds.iter().any(|bind| bind.src == tree.to_str().unwrap()));
        assert!(!binds.iter().any(|bind| bind.src == cwd.to_str().unwrap()));
        let runner = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release/td-builder");
        let output = Command::new(runner)
            .arg("run-capped")
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "test_root::tests::nested_crate_preserves_the_worktree_and_sibling_sources",
                "--nocapture",
            ])
            .current_dir(&cwd)
            .env(ENV, "1")
            .env("TD_TEST_ROOT_SIBLING", &source)
            .env("TD_TEST_ROOT_CWD", &cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        fs::remove_file(tree.join(".git")).unwrap();
        assert_eq!(temporary_source_root(&cwd).unwrap(), cwd);
        fs::create_dir(tree.join(".git")).unwrap();
        assert_eq!(temporary_source_root(&cwd).unwrap(), tree);
        let nested = cwd.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(cwd.join(".git"), b"nested marker").unwrap();
        assert_eq!(temporary_source_root(&nested).unwrap(), cwd);
        fs::remove_file(cwd.join(".git")).unwrap();
        symlink(tree.join(".git"), cwd.join(".git")).unwrap();
        let error = temporary_source_root(&nested).unwrap_err();
        assert!(error
            .to_string()
            .contains(cwd.join(".git").to_str().unwrap()));
        assert_eq!(
            temporary_source_root(Path::new("/tmp")).unwrap(),
            Path::new("/tmp")
        );
        fs::remove_file(cwd.join(".git")).unwrap();
        let executable = tree.join("target/release/td-builder");
        let binds = bindings(
            &cwd,
            &[executable.clone()],
            &directory.path().join("tmp"),
            false,
        )
        .unwrap();
        assert!(!binds
            .iter()
            .any(|bind| bind.src == executable.to_str().unwrap()));
    }

    #[test]
    fn dangling_links_are_omitted_but_missing_entries_are_errors() {
        let dir = crate::test_temp::TempDir::new_in(Path::new("/tmp"), "td-test-root").unwrap();
        let path = dir.path().join("link");
        assert!(resolvable(&path).is_err());
        symlink(dir.path().join("missing"), &path).unwrap();
        assert!(!resolvable(&path).unwrap());
        fs::write(dir.path().join("missing"), b"x").unwrap();
        assert!(resolvable(&path).unwrap());
    }

    #[test]
    fn private_root_preserves_cwd_caps_and_socket_permissions() {
        if let Some(mode) = std::env::var_os("TD_TEST_ROOT_PROBE") {
            assert_ne!(
                std::process::id(),
                1,
                "tests must not inherit PID 1 signal semantics"
            );
            let uid = crate::sys::getuid();
            for path in ["/", "/tmp"] {
                let metadata = fs::metadata(path).unwrap();
                assert_eq!(metadata.uid(), uid);
                let expected = if mode == "private" {
                    if path == "/" {
                        0o755
                    } else {
                        0o700
                    }
                } else {
                    0o1777
                };
                assert_eq!(metadata.mode() & 0o1777, expected);
            }
            assert!(std::env::var_os(ENV).is_none());
            assert_eq!(std::env::var("TMPDIR").unwrap(), "/tmp");
            assert!(!Path::new("/dev/kvm").exists());
            if mode != "empty" {
                let backing = fs::read_dir("backing").unwrap().next().unwrap().unwrap();
                let outer = fs::metadata(backing.path().join("tmp")).unwrap();
                let inner = fs::metadata("/tmp").unwrap();
                assert_eq!((outer.dev(), outer.ino()), (inner.dev(), inner.ino()));
            }
            assert_eq!(
                std::env::current_dir().unwrap(),
                PathBuf::from(std::env::var("TD_TEST_ROOT_CWD").unwrap())
            );
            let limits = crate::sys::get_rlimit(crate::sys::RLIMIT_DATA).unwrap();
            assert_eq!(
                format!("{},{}", limits.0, limits.1),
                std::env::var("TD_TEST_ROOT_LIMITS").unwrap()
            );
            let dir = crate::test_temp::TempDir::new_in(Path::new("/tmp"), "td-test-root").unwrap();
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let path = dir.path().join("control");
            let listener = UnixListener::bind(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            let metadata = fs::metadata(&path).unwrap();
            assert_eq!(metadata.mode() & 0o777, 0o600);
            assert_eq!(metadata.uid(), uid);
            drop(listener);
            fs::write("proof", b"child executed").unwrap();
            if mode == "exit" {
                std::process::exit(23);
            }
            if mode == "signal" {
                crate::sys::kill_recorded(
                    crate::sys::KillTarget::Pid(i64::from(std::process::id())),
                    crate::sys::SIGTERM,
                    "trusted-root self-signal regression probe",
                )
                .unwrap();
                std::process::exit(99);
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        // The same release runner Cargo requires; build it before cargo test.
        let runner = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release/td-builder");
        let ambient = crate::sys::get_rlimit(crate::sys::RLIMIT_DATA).unwrap();
        let limits = crate::run_capped::effective_limits(32 * 1024 * 1024, ambient);
        for (mode, expected) in [
            ("ok", 0),
            ("exit", 23),
            ("signal", 143),
            ("private", 0),
            ("empty", 0),
        ] {
            let dir = crate::test_temp::TempDir::new_in(Path::new("/tmp"), "td-test-root").unwrap();
            let backing = dir.path().join("backing");
            fs::create_dir(&backing).unwrap();
            let output = Command::new(&runner)
                .env(
                    "TMPDIR",
                    if mode == "empty" {
                        Path::new("")
                    } else {
                        &backing
                    },
                )
                .arg("run-capped")
                .arg(&exe)
                .args([
                    "--exact",
                    "test_root::tests::private_root_preserves_cwd_caps_and_socket_permissions",
                    "--nocapture",
                ])
                .current_dir(dir.path())
                .env(ENV, if mode == "private" { "private" } else { "1" })
                .env("TD_RUN_CAPPED_MIB", "32")
                .env("TD_TEST_ROOT_PROBE", mode)
                .env("TD_TEST_ROOT_CWD", dir.path())
                .env("TD_TEST_ROOT_LIMITS", format!("{},{}", limits.0, limits.1))
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(expected),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(fs::read_dir(&backing).unwrap().next().is_none());
            assert_eq!(
                fs::read(dir.path().join("proof")).unwrap(),
                b"child executed",
                "successful zero-test libtest runs are not evidence"
            );
        }
        let dir = crate::test_temp::TempDir::new_in(Path::new("/tmp"), "td-test-root").unwrap();
        let output = Command::new(&runner)
            .arg("run-capped")
            .arg(&exe)
            .args([
                "--exact",
                "test_root::tests::private_root_preserves_cwd_caps_and_socket_permissions",
            ])
            .current_dir(dir.path())
            .env(ENV, "0")
            .env("TD_TEST_ROOT_PROBE", "ok")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(!dir.path().join("proof").exists());
        assert!(String::from_utf8_lossy(&output.stderr).contains("must be absent or 1"));
    }
}
