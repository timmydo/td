//! Identify the current cgroup. Only the server moves, before starting workers.
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use td_engine::allocation::{filled_vec, Alloc};
use td_engine::workload_accounts::{builder_join_mount, BUILDER_JOIN, WORKLOAD_UIDS};

pub(crate) const ADMIN_BUILD: &str = "admin-build";

fn membership(text: &str, uid: u32) -> Option<&'static str> {
    // td-update/ADMIN.md, "Source and build boundary".
    if uid == 985 && text == "0::/system/td-admin/build\n" {
        return Some(ADMIN_BUILD);
    }
    if !WORKLOAD_UIDS.contains(&uid) {
        return None;
    }
    let (account, leaf) = text
        .strip_prefix("0::/td-workload-")?
        .strip_suffix('\n')?
        .split_once('/')?;
    if account.starts_with(['0', '+']) {
        return None;
    }
    if account.parse::<u32>().ok()? != uid {
        return None;
    }
    match leaf {
        "session" => Some("session"),
        "builders" => Some("builders"),
        _ => None,
    }
}

fn read_record<'a>(path: &str, buf: &'a mut [u8]) -> io::Result<&'a str> {
    let mut file = File::open(path)?;
    let mut used = 0;
    loop {
        let rest = buf
            .get_mut(used..)
            .filter(|b| !b.is_empty())
            .ok_or(io::ErrorKind::InvalidData)?;
        let count = file.read(rest)?;
        if count == 0 {
            let bytes = buf.get(..used).ok_or(io::ErrorKind::InvalidData)?;
            return std::str::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into());
        }
        used += count;
    }
}

pub(crate) fn current() -> &'static str {
    read_record("/proc/self/cgroup", &mut [0; 512])
        .ok()
        .and_then(|text| membership(text, crate::sys::getuid()))
        .unwrap_or("unknown")
}

fn join_available(path: &str, uid: u32) -> io::Result<bool> {
    // Each grant can have two long mountpoints. Match firstboot's 1 MiB
    // mount table bound and require EOF before accepting a unique row.
    let mut storage = filled_vec(&Alloc::UNLIMITED, 1024 * 1024 + 1, 0u8)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    Ok(builder_join_mount(read_record(path, &mut storage)?, uid))
}

pub(super) fn join() -> io::Result<()> {
    if current() != "session" {
        return Ok(());
    }
    let uid = crate::sys::getuid();
    if !join_available("/proc/self/mountinfo", uid)? {
        return Ok(());
    }
    let mut join = OpenOptions::new()
        .write(true)
        .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
        .open(BUILDER_JOIN)?;
    let meta = join.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.gid() != uid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if join.write(b"0\n")? != 2 || current() != "builders" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_mount_tables_still_require_a_unique_bind() {
        let temp = crate::test_temp::TempDir::new("check-host-mounts").unwrap();
        let path = temp.path().join("mountinfo");
        let path = path.to_str().unwrap();
        let row = "22 1 0:5 /td-workload-98304/builders/cgroup.procs /run/td-builder-join rw,nosuid,nodev,noexec - cgroup2 cgroup rw\n";
        let grants = "23 1 0:6 / /home/dir rw - btrfs /dev/vda rw\n".repeat(2000);
        std::fs::write(path, format!("{grants}{row}")).unwrap();
        assert!(join_available(path, 98304).unwrap());
        std::fs::write(path, format!("{row}{grants}{row}")).unwrap();
        assert!(!join_available(path, 98304).unwrap());
        std::fs::write(path, format!("{row}{}", grants.repeat(13))).unwrap();
        assert!(join_available(path, 98304).is_err());
    }

    #[test]
    fn admin_build_requires_its_private_account_and_exact_group() {
        let build = "0::/system/td-admin/build\n";
        assert_eq!(membership(build, 985), Some("admin-build"));
        assert_eq!(membership(build, 1000), None);
        assert_eq!(membership(build, 986), None);
        for wrong in [
            "0::/system/td-admin/git\n",
            "0::/system/td-admin/build/child\n",
            "0::/system/td-admin/build\n0::/\n",
            "",
        ] {
            assert_eq!(membership(wrong, 985), None);
        }
    }

    #[test]
    fn only_direct_leaves_in_our_delegation_count() {
        let session = "0::/td-workload-98304/session\n";
        assert_eq!(membership(session, 98304), Some("session"));
        assert_eq!(
            membership("0::/td-workload-98304/builders\n", 98304),
            Some("builders")
        );
        assert_eq!(membership(session, 98305), None);
        for wrong in [
            "0::/td-workload-098304/session\n",
            "0::/td-workload-98304/x/builders\n",
            "0::/td-app-98304/session\n",
            "0::/td-workload-98304/session\n0::/\n",
        ] {
            assert_eq!(membership(wrong, 98304), None);
        }
    }
}
