use td_recipe::types::CheckRunner;

use crate::check_runner::RecipeCheckRunner;

mod basic;
// Managed VM templates are host commands outside the recipe graph.
pub(crate) mod provisioned_account;
pub(crate) mod release_source;
pub(crate) mod vm_template;
// VM boot commands own their runner outside the recipe gate.
pub(crate) mod native_boot;
pub(crate) mod run;
mod rust_toolchain;
mod ssh_interop;
mod tls_suite;
mod tzdata;

/// The module above whose code a check of this runner is, which its key
/// holds (`catalog::check_body_digest`).
pub(crate) fn body(check_runner: CheckRunner) -> &'static str {
    match check_runner {
        CheckRunner::BuildOnly => "basic",
        CheckRunner::RustToolchain => "rust_toolchain",
        CheckRunner::Tzdata => "tzdata",
        CheckRunner::SshInterop => "ssh_interop",
        CheckRunner::TlsSuite => "tls_suite",
    }
}

pub(crate) fn run(
    check_runner: CheckRunner,
    runner: &RecipeCheckRunner,
    stem: &str,
) -> Result<(), String> {
    match check_runner {
        CheckRunner::BuildOnly => basic::run_build_only(runner, stem),
        CheckRunner::RustToolchain => rust_toolchain::run(runner),
        CheckRunner::Tzdata => tzdata::run(runner),
        CheckRunner::SshInterop => ssh_interop::run(runner),
        CheckRunner::TlsSuite => tls_suite::run(runner),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key holds the body that `run` dispatches to.
    #[test]
    fn every_runner_is_keyed_by_the_body_it_runs() {
        let source = include_str!("mod.rs");
        let (_, run) = source.split_once("\npub(crate) fn run(").unwrap();
        let (run, _) = run.split_once("\n}\n").unwrap();
        let mut arms = 0;
        for line in run.lines().filter(|line| line.contains("=> ")) {
            let (runner, call) = line.trim().split_once(" => ").unwrap();
            let runner = match runner {
                "CheckRunner::BuildOnly" => CheckRunner::BuildOnly,
                "CheckRunner::RustToolchain" => CheckRunner::RustToolchain,
                "CheckRunner::Tzdata" => CheckRunner::Tzdata,
                "CheckRunner::SshInterop" => CheckRunner::SshInterop,
                "CheckRunner::TlsSuite" => CheckRunner::TlsSuite,
                other => panic!("{other}: name it here"),
            };
            assert_eq!(call.split("::").next(), Some(body(runner)));
            assert!(td_recipe::catalog::check_body_digest(body(runner)).is_some());
            arms += 1;
        }
        assert_eq!(source.matches("\n        CheckRunner::").count(), 2 * arms);
        let digest = |runner| td_recipe::catalog::check_body_digest(body(runner));
        assert_ne!(digest(CheckRunner::BuildOnly), digest(CheckRunner::Tzdata));
    }
}
