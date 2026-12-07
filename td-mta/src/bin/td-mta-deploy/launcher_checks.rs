//! Qualify the exact mail release before pushing it to the production mirror.
use super::{clear_git_location, Local, R};
use crate::common::{child_in, file_matches, require_in};
use std::{fs, io::ErrorKind, path::Path, process::Command};
use td_alloc::Alloc;

pub(super) fn verified(
    admission: &Alloc,
    cache: &Path,
    scratch: &Path,
    revision: &str,
    controller: &str,
    run: impl FnOnce() -> R<()>,
) -> R<String> {
    let passes = child_in(admission, cache, "mail-release-passes")?;
    let record = child_in(admission, &passes, revision)?;
    let verdict = td_alloc::format_in(
        admission,
        format_args!("mail-postgres pass {revision} controller {controller}"),
    )?;
    match fs::File::open(&record) {
        Ok(file) => {
            if file_matches(file, verdict.as_bytes(), 256)? {
                println!("Reusing passing mail and PostgreSQL checks for {revision}.");
                return Ok(verdict);
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let pending = child_in(admission, scratch, "mail-pass")?;
    println!("Running mail and PostgreSQL checks for {revision}.");
    run()?;
    fs::create_dir_all(&passes)?;
    fs::write(&pending, &verdict)?;
    fs::rename(pending, record)?;
    Ok(verdict)
}

fn check(admission: &Alloc, cmd: &mut Command, checkout: &Path, label: &'static str) -> R<()> {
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
    require_in(
        admission,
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
        let checkout = child_in(&self.host.admission, scratch, "mail-source")?;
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
        result.and(cleanup.map(|_| ()))
    }

    pub(super) fn mail_checks(&self, checkout: &Path) -> R<()> {
        let builder = child_in(&self.host.admission, checkout, "target/release/td-builder")?;
        let eval = child_in(
            &self.host.admission,
            checkout,
            "target/release/td-recipe-eval",
        )?;
        check(
            &self.host.admission,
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
            &self.host.admission,
            self.cargo(checkout)?.args([
                "test",
                "--frozen",
                "--manifest-path",
                "td-postgres/Cargo.toml",
            ]),
            checkout,
            "td-postgres client tests",
        )?;
        // The real-server suite also prepares the locked mail sources for the unit tests.
        for action in ["postgres-integration", "test"] {
            check(
                &self.host.admission,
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
        check(
            &self.host.admission,
            Command::new(&eval).args(["warm", "postgresql-x86-64-test"]),
            checkout,
            "preparing the PostgreSQL package check",
        )?;
        check(
            &self.host.admission,
            Command::new(eval)
                .args(["check-run", "postgresql-x86-64-test", "1"])
                .env("TD_CHECK_FULL", "1"),
            checkout,
            "PostgreSQL package check",
        )
    }
}
