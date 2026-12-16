//! System tools exposed read-only to a ready job. Never forward the
//! worker's PATH, which can include home directories and relative entries.
use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

const SYSTEM: &[&str] = &[
    "/bin",
    "/lib",
    "/lib64",
    "/usr",
    "/td/store",
    "/etc/os-release",
];
const BASE: &str = "/toolchain/bin:/bin:/usr/bin";
const STORE: &str = "/gnu/store";

fn profile_bin(path: &str) -> bool {
    let Some((item, leaf)) = path
        .strip_prefix("/gnu/store/")
        .and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    matches!(leaf, "bin" | "sbin")
        && !matches!(item, "" | "." | "..")
        && item
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+._-".contains(&b))
}

pub(crate) fn search(
    buf: &mut [u8],
    dirs: impl Iterator<Item = impl AsRef<Path>>,
) -> io::Result<&str> {
    let mut out = io::Cursor::new(buf);
    out.write_all(BASE.as_bytes())?;
    for path in dirs {
        let Some(dir) = path.as_ref().to_str().filter(|s| profile_bin(s)) else {
            continue;
        };
        let written = out
            .get_ref()
            .get(..out.position() as usize)
            .ok_or(io::ErrorKind::InvalidData)?;
        if !written
            .split(|b| *b == b':')
            .any(|seen| seen == dir.as_bytes())
        {
            write!(out, ":{dir}")?;
        }
    }
    let n = out.position() as usize;
    out.into_inner()
        .get(..n)
        .and_then(|p| std::str::from_utf8(p).ok())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

pub(crate) fn configure(cmd: &mut Command) -> io::Result<()> {
    for path in SYSTEM {
        if Path::new(path).try_exists()? {
            cmd.args(["--store-item-at", path, path]);
        }
    }
    // A Guix profile in HOME or /run resolves into the immutable store.
    // Dynamic loaders, interpreters and wrapper scripts also name that store.
    if !Path::new(STORE).is_dir() {
        cmd.env("PATH", BASE);
        return Ok(());
    }
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs = env::split_paths(&path)
        .filter(|p| p.is_absolute())
        .chain(std::iter::once("/run/current-system/profile/bin".into()))
        .filter_map(|p| p.canonicalize().ok())
        .filter(|p| p.is_dir());
    let mut buf = [0; 16384];
    cmd.args(["--store-item-at", STORE, STORE])
        .env("PATH", search(&mut buf, dirs)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unique_store_bins_in_order() {
        let dirs = [
            ".",
            "/home/user/bin",
            "/gnu/store//bin",
            "/gnu/store/./bin",
            "/gnu/store/../bin",
            "/gnu/store/space here/bin",
            "/gnu/store/x:y/bin",
            "/gnu/store/profile/bin/",
            "/gnu/store/profile/bin/sub",
            "/gnu/store/a/private/bin",
            "/gnu/store/test-profile/bin",
            "/gnu/store/profile/bin:/tmp",
            "/gnu/store/system/sbin",
            "/gnu/store/test-profile/bin",
        ];
        let expected =
            "/toolchain/bin:/bin:/usr/bin:/gnu/store/test-profile/bin:/gnu/store/system/sbin";
        let mut exact = vec![0; expected.len()];
        assert_eq!(search(&mut exact, dirs.into_iter()).ok(), Some(expected));
        exact.pop();
        assert!(search(&mut exact, dirs.into_iter()).is_err());
    }
}
