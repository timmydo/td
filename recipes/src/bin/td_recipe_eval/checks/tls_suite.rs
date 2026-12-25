//! td-tls-suite's run of BoringSSL's tests (td-tls/DESIGN.md, "Proof"). Its
//! runner listens on the loopback, which a build has not, and starts td's shim
//! for each test in the one `store-ns`.

use super::rust_toolchain::path_basename;
use crate::check_runner::{RecipeCheckRunner, TD_STORE_DIR};

const STEM: &str = "td-tls-suite";
/// td-tls-peers says it when as many tests passed, were of features td-tls does
/// not have and are switched off as its source says there are, and those that
/// want another alert than td's failed by td's.
const MARKER: &str = "TD-TLS-SUITE-OK ";

pub(super) fn run(runner: &RecipeCheckRunner) -> Result<(), String> {
    runner.prepare_recipe_target(STEM)?;
    let build_out = runner.build_plan(STEM)?;
    let in_store = |rung: &str| -> Result<String, String> {
        let output = runner.ladder_out_from(&build_out, rung)?;
        Ok(format!("{TD_STORE_DIR}/{}", path_basename(&output)?))
    };
    let program = format!("{}/bin/td-tls-peers", in_store("td-tls-peers")?);
    let suite = format!("{}/bin/runner", in_store(STEM)?);
    // The namespace's /tmp is its own, and empty.
    let report = runner.store_ns_output(&[&program, "suite", &suite, "/tmp"], None)?;
    let passed = verdict(&report)?;
    println!("PASS: td-tls-suite: {passed} of BoringSSL's tests pass against td-tls");
    Ok(())
}

fn verdict(report: &str) -> Result<u32, String> {
    report
        .lines()
        .find_map(|line| line.strip_prefix(MARKER))
        .and_then(|count| count.trim().parse::<u32>().ok())
        .filter(|passed| *passed > 0)
        .ok_or_else(|| format!("td-tls-suite: no result from the suite:\n{report}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_counted_marker_is_a_pass() {
        assert_eq!(verdict("x\nTD-TLS-SUITE-OK 621\n"), Ok(621));
        for not in ["", "TD-TLS-SUITE-OK 0\n", "TD-TLS-SUITE-OK many\n"] {
            assert!(verdict(not).is_err());
        }
    }
}
