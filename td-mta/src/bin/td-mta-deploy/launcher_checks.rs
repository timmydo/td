//! Qualify the exact mail release before pushing it to the production mirror.
use super::{child, clear_git_location, fmt, require, Local, R};
use std::{fs, io::ErrorKind, path::Path, process::Command};

pub(super) fn verified(
    cache: &Path,
    scratch: &Path,
    revision: &str,
    controller: &str,
    run: impl FnOnce() -> R<()>,
) -> R<String> {
    let passes = child(cache, "mail-release-passes")?;
    let record = child(&passes, revision)?;
    let verdict = fmt(format_args!(
        "mail-postgres pass {revision} controller {controller}"
    ))?;
    match td_fs::read_bounded(&record, 256) {
        Ok(bytes) if bytes == verdict.as_bytes() => {
            println!("Reusing passing mail and PostgreSQL checks for {revision}.");
            return Ok(verdict);
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    println!("Running mail and PostgreSQL checks for {revision}.");
    run()?;
    fs::create_dir_all(&passes)?;
    let pending = child(scratch, "mail-pass")?;
    fs::write(&pending, &verdict)?;
    fs::rename(pending, record)?;
    Ok(verdict)
}

fn check(cmd: &mut Command, checkout: &Path, label: &'static str) -> R<()> {
    for var in [
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "TD_CHECK_SCOPE",
        "TD_CHECK_DEFER_ENGINE",
        "TD_CHECK_DISABLE",
        "TD_BUILDER_SELF",
        "TD_AUTO_REPO_ROOT",
    ] {
        cmd.env_remove(var);
    }
    println!("Mail release check: {label}");
    require(
        clear_git_location(cmd)
            .current_dir(checkout)
            .status()?
            .success(),
        label,
    )
}

impl Local<'_> {
    // The shared package build cache can release a registered worktree's roots
    // after Git removes it. A standalone clone would pin its outputs indefinitely.
    pub(super) fn with_mail_source(
        &self,
        scratch: &Path,
        revision: &str,
        run: impl FnOnce(&Path) -> R<()>,
    ) -> R<()> {
        let checkout = child(scratch, "mail-source")?;
        self.host.run(
            self.git()
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "worktree",
                    "add",
                    "--quiet",
                    "--detach",
                    "--",
                ])
                .arg(&checkout)
                .arg(revision),
        )?;
        let result = run(&checkout);
        let cleanup = self.host.exec(
            self.git()
                .args(["worktree", "remove", "--force", "--"])
                .arg(&checkout),
            &[],
            std::time::Duration::from_secs(300),
            true,
        );
        cleanup?;
        result
    }

    pub(super) fn mail_checks(&self, checkout: &Path) -> R<()> {
        check(
            self.cargo(checkout)?.args([
                "build",
                "--frozen",
                "--release",
                "-p",
                "td-builder",
                "-p",
                "td-recipe",
                "--bin",
                "td-builder",
                "--bin",
                "td-recipe-eval",
            ]),
            checkout,
            "building the candidate's mail test tools",
        )?;
        check(
            self.cargo(checkout)?.args([
                "test",
                "--frozen",
                "--manifest-path",
                "td-postgres/Cargo.toml",
            ]),
            checkout,
            "td-postgres client tests",
        )?;
        let builder = child(checkout, "target/release/td-builder")?;
        // The real-server suite also prepares the locked mail sources for the unit tests.
        for action in ["postgres-integration", "test"] {
            check(
                // Independent cases can contend for the process-wide configuration
                // owner ticket. Each case still exercises its own concurrency.
                Command::new(&builder).env("RUST_TEST_THREADS", "1").args([
                    "gate-crates",
                    "crypto-cargo",
                    action,
                    "--manifest-path",
                    "td-mta/Cargo.toml",
                ]),
                checkout,
                action,
            )?;
        }
        let eval = child(checkout, "target/release/td-recipe-eval")?;
        check(
            Command::new(&eval).args(["warm", "postgresql-x86-64-test"]),
            checkout,
            "preparing the PostgreSQL package check",
        )?;
        check(
            Command::new(eval)
                .args(["check-run", "postgresql-x86-64-test", "1"])
                .env("TD_CHECK_FULL", "1"),
            checkout,
            "PostgreSQL package check",
        )
    }
}
