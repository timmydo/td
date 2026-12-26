//! A physical USB FIDO attachment, shared by td-seatd and td-jail.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::{fchown, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::hid_descriptor::{descriptor, key_mode, BROWSER_KEY_GROUP, MAX_DESCRIPTOR};

type Attachment = (File, File, PathBuf);

fn text<'a>(storage: &'a mut [u8], args: std::fmt::Arguments<'_>) -> io::Result<&'a str> {
    crate::allocation::format_into(storage, args).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn hidraw_node(storage: &mut [u8; 14], index: u8) -> io::Result<(&str, &str)> {
    let path = text(storage, format_args!("/dev/hidraw{index}"))?;
    let name = path
        .strip_prefix("/dev/")
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok((path, name))
}

fn sysfs_device(storage: &mut [u8; 64], major: u64, minor: u64) -> io::Result<&str> {
    text(storage, format_args!("/sys/dev/char/{major}:{minor}"))
}

fn report_descriptor<'a>(storage: &'a mut [u8; 96], device: &str) -> io::Result<&'a str> {
    text(storage, format_args!("{device}/device/report_descriptor"))
}

/// Owned by root and either untouched or already a browser's.
pub(crate) fn root_owned(node: &Metadata) -> bool {
    node.uid() == 0 && key_mode(node.gid(), node.mode())
}

/// Opens the node at `index` when it is a FIDO device whose metadata
/// `admitted` accepts. It uses /dev and /sys only, so a caller whose root
/// holds nothing else can ask.
pub(crate) fn open(
    index: u8,
    admitted: impl Fn(&Metadata) -> bool,
) -> io::Result<Option<Attachment>> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut node_storage = [0; 14];
    let (path, name) = hidraw_node(&mut node_storage, index)?;
    let Ok(expected) = fs::symlink_metadata(path) else {
        return Ok(None);
    };
    let (major, minor) = crate::device::device_numbers(expected.rdev());
    if !expected.file_type().is_char_device()
        || expected.nlink() != 1
        || minor != u64::from(index)
        || !admitted(&expected)
    {
        return Ok(None);
    }

    let mut char_storage = [0; 64]; // Two decimal u64s and the sysfs prefix.
    let char_path = sysfs_device(&mut char_storage, major, minor)?;
    let Ok(syspath) = fs::canonicalize(char_path) else {
        return Ok(None);
    };
    if !physical_leaf(&syspath, name) {
        return Ok(None);
    }
    let Ok(sysfs) = File::open(&syspath) else {
        return Ok(None);
    };
    // Read by number: the last check below refuses a number that has not
    // named the pinned leaf throughout, since a removed leaf never returns.
    let mut descriptor_storage = [0; 96];
    let descriptor_path = report_descriptor(&mut descriptor_storage, char_path)?;
    let Ok(mut raw) = File::open(descriptor_path) else {
        return Ok(None);
    };
    let mut bytes = [0; MAX_DESCRIPTOR + 1];
    let mut used = 0;
    while let Some(space) = bytes.get_mut(used..).filter(|left| !left.is_empty()) {
        match raw.read(space) {
            Ok(0) => break,
            Ok(size) => used += size,
            Err(_) => return Ok(None),
        }
    }
    if !bytes
        .get(..used)
        .is_some_and(|bytes| descriptor(bytes).is_ok())
    {
        return Ok(None);
    }

    // NOFOLLOW | NOCTTY | NONBLOCK. The real open pins the kernel minor
    // against reuse even after unplug, until the instance has ended.
    let Ok(node) = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(0o400000 | 0o400 | 0o4000)
        .open(path)
    else {
        return Ok(None);
    };
    let actual = node.metadata()?;
    let pinned = sysfs.metadata()?;
    if (actual.dev(), actual.ino(), actual.rdev())
        != (expected.dev(), expected.ino(), expected.rdev())
        || actual.nlink() != 1
        || !fs::metadata(char_path)
            .is_ok_and(|now| (now.dev(), now.ino()) == (pinned.dev(), pinned.ino()))
    {
        return Ok(None);
    }
    Ok(Some((node, sysfs, syspath)))
}

/// Gives the browser key group read and write access to the FIDO device at
/// `index`, as root. Any other device keeps its permissions.
pub(crate) fn grant(index: u8) -> io::Result<bool> {
    let Some((node, _, _)) = open(index, root_owned)? else {
        return Ok(false);
    };
    let meta = node.metadata()?;
    if meta.gid() != BROWSER_KEY_GROUP {
        fchown(&node, None, Some(BROWSER_KEY_GROUP))?;
    }
    if meta.mode() & 0o7777 != 0o660 {
        node.set_permissions(Permissions::from_mode(0o660))?;
    }
    // If unplug raced the update, restore the unlinked node's mode.
    if node.metadata()?.nlink() == 0 {
        node.set_permissions(Permissions::from_mode(0o000))?;
        return Ok(false);
    }
    Ok(true)
}

pub(crate) fn physical_leaf(path: &Path, name: &str) -> bool {
    path.starts_with("/sys/devices")
        && !path.starts_with("/sys/devices/virtual")
        && path.file_name() == Some(OsStr::new(name))
        && path.parent().and_then(Path::file_name) == Some(OsStr::new("hidraw"))
        && path
            .ancestors()
            .nth(2)
            .and_then(Path::file_name)
            .is_some_and(|device| device.as_encoded_bytes().starts_with(b"0003:"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_path_buffers_cover_the_type_limits_without_a_reservation() -> io::Result<()> {
        for index in 0..=u8::MAX {
            let mut storage = [0; 14];
            let (path, name) = hidraw_node(&mut storage, index)?;
            assert_eq!(name, format!("hidraw{index}"));
            assert_eq!(path, format!("/dev/hidraw{index}"));
        }
        assert_eq!(
            sysfs_device(&mut [0; 64], u64::MAX, u64::MAX)?,
            "/sys/dev/char/18446744073709551615:18446744073709551615"
        );
        assert_eq!(
            report_descriptor(
                &mut [0; 96],
                "/sys/dev/char/18446744073709551615:18446744073709551615"
            )?,
            "/sys/dev/char/18446744073709551615:18446744073709551615/device/report_descriptor"
        );
        assert!(
            text(&mut [], format_args!("x")).is_err_and(|e| e.kind() == io::ErrorKind::InvalidData)
        );
        // Only exercise the absent-device path, including on hardware-equipped hosts.
        if fs::symlink_metadata("/dev/hidraw255")
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            assert!(open(u8::MAX, root_owned)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn only_the_named_physical_usb_hidraw_leaf_is_eligible() {
        let physical = Path::new("/sys/devices/usb/0003:1234:4321.0001/hidraw/hidraw5");
        assert!(physical_leaf(physical, "hidraw5"));
        assert!(!physical_leaf(physical, "hidraw6"));
        for other in [
            "/sys/devices/virtual/misc/uhid/0003:1234:4321.0001/hidraw/hidraw5",
            "/sys/devices/i2c/0018:1234:4321.0001/hidraw/hidraw5",
            "/sys/devices/usb/0003:1234:4321.0001/input/hidraw5",
            "/sys/class/hidraw/hidraw5",
        ] {
            assert!(!physical_leaf(Path::new(other), "hidraw5"));
        }
    }
}
