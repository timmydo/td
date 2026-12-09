//! Boot the installer fixture through pinned OVMF on KVM.
use super::super::native_console::{boot_to_marker, error, AfterMarker};
use super::*;
use td_engine::allocation::Alloc;

pub(super) fn boot(
    admission: &Alloc,
    vmm: &Path,
    source: BootSource<'_>,
    plan: BootPlan<'_>,
    timeout: Duration,
    keyboard_console: bool,
) -> Result<BootResult, String> {
    let BootSource::Firmware {
        code,
        vars,
        attachment,
        installation_target,
    } = source
    else {
        return Err(error(admission, "native-install", "expected firmware boot"));
    };
    let disk = plan.disk.ok_or("missing installer boot medium")?;
    let mut command = Command::new(vmm);
    command
        .arg("--ovmf")
        .arg(code)
        .arg(vars)
        .args(["--memory-mib", plan.mem]);
    let (sector_size, bus) = match (attachment, installation_target) {
        (
            FirmwareAttachment::Optical
            | FirmwareAttachment::NativeRawSource
            | FirmwareAttachment::Usb,
            Some(target),
        ) => {
            if !disk.read_only {
                return Err(error(
                    admission,
                    "native-install",
                    "expected read-only source media",
                ));
            }
            let medium = match attachment {
                FirmwareAttachment::Optical => "--cdrom-ro",
                FirmwareAttachment::Usb => "--usb-ro",
                FirmwareAttachment::NativeRawSource => "--install-source-ro",
                _ => return Err(error(admission, "native-install", "unsupported medium")),
            };
            command
                .arg(medium)
                .arg(disk.path)
                .arg(if target.read_only {
                    "--install-target-ro"
                } else {
                    "--install-target"
                })
                .arg(&target.path);
            (target.sector_size, target.bus)
        }
        (FirmwareAttachment::InstalledFixture, None) => {
            command.arg("--install-target").arg(disk.path);
            (disk.sector_size, disk.bus)
        }
        (FirmwareAttachment::InstalledFixtureReordered, Some(decoy)) => {
            if disk.sector_size.bytes() != decoy.sector_size.bytes()
                || disk.bus.label() != decoy.bus.label()
            {
                return Err(error(
                    admission,
                    "native-install",
                    "reordered disks need matching geometry and bus",
                ));
            }
            command
                .arg("--disk-ro")
                .arg(&decoy.path)
                .arg("--install-target")
                .arg(disk.path);
            (disk.sector_size, disk.bus)
        }
        _ => {
            return Err(error(
                admission,
                "native-install",
                "unsupported disk arrangement",
            ))
        }
    };
    if matches!(sector_size, SectorSize::Bytes4096) {
        command.args(["--install-sector-size", "4096"]);
    }
    match bus {
        DiskBus::Virtio => (),
        DiskBus::Nvme => {
            command.args(["--install-bus", "nvme"]);
        }
        DiskBus::Ahci if matches!(sector_size, SectorSize::Bytes4096) => {
            return Err(error(
                admission,
                "native-install",
                "AHCI targets have 512-byte sectors",
            ))
        }
        DiskBus::Ahci => {
            command.args(["--install-bus", "ahci"]);
        }
    }
    let _endpoints = if keyboard_console {
        let root = native_console::Endpoints::new(admission, "td-install-console")?;
        root.grant(admission, &mut command)?;
        command.args(["--screen", "screen", "--keyboard", "keyboard"]);
        Some(root)
    } else {
        None
    };
    boot_to_marker(
        admission,
        command,
        plan.target_marker,
        timeout,
        AfterMarker::RequirePowerCut,
    )
}

pub(super) fn boot_writable_source(
    admission: &Alloc,
    vmm: &Path,
    kernel: &Path,
    initramfs: &Path,
    source: &Path,
    target: &TargetDisk,
    timeout: Duration,
) -> Result<BootResult, String> {
    validate_writable_fixture_image(source)?;
    let mut command = Command::new(vmm);
    command
        .arg(kernel)
        .arg(initramfs)
        .arg(kernel_append(""))
        .args(["--memory-mib", SYSTEM_GUEST_MEMORY_MIB, "--disk-rw"])
        .arg(source)
        .arg("--install-target")
        .arg(&target.path);
    boot_to_marker(
        admission,
        command,
        protocol::MEDIA_RELEASED_MARKER,
        timeout,
        AfterMarker::RequirePowerCut,
    )
}
