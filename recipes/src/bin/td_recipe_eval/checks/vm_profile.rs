//! The qemu machine profile `checks/run.rs` boots interactively.
//!
//! Constants only, no I/O: the machine type, the platform devices, the kernel
//! command line and the blockdev id, kept here so the qemu-boot paths that
//! bind a drive name one id.

use crate::checks::qemu_boot::{QEMU_USER_NETDEV, QEMU_USER_NET_DEVICE, SYSTEM_GUEST_MEMORY_MIB};

/// Machine type. First on the command line, ahead of the accelerator.
pub(crate) const MACHINE: &[&str] = &["-M", "pc"];

/// The rest of the machine, in `run.rs`'s order: guest RAM, no reboot (a guest
/// reset exits qemu), no host config file, user-mode networking, virtio
/// graphics, a silent audio device, and an ABSOLUTE pointer — a relative PS/2
/// mouse accumulates deltas and leaves the right and bottom screen edges
/// unreachable.
pub(crate) fn platform() -> Vec<&'static str> {
    vec![
        "-m",
        SYSTEM_GUEST_MEMORY_MIB,
        "-no-reboot",
        "-no-user-config",
        "-vga",
        "none",
        "-netdev",
        QEMU_USER_NETDEV,
        "-device",
        QEMU_USER_NET_DEVICE,
        "-device",
        "virtio-vga",
        "-audiodev",
        "none,id=audio0",
        "-device",
        "intel-hda",
        "-device",
        "hda-output,audiodev=audio0",
        "-device",
        "virtio-tablet-pci",
    ]
}

/// Kernel command line. It adds no `panic=`; the kernel's built-in `panic=-1`
/// still reboots on a panic. No autotest token, so the greeter is an ordinary
/// interactive shell.
pub(crate) const APPEND: &str = "console=ttyS0 rdinit=/init";

/// The blockdev id tying `-drive` to `-device`.
///
/// Written in two places — `DISK_DEVICE` below and `qemu_boot::drive_arg` — and
/// a mismatch is NOT a compile error: qemu fails at startup with
/// `Property 'virtio-blk-pci.drive' can't find value '...'`. The test below
/// pins every site to this constant.
pub(crate) const DRIVE_ID: &str = "disk0";

/// The blk device that binds the volume `-drive` declares.
pub(crate) const DISK_DEVICE: &str = "virtio-blk-pci,drive=disk0";

#[cfg(test)]
mod tests {
    use super::*;

    /// The blockdev id is written in more than one file and a mismatch is a
    /// startup failure, not a compile error. These pin every site to
    /// `DRIVE_ID` so a rename cannot pass: the `-device` that binds it and the
    /// Rust runner's own `drive_arg`.
    #[test]
    fn every_site_that_names_the_blockdev_uses_one_id() {
        assert_eq!(DISK_DEVICE, format!("virtio-blk-pci,drive={DRIVE_ID}"));

        let rust_drive =
            crate::checks::qemu_boot::drive_arg(std::path::Path::new("volume.btrfs"), false);
        assert!(
            rust_drive
                .to_string_lossy()
                .contains(&format!("id={DRIVE_ID},")),
            "drive_arg does not declare {DRIVE_ID}"
        );

        // Every `-device` that binds a drive comes from DISK_DEVICE.
        let sources = [
            include_str!("qemu_boot.rs"),
            include_str!("run.rs"),
            include_str!("vm_profile.rs"),
        ];
        // Derived from the constant rather than written out, so this test's
        // own source does not contain the string it is searching for.
        let needle = DISK_DEVICE.trim_end_matches(DRIVE_ID);
        assert!(needle.ends_with('='));
        for source in sources {
            for (number, line) in source.lines().enumerate() {
                // The definition and the lines that derive from it name
                // DISK_DEVICE or DRIVE_ID; a hardcoded further site names
                // neither, which is exactly the one this is looking for.
                let is_literal = line.contains(needle)
                    && !line.contains("DISK_DEVICE")
                    && !line.contains("DRIVE_ID");
                assert!(
                    !is_literal,
                    "line {} spells the blk device out instead of using DISK_DEVICE: {}",
                    number + 1,
                    line.trim()
                );
            }
        }
    }
}
