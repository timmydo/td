//! How much memory this process may use.
use crate::invalid;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use td_alloc::format_into;

pub(crate) fn read_text(mut input: impl Read, buf: &mut [u8]) -> io::Result<&str> {
    let mut n = 0;
    loop {
        if n == buf.len() {
            return Err(invalid());
        }
        let len = match input.read(buf.get_mut(n..).ok_or_else(invalid)?) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if len == 0 {
            return std::str::from_utf8(buf.get(..n).ok_or_else(invalid)?).map_err(|_| invalid());
        }
        n += len;
    }
}

fn meminfo_mib(info: &str, field: &str) -> Option<u64> {
    let kib = info
        .lines()
        .find_map(|line| line.strip_prefix(field))?
        .trim()
        .strip_suffix(" kB")?;
    Some(kib.trim().parse::<u64>().ok()? >> 10)
}

/// What new programs could still take, and all there is, in MiB.
pub(crate) fn free_memory_mib() -> io::Result<(u64, u64)> {
    let mut buf = [0; 16384];
    let info = read_text(File::open("/proc/meminfo")?, &mut buf)?;
    let of = |field| meminfo_mib(info, field).ok_or_else(invalid);
    Ok((of("MemAvailable:")?, of("MemTotal:")?))
}

/// MemTotal, lowered to any finite cgroup v2 `memory.max` above this
/// process.
pub(crate) fn host_memory_mib() -> io::Result<u64> {
    let mut buf = [0; 16384];
    let info = read_text(File::open("/proc/meminfo")?, &mut buf)?;
    let total = meminfo_mib(info, "MemTotal:").ok_or_else(invalid)?;
    let mut buf = [0; 4096];
    let groups = read_text(File::open("/proc/self/cgroup")?, &mut buf)?;
    Ok(cgroup_limit_mib(Path::new("/sys/fs/cgroup"), groups)?
        .map_or(total, |limit| total.min(limit)))
}

/// The lowest finite `memory.max` from the unified group in `groups`
/// (`/proc/self/cgroup`) up to `root`, the cgroup v2 mount.
fn cgroup_limit_mib(root: &Path, groups: &str) -> io::Result<Option<u64>> {
    let Some(group) = groups.lines().find_map(|line| line.strip_prefix("0::")) else {
        return Ok(None);
    };
    let mut lowest = None;
    for dir in Path::new(group).ancestors() {
        let mut name = [0; 8400];
        let path = format_into(
            &mut name,
            format_args!(
                "{}{}/memory.max",
                root.to_str().ok_or_else(invalid)?,
                dir.to_str().ok_or_else(invalid)?.trim_end_matches('/')
            ),
        )
        .map_err(|_| invalid())?;
        let file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        let mut value = [0; 32];
        let value = read_text(file, &mut value)?.trim_end();
        if value != "max" {
            let mib = value.parse::<u64>().map_err(|_| invalid())? >> 20;
            lowest = Some(lowest.map_or(mib, |old: u64| old.min(mib)));
        }
    }
    Ok(lowest)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn the_total_is_read_in_mebibytes() {
        let info = "MemTotal:       65107524 kB\nMemFree:         1048576 kB\n";
        assert_eq!(meminfo_mib(info, "MemTotal:"), Some(63581));
        assert_eq!(meminfo_mib("MemFree: 1 kB\n", "MemTotal:"), None);
        assert!(host_memory_mib().unwrap() > 0);
    }

    #[test]
    fn the_lowest_finite_cgroup_memory_limit_bounds_the_host() -> io::Result<()> {
        let root = td_fs::TempDir::new("forge-cgroup")?;
        fs::create_dir_all(root.join("a/b/c"))?;
        fs::write(root.join("a/memory.max"), b"8589934592\n")?;
        fs::write(root.join("a/b/memory.max"), b"max\n")?;
        fs::write(root.join("a/b/c/memory.max"), b"17179869184\n")?;
        let limit = |groups| cgroup_limit_mib(root.path(), groups);
        assert_eq!(limit("0::/a/b/c\n")?, Some(8192));
        assert_eq!(limit("0::/a/b\n")?, Some(8192));
        assert_eq!(limit("0::/\n")?, None);
        assert_eq!(limit("1:name=systemd:/a\n")?, None);
        fs::write(root.join("a/memory.max"), b"lots\n")?;
        assert!(limit("0::/a\n").is_err());
        Ok(())
    }
}
