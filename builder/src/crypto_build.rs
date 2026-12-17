//! Offline host/sandbox qualification of the named private crypto closure.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use td_engine::allocation;

type Result<T> = std::result::Result<T, String>;

pub(crate) fn validate(root: &Path, name: &str) -> Result<()> {
    crate::crypto_policy::cargo_config(root)?;
    validate_sources(root, name)
}

pub(crate) fn validate_sources(root: &Path, name: &str) -> Result<()> {
    for name in crate::crypto_policy::sources(name) {
        crate::crypto_policy::no_build_script(root, name)?;
        for file in ["Cargo.toml", "Cargo.lock"] {
            let text = std::fs::read_to_string(root.join(name).join(file))
                .map_err(|e| format!("read {name}/{file}: {e}"))?;
            if file == "Cargo.toml" {
                crate::crypto_policy::manifest_pin(name, &text)?;
            } else {
                crate::crypto_policy::lock_pin(name, &text)?;
            }
        }
    }
    Ok(())
}

struct Scratch(PathBuf);
impl Scratch {
    fn create(root: &Path) -> Result<Self> {
        let parent = root.join(".td-build-cache");
        std::fs::create_dir_all(&parent).map_err(|e| format!("crypto build parent: {e}"))?;
        for attempt in 0..100 {
            let path = parent.join(format!("crypto-home-{}-{attempt}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("crypto Cargo home: {e}")),
            }
        }
        Err("crypto Cargo home names exhausted".into())
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Child(std::process::Child);
impl Drop for Child {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = crate::sys::kill_child_recorded(&mut self.0, "crypto Cargo cleanup");
        }
        let _ = self.0.wait();
    }
}

pub(crate) fn run(root: &Path, action: &str, manifest: &str) -> Result<()> {
    let policy = allocation::Alloc::UNLIMITED;
    let admission = &policy;
    run_inner(admission, root, action, manifest).map(|_| ())
}

pub(crate) struct Release {
    pub(crate) executable: PathBuf,
    pub(crate) vendor: PathBuf,
    pub(crate) receipt: String,
}

pub(crate) fn release(admission: &allocation::Alloc, root: &Path) -> Result<Release> {
    run_inner(admission, root, "build", "td-mta/Cargo.toml")?
        .ok_or("release build returned no executable".into())
}

fn run_inner(
    admission: &allocation::Alloc,
    root: &Path,
    action: &str,
    manifest: &str,
) -> Result<Option<Release>> {
    let postgres = action == crate::integration::POSTGRES;
    if !(matches!(action, "test" | "clippy" | "build" | "perf")
        || postgres && manifest == "td-mta/Cargo.toml")
    {
        return Err(
            "crypto-cargo accepts only test, clippy, build, perf or postgres-integration".into(),
        );
    }
    let name = manifest
        .strip_suffix("/Cargo.toml")
        .filter(|name| crate::crypto_policy::admitted(name))
        .ok_or("manifest has no crypto admission")?;
    if action == "perf" && !matches!(name, "td-mta" | "td-crypto") {
        return Err("crypto-cargo perf measures only td-mta and td-crypto".into());
    }
    validate(root, name)?;
    let home = Scratch::create(root)?;
    let penv = crate::stage0::ProvisionEnv::from_env(root);
    let rustpath = crate::stage0::provision_rust(&penv).map_err(|e| e.to_string())?;
    let ccpath = crate::stage0::provision_cc(&penv).map_err(|e| e.to_string())?;
    let find = |path: &str, binary: &str| {
        crate::stage0::find_in_path(path, binary)
            .ok_or_else(|| format!("crypto build requires {binary} in provisioned toolchain"))
    };
    let cargo = find(&rustpath, "cargo")?;
    let rustc = find(&rustpath, "rustc")?;
    let rustdoc = find(&rustpath, "rustdoc")?;
    // The linker driver only, td-link on a td host: nothing in the admitted
    // graphs compiles C, which the active-graph check holds.
    let cc = crate::stage0::host_cc(&ccpath)
        .ok_or("crypto build requires a cc or gcc linker driver in the provisioned toolchain")?;
    let host = crate::stage0::rustc_host_triple(&rustc)?;
    if !matches!(
        host.as_str(),
        "x86_64-unknown-linux-gnu" | "x86_64-unknown-linux-musl"
    ) {
        return Err(format!(
            "crypto host qualification is not yet defined for {host}"
        ));
    }
    let mut path = format!(
        "{rustpath}:{ccpath}:{}",
        std::env::var("PATH").unwrap_or_default()
    );
    // Before any test runs, over the PATH the fixtures inherit.
    if (postgres || action == "perf") && name == "td-mta" {
        let extra = if postgres { BACKUP_TOOLS } else { &[] };
        if postgres {
            // The native restore fixture clears Cargo's test library path.
            let layout = crate::install_mta::restore_layout::from_path(admission, &path, None)?;
            path = td_engine::allocation::format_in(
                admission,
                format_args!("{}:{path}", layout.bin.display()),
            )
            .map_err(|_| String::new())?;
        }
        postgres_bin(&path, extra)?;
    }
    let vendor = crate::host_bin::prepare_crypto_vendor(root)?;
    let vendor = vendor
        .canonicalize()
        .map_err(|e| format!("crypto vendor path: {e}"))?;
    let vendor = vendor.to_str().ok_or("crypto vendor path must be UTF-8")?;
    let quoted = td_engine::json::Json::Str(vendor.into()).to_json_string();
    // Concurrent legs share this directory: every build into it uses the crypto
    // vendor directory, and a build from another vendor takes a subdirectory.
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .unwrap_or_else(|| root.join(".td-build-cache/crypto-target").into_os_string());
    let command = |verb: &str, manifest: &str| {
        let mut cmd = Command::new(&cargo);
        cmd.current_dir(root)
            .args([
                verb,
                "--frozen",
                "--manifest-path",
                manifest,
                "--target",
                &host,
            ])
            .args([
                "--config",
                "source.crates-io.replace-with=\"td-crypto-vendor\"",
            ])
            .args([
                "--config",
                &format!("source.td-crypto-vendor.directory={quoted}"),
            ])
            .env("CARGO_HOME", &home.0)
            .env("CARGO_TARGET_DIR", &target_dir)
            .env("PATH", &path)
            .env("RUSTC", &rustc)
            .env("RUSTDOC", &rustdoc)
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .env("CARGO_ENCODED_RUSTFLAGS", "")
            .env_remove("TD_MTA_TEST_MAIL")
            .env_remove("TD_MTA_TEST_FETCH")
            .env_remove("TD_MTA_TEST_TDDB_SERVER")
            .env_remove("TD_MTA_TEST_PG2DB")
            .env_remove("TD_MTA_TEST_TLS_PEER")
            .env_remove("TD_MTA_PORTABLE_CLI")
            .env(crate::stage0::target_linker_var(&host), &cc)
            .stdin(Stdio::null());
        crate::host_bin::arm_check_child(&mut cmd);
        cmd
    };
    let output = command("tree", manifest)
        .args([
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--no-dedupe",
            "--format",
            "{p}|{f}",
        ])
        .output()
        .map_err(|e| format!("crypto active graph: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "crypto active graph failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let graph =
        std::str::from_utf8(&output.stdout).map_err(|e| format!("crypto graph UTF-8: {e}"))?;
    crate::crypto_policy::active_graph(root, name, graph)?;
    if action == "perf" && name == "td-crypto" {
        // On demand only: the session contention run, in release.
        let mut cmd = command("test", manifest);
        cmd.args([
            "--release",
            "--lib",
            "--",
            "--exact",
            "tls_session::tests::session_contention",
            "--ignored",
            "--nocapture",
        ])
        .stdout(Stdio::piped());
        return crate::native_tests::run_cases(cmd).map(|()| None);
    }
    let mut cmd = command(
        if postgres || action == "perf" {
            "test"
        } else {
            action
        },
        manifest,
    );
    if action == "build" && name == "td-mta" {
        std::fs::create_dir_all(&target_dir).map_err(|e| format!("release target: {e}"))?;
        let target = Path::new(&target_dir)
            .canonicalize()
            .map_err(|e| e.to_string())?;
        cmd.args(["--release", "--bin", "td-mta"])
            .env("CARGO_PROFILE_RELEASE_DEBUG", "1")
            .env("CARGO_PROFILE_RELEASE_STRIP", "none");
        let mut receipt = String::from("td-mta native host release; debug retained in executable\nNot portable or a td target-graph artifact. Retain host compiler/runtime packages.\n");
        receipt.push_str(&format!("command {cmd:?}\n"));
        let executable = fixture_executable(
            cmd,
            "td-mta",
            crate::crypto_isolated::ArtifactKind::Installed,
            &target,
        )?;
        return Ok(Some(Release {
            executable,
            vendor: PathBuf::from(vendor),
            receipt,
        }));
    }
    let inbox_perf = action == "perf"
        && std::env::var_os("TD_MTA_PERF_INBOX_ONLY").as_deref() == Some(std::ffi::OsStr::new("1"));
    let mut live_fixture = None;
    let mut tddb_tools = Vec::new();
    let gateway = name == "td-https" && action == "test";
    if gateway || (name == "td-mta" && (action == "test" || postgres || inbox_perf)) {
        std::fs::create_dir_all(&target_dir).map_err(|e| format!("crypto fixture target: {e}"))?;
        let target = Path::new(&target_dir)
            .canonicalize()
            .map_err(|e| format!("crypto fixture target: {e}"))?;
        if gateway {
            // Routed endpoints check every socket ancestor. The check
            // host maps the caller but leaves the host root unmapped.
            cmd.env(crate::test_root::ENV, "https")
                .env("CARGO_TARGET_DIR", &target);
        } else if action == "test" {
            let mut peer = command("test", "td-crypto/Cargo.toml");
            peer.args(["--lib", "--no-run"]);
            cmd.env(
                "TD_MTA_TEST_TLS_PEER",
                fixture_executable(
                    peer,
                    "td_crypto",
                    crate::crypto_isolated::ArtifactKind::LibraryTest,
                    &target,
                )?,
            );
            // Match Cargo's embedded CLI paths to the fixture's canonical ones.
            cmd.env(crate::test_root::ENV, "mail")
                .env("CARGO_TARGET_DIR", &target);
        } else {
            let mut build_mail = command("build", "td-mail/Cargo.toml");
            if inbox_perf {
                crate::check_loop::warm_mail_client_sources(root)?;
                build_mail.arg("--release");
            }
            let mail = fixture_executable(
                build_mail,
                "td-mail",
                crate::crypto_isolated::ArtifactKind::Installed,
                &target,
            )?;
            let net_vendor = crate::host_bin::prepare_native_vendor(root)?;
            let net_vendor = net_vendor
                .to_str()
                .ok_or("fetch fixture vendor path must be UTF-8")?;
            let quoted = td_engine::json::Json::Str(net_vendor.into()).to_json_string();
            let mut fetch = command("test", "net/Cargo.toml");
            // Its vendor directory differs from the crypto graph's, so in the
            // shared target directory the crates both graphs name, and rustls
            // above them, would be rebuilt in place under another leg reading
            // them.
            let fetch_target = target
                .to_str()
                .ok_or("crypto fixture target must be UTF-8")?;
            let fetch_target = td_engine::allocation::format_in(
                admission,
                format_args!("{fetch_target}/net-fixture"),
            )
            .map_err(|_| String::new())?;
            fetch.env("CARGO_TARGET_DIR", fetch_target);
            if inbox_perf {
                fetch.arg("--release");
            }
            fetch.args([
                "--bin",
                "td-net",
                "--no-run",
                "--config",
                &format!("source.td-crypto-vendor.directory={quoted}"),
            ]);
            let fetch = fixture_executable(
                fetch,
                "td-net",
                crate::crypto_isolated::ArtifactKind::BinaryTest,
                &target,
            )?;
            if postgres {
                // The deployment's td-db rehearsal case runs these two;
                // they name no external crate.
                for (manifest, program, key) in TDDB_TOOLS {
                    let mut build = command("build", manifest);
                    build.args(["--release", "--bin", program]);
                    let tool = fixture_executable(
                        build,
                        program,
                        crate::crypto_isolated::ArtifactKind::Installed,
                        &target,
                    )?;
                    allocation::push_in(admission, &mut tddb_tools, (*key, tool))
                        .map_err(|_| "td-db fixture list: memory")?;
                }
            }
            live_fixture = Some((mail, fetch));
        }
    }
    if action == "perf" {
        // On demand only: no gate selects it. Release, as td-mta M23 measures,
        // with the release build's profile so the two share artifacts.
        if let Some((mail, fetch)) = live_fixture {
            cmd.env("TD_MTA_TEST_MAIL", mail)
                .env("TD_MTA_TEST_FETCH", fetch);
        }
        cmd.env("TD_TEST_TRUSTED_ROOT", "private")
            .env("CARGO_PROFILE_RELEASE_DEBUG", "1")
            .env("CARGO_PROFILE_RELEASE_STRIP", "none")
            .args([
                "--release",
                "--test",
                "postgres_probe",
                "--",
                "--exact",
                "real_postgres_performance_harness",
                "--ignored",
                "--nocapture",
            ])
            .stdout(Stdio::piped());
        return crate::native_tests::run_cases(cmd).map(|()| None);
    }
    if action == "build" {
        cmd.arg("--release");
    }
    if action == "clippy" {
        cmd.args(["--all-targets", "--", "-D", "warnings"]);
    }
    if !postgres {
        let mut child = Child(cmd.spawn().map_err(|e| format!("crypto {action}: {e}"))?);
        let status = child
            .0
            .wait()
            .map_err(|e| format!("crypto {action} wait: {e}"))?;
        if !status.success() {
            return Err(format!("crypto {action} failed: {status}"));
        }
        return Ok(None);
    }
    let mut client = command("test", "td-postgres/Cargo.toml");
    client
        .env(crate::test_root::ENV, "private")
        .args([
            "--test",
            "postgres",
            "--",
            "--ignored",
            "--exact",
            "real_postgres",
        ])
        .stdout(Stdio::piped());
    crate::native_tests::run_cases(client)?;
    let (mail, fetch) = live_fixture.ok_or("missing mail integration fixtures")?;
    // One process per case: probes running concurrently in one process
    // contend for td-mta's process-wide tickets (TESTING.md, "Native mail
    // fixtures").
    for (selector, target, case) in [
            ("--test", "postgres_probe", "real_postgres_td_mail_reads_and_downloads"),
            ("--test", "postgres_probe", "real_postgres_td_mail_sends_plain_text"),
            ("--test", "postgres_probe", "real_postgres_executable_receives_and_serves_database_profiles"),
            ("--test", "postgres_probe", "real_postgres_mail_schema_bounds_references_and_rollback"),
            ("--test", "postgres_probe", "real_postgres_uploads_publish_chunks_quotas_and_retained_outcomes"),
            ("--test", "postgres_probe", "real_postgres_email_views_keep_metadata_values_and_bodies_on_one_snapshot"),
            ("--test", "postgres_probe", "real_postgres_smtp_owner_accepts_after_uncertain_commit"),
            ("--bin", "td-mta-deploy", "physical::postgres_test::real_postgres_backup_replays_to_exact_marker_without_later_mail"),
            ("--bin", "td-mta-deploy", "service_database::postgres_test::real_postgres_provisions_five_scram_roles_and_atomically_replaces_grants"),
            ("--bin", "td-mta-deploy", "activate::transport::postgres_test::real_postgres_fence_file_and_live_mode_close_new_connections"),
            ("--bin", "td-mta-deploy", "postgres_minors::postgres_test::real_postgres_minor_release_checks_count_and_gin_indexes_rebuild"),
            ("--bin", "td-mta-deploy", "tddb::rehearsal::postgres_test::real_postgres_rehearsal_converts_imports_verifies_and_compares"),
        ] {
            let mut fixture = command("test", manifest);
            fixture
                .env("CARGO_PROFILE_RELEASE_DEBUG", "1")
                .env("CARGO_PROFILE_RELEASE_STRIP", "none")
                .env("TD_MTA_TEST_MAIL", &mail)
                .env("TD_MTA_TEST_FETCH", &fetch)
                .env("TD_TEST_TRUSTED_ROOT", "private")
                .envs(tddb_tools.iter().map(|(key, tool)| (key, tool)))
                .args([
                    "--release",
                    selector,
                    target,
                    "--",
                    "--exact",
                    case,
                    "--ignored",
                    "--nocapture",
                ]);
            fixture.stdout(Stdio::piped());
            // Detached, as the deployed service runs: psql then reads its
            // password prompts from stdin, not a terminal. Only this case:
            // a terminal's interrupt no longer reaches the test binary.
            if case.starts_with("service_database::") {
                crate::sandbox::new_session(&mut fixture);
            }
            crate::native_tests::run_cases(fixture)?;
        }
    let mut drill = command("test", "builder/Cargo.toml");
    drill
        .env("TD_TEST_TRUSTED_ROOT", "private")
        .args([
            "--release",
            "--test",
            "mail_restore_drill",
            "--",
            "--ignored",
            "--exact",
            "real_archive_round_trip",
            "--nocapture",
        ])
        .stdout(Stdio::piped());
    crate::native_tests::run_cases(drill)?;
    Ok(None)
}

/// The td-db tools the deployment's rehearsal case runs: each crate's
/// manifest, the program and the variable naming its executable.
const TDDB_TOOLS: &[(&str, &str, &str)] = &[
    (
        "td-db-server/Cargo.toml",
        "td-db-server",
        "TD_MTA_TEST_TDDB_SERVER",
    ),
    (
        "td-mta-pg2db/Cargo.toml",
        "td-mta-pg2db",
        "TD_MTA_TEST_PG2DB",
    ),
];

const MAIL_POSTGRES_TOOLS: &[&str] = &["postgres", "pg_ctl", "psql", "pg_dump", "pg_restore"];
const BACKUP_TOOLS: &[&str] = &["pg_receivewal", "pg_basebackup", "pg_verifybackup"];

/// Resolve one complete PostgreSQL 17 tool directory from PATH's first initdb.
fn postgres_bin(path: &str, extra: &[&str]) -> Result<(PathBuf, String)> {
    let need =
        "native mail tests require the PostgreSQL 17 server, client and backup tools together";
    postgres_tools(path, need, MAIL_POSTGRES_TOOLS, extra)
}

/// The directory of PATH's first initdb, holding `tools` and `extra`
/// beside it and a PostgreSQL 17 `postgres`, and that server's version;
/// `need` says what requires them.
pub(crate) fn postgres_tools(
    path: &str,
    need: &str,
    tools: &[&str],
    extra: &[&str],
) -> Result<(PathBuf, String)> {
    let initdb = crate::stage0::find_in_path(path, "initdb")
        .ok_or_else(|| format!("{need}: no initdb on PATH"))?;
    let bin = initdb
        .parent()
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| format!("{need}: initdb is in a relative PATH entry"))?;
    for &name in tools.iter().chain(extra) {
        if !crate::stage0::is_exec(&bin.join(name)) {
            return Err(format!(
                "{need}: {} has initdb but no {name}",
                bin.display()
            ));
        }
    }
    let postgres = bin.join("postgres");
    let mut cmd = Command::new(&postgres);
    cmd.arg("--version").stdin(Stdio::null());
    let out = crate::spawn::past_a_busy_program(|| cmd.output())
        .map_err(|e| format!("{need}: {} --version: {e}", postgres.display()))?;
    let version = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || postgres_major(&version) != Some("17") {
        return Err(format!(
            "{need}: {} --version reports {:?}",
            postgres.display(),
            version.trim()
        ));
    }
    Ok((bin.to_path_buf(), version.trim().to_string()))
}

/// The major version in `postgres --version`'s "postgres (PostgreSQL) 17.10",
/// which a distribution may follow with its own suffix.
fn postgres_major(version: &str) -> Option<&str> {
    let release = version.trim().strip_prefix("postgres (PostgreSQL) ")?;
    release
        .split(|ch: char| !ch.is_ascii_digit())
        .next()
        .filter(|major| !major.is_empty())
}

fn fixture_executable(
    mut command: Command,
    name: &str,
    kind: crate::crypto_isolated::ArtifactKind,
    target: &Path,
) -> Result<PathBuf> {
    use std::io::Read;
    command
        .arg("--message-format=json-render-diagnostics")
        .stdout(Stdio::piped());
    let mut child = Child(
        command
            .spawn()
            .map_err(|e| format!("{name} fixture build: {e}"))?,
    );
    let mut output = Vec::new();
    child
        .0
        .stdout
        .take()
        .ok_or("fixture build has no stdout")?
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut output)
        .map_err(|e| format!("read {name} fixture build: {e}"))?;
    if output.len() > 8 * 1024 * 1024 {
        return Err("fixture build output exceeds ceiling".into());
    }
    if !child
        .0
        .wait()
        .map_err(|e| format!("{name} fixture wait: {e}"))?
        .success()
    {
        return Err(format!("{name} fixture build failed"));
    }
    let messages = std::str::from_utf8(&output).map_err(|e| format!("{name} fixture JSON: {e}"))?;
    let executable = crate::crypto_isolated::artifact_path(messages, name, kind)?
        .canonicalize()
        .map_err(|e| format!("{name} fixture executable: {e}"))?;
    if !executable.starts_with(target) || !executable.is_file() {
        return Err(format!("{name} fixture escaped target directory"));
    }
    Ok(executable)
}

#[cfg(test)]
mod tests {
    use super::*;
    static UNLIMITED: allocation::Alloc = allocation::Alloc::UNLIMITED;

    /// Refused before validation reads the root, so no checkout is needed.
    #[test]
    fn on_demand_actions_take_their_manifests_and_unknown_actions_refuse() {
        let root = Path::new("/nonexistent-td-root");
        let actions =
            Some("crypto-cargo accepts only test, clippy, build, perf or postgres-integration");
        assert_eq!(
            run_inner(
                &UNLIMITED,
                root,
                crate::integration::POSTGRES,
                "td-crypto/Cargo.toml"
            )
            .err()
            .as_deref(),
            actions
        );
        let mail = run_inner(
            &UNLIMITED,
            root,
            crate::integration::POSTGRES,
            "td-mta/Cargo.toml",
        )
        .err();
        assert!(mail.is_some());
        assert_ne!(mail.as_deref(), actions);
        // td-crypto passes the perf gate and fails only at validation.
        let crypto = run_inner(&UNLIMITED, root, "perf", "td-crypto/Cargo.toml").err();
        assert!(crypto.is_some());
        assert_ne!(
            crypto.as_deref(),
            Some("crypto-cargo perf measures only td-mta and td-crypto")
        );
        assert_eq!(
            run_inner(&UNLIMITED, root, "perf", "td-tls-provider/Cargo.toml")
                .err()
                .as_deref(),
            Some("crypto-cargo perf measures only td-mta and td-crypto")
        );
        assert_eq!(
            run_inner(&UNLIMITED, root, "leakage", "td-crypto/Cargo.toml")
                .err()
                .as_deref(),
            actions
        );
        assert_eq!(
            run_inner(&UNLIMITED, root, "test", "td-primitives/Cargo.toml")
                .err()
                .as_deref(),
            Some("manifest has no crypto admission")
        );
        assert_eq!(
            run_inner(&UNLIMITED, root, "bench", "td-mta/Cargo.toml")
                .err()
                .as_deref(),
            actions
        );
    }

    #[test]
    fn postgres_major_reads_the_release_line() {
        assert_eq!(postgres_major("postgres (PostgreSQL) 17.10\n"), Some("17"));
        assert_eq!(
            postgres_major("postgres (PostgreSQL) 17.2 (Debian 17.2-1.pgdg120+1)"),
            Some("17")
        );
        assert_eq!(postgres_major("postgres (PostgreSQL) 16.4"), Some("16"));
        assert_eq!(postgres_major("postgres (PostgreSQL) 18beta1"), Some("18"));
        assert_eq!(postgres_major("psql (PostgreSQL) 17.10"), None);
        assert_eq!(postgres_major("postgres (PostgreSQL) beta"), None);
    }

    /// PATH's first initdb picks the directory, the other tools must sit
    /// beside it, and the release must be 17; each refusal says what is
    /// missing.
    #[test]
    fn postgres_bin_takes_one_directory_from_path() {
        use std::os::unix::fs::PermissionsExt;
        let owned = crate::test_temp::TempDir::new("td-crypto-postgres-bin").unwrap();
        let (early, late) = (owned.path().join("early"), owned.path().join("late"));
        std::fs::create_dir(&early).unwrap();
        std::fs::create_dir(&late).unwrap();
        let tool = |dir: &Path, name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let path = format!("{}:{}", early.display(), late.display());
        let err = postgres_bin(&path, BACKUP_TOOLS).unwrap_err();
        assert!(err.ends_with("no initdb on PATH"), "{err}");
        tool(&late, "initdb", "exit 0");
        for &name in MAIL_POSTGRES_TOOLS.iter().chain(BACKUP_TOOLS) {
            tool(&late, name, "exit 0");
        }
        tool(&late, "postgres", "echo 'postgres (PostgreSQL) 17.10'");
        tool(&early, "initdb", "exit 0");
        tool(&early, "pg_ctl", "exit 0");
        let err = postgres_bin(&path, BACKUP_TOOLS).unwrap_err();
        assert!(err.contains(&format!("{} has initdb but no postgres", early.display())));
        tool(&early, "postgres", "echo 'postgres (PostgreSQL) 16.4'");
        for name in [
            "psql",
            "pg_dump",
            "pg_restore",
            "pg_receivewal",
            "pg_basebackup",
            "pg_verifybackup",
        ] {
            if name == "pg_receivewal" {
                assert!(postgres_bin(&path, &[]).unwrap_err().contains("16.4"));
            }
            let err = postgres_bin(&path, BACKUP_TOOLS).unwrap_err();
            assert!(
                err.contains(&format!("{} has initdb but no {name}", early.display())),
                "{err}"
            );
            tool(&early, name, "exit 0");
        }
        let err = postgres_bin(&path, BACKUP_TOOLS).unwrap_err();
        assert!(
            err.contains("reports \"postgres (PostgreSQL) 16.4\""),
            "{err}"
        );
        std::fs::remove_file(early.join("initdb")).unwrap();
        assert_eq!(
            postgres_bin(&path, BACKUP_TOOLS).unwrap(),
            (late.clone(), "postgres (PostgreSQL) 17.10".to_string())
        );
    }
}
