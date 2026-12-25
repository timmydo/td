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
