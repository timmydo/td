//! What the integration tests share: a short trusted parent for run
//! directories.

use std::path::{Path, PathBuf};

/// A short parent for run directories, so that socket paths fit 107
/// bytes and pass td-fs's socket checks however long the checkout's
/// path is: the test user's, and it and every directory above it owned
/// by root or the test user and written by neither group nor others, as
/// `check_server_socket` requires of a shared socket's ancestors. Tried
/// in turn: `XDG_RUNTIME_DIR`, `HOME`, the temporary directory, and the
/// worktree's `.td-build-cache/t`, made 0700. In the check host's user
/// namespace root's directories read as the overflow UID, so none
/// qualifies there; the gate runs these tests in its private trusted
/// root (the manifest's `trusted-test-root`), whose `/` and `/tmp` are
/// the test user's.
fn trusted_root() -> Option<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let trusted = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_dir() && m.uid() == uid)
            && p.ancestors().all(|a| {
                std::fs::symlink_metadata(a).is_ok_and(|m| {
                    m.is_dir() && (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0
                })
            })
    };
    let env = ["XDG_RUNTIME_DIR", "HOME"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .chain([std::env::temp_dir()]);
    let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.td-build-cache/t");
    let made = || {
        if std::fs::create_dir_all(&own).is_ok() {
            let _ = std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o700));
        }
        own.clone()
    };
    for p in env.chain(std::iter::once_with(made)) {
        if !p.is_absolute() {
            continue;
        }
        let Ok(p) = std::fs::canonicalize(&p) else {
            continue;
        };
        if p.as_os_str().len() <= 64 && trusted(&p) {
            return Some(p);
        }
    }
    None
}

pub fn short_root() -> PathBuf {
    trusted_root().unwrap_or_else(|| {
        panic!(
            "no directory for sockets that td-fs trusts: XDG_RUNTIME_DIR, HOME, the \
             temporary directory and the worktree's .td-build-cache all fail its checks"
        )
    })
}
