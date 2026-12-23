//! Boot the installer fixture through pinned OVMF on KVM.
use super::super::native_console::{boot_to_marker, boot_to_marker_kept, error, AfterMarker};
use super::*;
use td_engine::allocation::Alloc;

/// The td-vmm arguments, before the image path, that attach an installer
/// source medium.
fn source_args(attachment: FirmwareAttachment) -> Option<&'static [&'static str]> {
    match attachment {
        FirmwareAttachment::Optical => Some(&["--cdrom-ro"]),
        FirmwareAttachment::SataOptical => Some(&["--cdrom-bus", "ahci", "--cdrom-ro"]),
        FirmwareAttachment::Usb => Some(&["--usb-ro"]),
        FirmwareAttachment::NativeRawSource => Some(&["--install-source-ro"]),
        _ => None,
    }
}

/// A boot's private files: td's own TPM's state (a missing file is a new
/// TPM), and where its private output goes beside the console, the
/// guest's COM2 (`--side-serial`) and a copy of the whole console. Each
/// output path must not exist yet; it is created here, exclusively and
/// private.
#[derive(Clone, Copy, Default)]
pub(in super::super) struct Private<'a> {
    pub(in super::super) tpm: Option<&'a Path>,
    pub(in super::super) side: Option<&'a Path>,
    pub(in super::super) console: Option<&'a Path>,
}

fn create_private(admission: &Alloc, path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            td_engine::allocation::format_in(
                admission,
                format_args!("create private boot output {}: {e}", path.display()),
            )
            .unwrap_or_default()
        })
}

pub(in super::super) fn boot(
    admission: &Alloc,
    vmm: &Path,
    source: BootSource<'_>,
    plan: BootPlan<'_>,
    timeout: Duration,
    console: Devices,
    private: Private<'_>,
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
            | FirmwareAttachment::SataOptical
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
            let Some(medium) = source_args(attachment) else {
                return Err(error(admission, "native-install", "unsupported medium"));
            };
            command
                .args(medium)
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
    // A display and a keyboard are each attached only when asked for:
    // without --screen there is no framebuffer, without --keyboard no
    // i8042 controller answers.
    let _endpoints = if console.display || console.keyboard {
        let root = native_console::Endpoints::new(admission, "td-install-console")?;
        root.grant(admission, &mut command)?;
        if console.display {
            command.args(["--screen", "screen"]);
        }
        if console.keyboard {
            command.args(["--keyboard", "keyboard"]);
        }
        Some(root)
    } else {
        None
    };
    // td's own TPM: a missing state file is a new one.
    if let Some(state) = private.tpm {
        command.arg("--tpm").arg(state);
    }
    if let Some(side) = private.side {
        create_private(admission, side)?;
        command.arg("--side-serial").arg(side);
    }
    // The kept console is td-vmm's raw output, whole: every byte, the
    // ones after the marker included, not the capture's checked text.
    match private.console {
        Some(path) => boot_to_marker_kept(
            admission,
            command,
            plan.target_marker,
            timeout,
            AfterMarker::RequirePowerCut,
            &mut create_private(admission, path)?,
        ),
        None => boot_to_marker(
            admission,
            command,
            plan.target_marker,
            timeout,
            AfterMarker::RequirePowerCut,
        ),
    }
}

const WRITABLE_MACHINE: &[&str] = &[
    "--acpi",
    "--memory-mib",
    SYSTEM_GUEST_MEMORY_MIB,
    "--disk-rw",
];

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
        .args(WRITABLE_MACHINE)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_writable_source_boots_with_acpi() {
        assert!(WRITABLE_MACHINE.contains(&"--acpi"));
    }

    #[test]
    fn each_source_medium_has_its_td_vmm_attachment() {
        let args = |attachment| source_args(attachment).map(<[&str]>::to_vec);
        assert_eq!(args(FirmwareAttachment::Optical), Some(vec!["--cdrom-ro"]));
        assert_eq!(
            args(FirmwareAttachment::SataOptical),
            Some(vec!["--cdrom-bus", "ahci", "--cdrom-ro"])
        );
        assert_eq!(args(FirmwareAttachment::Usb), Some(vec!["--usb-ro"]));
        assert_eq!(
            args(FirmwareAttachment::NativeRawSource),
            Some(vec!["--install-source-ro"])
        );
        assert_eq!(args(FirmwareAttachment::InstalledFixture), None);
    }
}
