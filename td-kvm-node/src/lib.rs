//! The KVM device node's grant to one group, shared by td-seatd, which
//! PID 1 runs on a desktop and a builder, and td-firstboot, which runs it on
//! a devbox (td-svc/DESIGN.md; td-forge/DEVBOXES.md, "KVM").
#![forbid(unsafe_code)]

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{lchown, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;

pub const DEVICE: &str = "/dev/kvm";
const MAJOR: u64 = 10;
const MINOR: u64 = 232;
const MODE: u32 = 0o660;

/// Makes the KVM node at `path` root's and `gid`'s, mode 0660, and says
/// whether there is one: a machine without KVM has none. Refuses, unchanged,
/// a link or anything but character device 10:232. The caller is root and
/// `path` is in root's devtmpfs, where nobody else can replace the node
/// between the check and the change.
pub fn assign(path: &Path, gid: u32) -> io::Result<bool> {
    let node = match fs::symlink_metadata(path) {
        Ok(node) => node,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !node.file_type().is_char_device() || !is_kvm(node.rdev()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    grant(path, 0, gid)?;
    Ok(true)
}

fn grant(path: &Path, owner: u32, gid: u32) -> io::Result<()> {
    lchown(path, Some(owner), Some(gid))?;
    fs::set_permissions(path, Permissions::from_mode(MODE))
}

/// Whether `device`, in Linux's encoding, is 10:232.
fn is_kvm(device: u64) -> bool {
    let major = ((device >> 8) & 0xfff) | ((device >> 32) & !0xfff);
    let minor = (device & 0xff) | ((device >> 12) & 0xffff_ff00);
    (major, minor) == (MAJOR, MINOR)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn absence_is_no_error_and_other_nodes_are_refused_unchanged() {
        let root = td_fs::TempDir::new("td-kvm-node").unwrap();
        let path = root.path().join("kvm");
        assert!(!assign(&path, 1000).unwrap());
        let file = root.path().join("file");
        fs::write(&file, []).unwrap();
        for wrong in [Path::new("/dev/null"), root.path(), &file] {
            let before = fs::metadata(wrong).unwrap();
            let error = assign(wrong, 1000).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{wrong:?}");
            let after = fs::metadata(wrong).unwrap();
            assert_eq!(
                (before.uid(), before.gid(), before.mode()),
                (after.uid(), after.gid(), after.mode())
            );
        }
        // A link is refused whatever it names.
        std::os::unix::fs::symlink(DEVICE, &path).unwrap();
        let error = assign(&path, 1000).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    }

    /// On a file of the test's own account, since only root owns the node.
    #[test]
    fn the_grant_is_the_owners_and_groups_alone() {
        let root = td_fs::TempDir::new("td-kvm-node").unwrap();
        let file = root.path().join("file");
        for before in [0o600, 0o666, 0o777] {
            fs::write(&file, []).unwrap();
            fs::set_permissions(&file, Permissions::from_mode(before)).unwrap();
            let own = fs::metadata(&file).unwrap();
            grant(&file, own.uid(), own.gid()).unwrap();
            let after = fs::metadata(&file).unwrap();
            assert_eq!((after.uid(), after.gid()), (own.uid(), own.gid()));
            assert_eq!(after.mode() & 0o7777, 0o660);
        }
    }

    #[test]
    fn only_ten_232_is_the_kvm_device() {
        assert!(is_kvm(0x0ae8));
        // Another minor, another major, and each number's high bits.
        for other in [0x0ae9, 0x0be8, 0x0010_0ae8, (1 << 44) | 0x0ae8, 0] {
            assert!(!is_kvm(other), "{other:#x}");
        }
    }
}
