//! Test-only scripts that a test runs, or has run.
#![allow(clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// Writes `script` to `path`, not executable yet. A shell writes it: a
/// descriptor that this process has open for writing is copied into each
/// child that another test's thread is starting, and until that child runs
/// its own program Linux refuses to run this one (ETXTBSY).
pub(crate) fn write(path: &Path, script: &str) {
    let written = Command::new("/bin/sh")
        .args(["-c", "printf %s \"$2\" > \"$1\"", "sh"])
        .arg(path)
        .arg(script)
        .status()
        .unwrap();
    assert!(written.success(), "{written}: {}", path.display());
}

/// Makes the file at `path` executable.
pub(crate) fn allow(path: &Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Makes `script` the program at `path`.
pub(crate) fn program(path: &Path, script: &str) {
    write(path, script);
    allow(path);
}
