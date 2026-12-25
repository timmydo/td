//! BoringSSL's test suite, with this program as the shim it drives.
use std::path::Path;
use std::process::Command;

/// The tests switched off, each with why, and what the suite's names for errors
/// are called here.
const CONFIG: &str = include_str!("../suite.json");

/// Tests of this suite's that pass, and those that ask for a feature td-tls
/// does not have. A test that stops running would not fail, so both are held
/// to the number they should be.
const PASSED: usize = 621;
const UNIMPLEMENTED: usize = 5431;

/// When the runner takes a read or write to hang.
const IDLE: &str = "5m";

pub const MARKER: &str = "TD-TLS-SUITE-OK";

pub fn run(runner: &Path, dir: &Path) -> Result<(), String> {
    let config = dir.join("suite.json");
    std::fs::write(&config, CONFIG).map_err(|e| format!("write {}: {e}", config.display()))?;
    let shim = std::env::current_exe().map_err(|e| format!("find this program: {e}"))?;
    let output = Command::new(runner)
        .arg("-shim-path")
        .arg(shim)
        .arg("-shim-extra-flags=-shim")
        .arg("-shim-config")
        .arg(&config)
        .args(["-allow-unimplemented", "-pipe", "-num-workers", "4"])
        // Its 15 seconds are not enough on a machine with much other work.
        .args(["-idle-timeout", IDLE])
        .current_dir(dir)
        .env("TMPDIR", dir)
        .output()
        .map_err(|e| format!("start {}: {e}", runner.display()))?;
    let report = String::from_utf8_lossy(&output.stdout);
    let count = |word: &str| report.lines().filter(|l| l.starts_with(word)).count();
    let counts = (count("PASSED ("), count("UNIMPLEMENTED ("));
    if !output.status.success() || counts != (PASSED, UNIMPLEMENTED) {
        for line in report.lines() {
            if !line.starts_with("PASSED (") && !line.starts_with("UNIMPLEMENTED (") {
                println!("{line}");
            }
        }
        return Err(format!(
            "{}; (passed, not in td-tls) = {counts:?}, not {:?}: {}",
            output.status,
            (PASSED, UNIMPLEMENTED),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    println!("{MARKER} {PASSED}");
    Ok(())
}
