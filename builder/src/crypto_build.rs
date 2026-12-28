//! Offline host/sandbox qualification of the named private crypto closure.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, String>;

pub(crate) fn validate(root: &Path, name: &str) -> Result<()> {
    crate::crypto_policy::cargo_config(root)?;
    validate_sources(root, name)
}

pub(crate) fn validate_sources(root: &Path, name: &str) -> Result<()> {
    let engine = crate::crypto_policy::engine(root)?;
    crate::crypto_policy::on(engine, name)?;
    for name in crate::crypto_policy::sources(engine, name) {
        crate::crypto_policy::no_build_script(root, name)?;
        for file in ["Cargo.toml", "Cargo.lock"] {
            let text = std::fs::read_to_string(root.join(name).join(file))
                .map_err(|e| format!("read {name}/{file}: {e}"))?;
            if file == "Cargo.toml" {
                crate::crypto_policy::manifest_pin(name, &text)?;
            } else {
                crate::crypto_policy::lock_pin(engine, name, &text)?;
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

/// Judges the checkout at `root` and runs Cargo in `view`, which is `root`
/// itself but for a crate's step.
pub(crate) fn run(root: &Path, view: &Path, action: &str, manifest: &str) -> Result<()> {
    if !matches!(action, "test" | "clippy" | "build" | "perf") {
        return Err("crypto-cargo accepts only test, clippy, build or perf".into());
    }
    let name = manifest
        .strip_suffix("/Cargo.toml")
        .filter(|name| crate::crypto_policy::admitted(name))
        .ok_or("manifest has no crypto admission")?;
    if action == "perf" && name != "td-crypto" {
        return Err("crypto-cargo perf measures only td-crypto".into());
    }
    validate(root, name)?;
    let home = Scratch::create(view)?;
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
    let path = format!(
        "{rustpath}:{ccpath}:{}",
        std::env::var("PATH").unwrap_or_default()
    );
    let vendor = crate::host_bin::prepare_crypto_vendor(root)?;
    let vendor = vendor
        .canonicalize()
        .map_err(|e| format!("crypto vendor path: {e}"))?;
    let vendor = vendor.to_str().ok_or("crypto vendor path must be UTF-8")?;
    let quoted = td_engine::json::Json::Str(vendor.into()).to_json_string();
    // Concurrent legs share this directory, so every build into it uses the
    // crypto vendor directory.
    let target_dir = std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| match view == root {
        true => root.join(".td-build-cache/crypto-target").into_os_string(),
        // Beside the views, for those of one run.
        false => view.with_file_name("crypto-target").into_os_string(),
    });
    let command = |verb: &str, manifest: &str| {
        let mut cmd = Command::new(&cargo);
        if view != root {
            crate::host_bin::hide_checkout(&mut cmd, root, view);
            cmd.env_remove(crate::host_bin::VIEW_ENV).env("PWD", view);
        }
        cmd.current_dir(view)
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
            .env_remove("TD_MTA_TEST_TLS_PEER")
            .env_remove("TD_MTA_TEST_DB_SERVER")
            .env_remove("TD_MTA_TEST_MAIL_CLIENT")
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
    let engine = crate::crypto_policy::engine(root)?;
    crate::crypto_policy::active_graph_in(engine, view, name, graph)?;
    if action == "perf" {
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
        return crate::native_tests::run_cases(cmd);
    }
    let mut cmd = command(action, manifest);
    if name == "td-mta" && action == "test" {
        std::fs::create_dir_all(&target_dir).map_err(|e| format!("crypto fixture target: {e}"))?;
        let target = Path::new(&target_dir)
            .canonicalize()
            .map_err(|e| format!("crypto fixture target: {e}"))?;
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
        let mut server = command("build", "td-db-server/Cargo.toml");
        // Unoptimised, its largest transactions can take longer than a store allows.
        server.args(["--config", "profile.dev.opt-level=1"]);
        server.args(["--bin", "td-db-server"]);
        cmd.env(
            "TD_MTA_TEST_DB_SERVER",
            fixture_executable(
                server,
                "td-db-server",
                crate::crypto_isolated::ArtifactKind::Installed,
                &target,
            )?,
        );
        let mut client = command("build", "td-mail/Cargo.toml");
        client.args(["--bin", "td-mail"]);
        cmd.env(
            "TD_MTA_TEST_MAIL_CLIENT",
            fixture_executable(
                client,
                "td-mail",
                crate::crypto_isolated::ArtifactKind::Installed,
                &target,
            )?,
        );
        // glibc raises this threshold to the largest block it frees, and the
        // heap of every service thread then keeps such blocks: most of the
        // test memory ceiling, for memory nobody uses.
        cmd.env("MALLOC_MMAP_THRESHOLD_", "131072");
        // Match Cargo's embedded CLI paths to the fixture's canonical ones.
        cmd.env(crate::test_root::ENV, "mail")
            .env("CARGO_TARGET_DIR", &target);
    }
    if action == "build" {
        cmd.arg("--release");
    }
    if action == "clippy" {
        cmd.args(["--all-targets", "--", "-D", "warnings"]);
    }
    let mut child = Child(cmd.spawn().map_err(|e| format!("crypto {action}: {e}"))?);
    let status = child
        .0
        .wait()
        .map_err(|e| format!("crypto {action} wait: {e}"))?;
    if !status.success() {
        return Err(format!("crypto {action} failed: {status}"));
    }
    Ok(())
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

    /// Refused before validation reads the root, so no checkout is needed.
    #[test]
    fn on_demand_actions_take_their_manifests_and_unknown_actions_refuse() {
        let root = Path::new("/nonexistent-td-root");
        let refusal = |action: &str, manifest: &str| run(root, root, action, manifest).unwrap_err();
        let actions = "crypto-cargo accepts only test, clippy, build or perf";
        for action in ["postgres-integration", "leakage", "bench"] {
            assert_eq!(refusal(action, "td-mta/Cargo.toml"), actions);
        }
        // td-crypto passes the perf gate and fails only at validation.
        let perf = "crypto-cargo perf measures only td-crypto";
        assert_ne!(refusal("perf", "td-crypto/Cargo.toml"), perf);
        for manifest in ["td-mta/Cargo.toml", "td-tls-provider/Cargo.toml"] {
            assert_eq!(refusal("perf", manifest), perf);
        }
        assert_eq!(
            refusal("test", "td-primitives/Cargo.toml"),
            "manifest has no crypto admission"
        );
    }
}
