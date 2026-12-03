//! Boot the installer fixture through pinned OVMF on KVM.
use super::super::native_console::{boot_to_marker, error, AfterMarker};
use super::*;

pub(super) fn boot(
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
        return Err(error("native-install", "expected firmware boot"));
    };
    let disk = plan.disk.ok_or("missing installer boot medium")?;
    let mut command = Command::new(vmm);
    command
        .arg("--ovmf")
        .arg(code)
        .arg(vars)
        .args(["--memory-mib", plan.mem]);
    let sector_size = match (attachment, installation_target) {
        (FirmwareAttachment::Optical | FirmwareAttachment::NativeRawSource, Some(target)) => {
            if !disk.read_only {
                return Err(error("native-install", "expected read-only source media"));
            }
            let medium = if matches!(attachment, FirmwareAttachment::Optical) {
                "--cdrom-ro"
            } else {
                "--install-source-ro"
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
            target.sector_size
        }
        (FirmwareAttachment::InstalledFixture, None) => {
            command.arg("--install-target").arg(disk.path);
            disk.sector_size
        }
        (FirmwareAttachment::InstalledFixtureReordered, Some(decoy)) => {
            if disk.sector_size.bytes() != decoy.sector_size.bytes() {
                return Err(error(
                    "native-install",
                    "reordered disks need matching geometry",
                ));
            }
            command
                .arg("--disk-ro")
                .arg(&decoy.path)
                .arg("--install-target")
                .arg(disk.path);
            disk.sector_size
        }
        _ => return Err(error("native-install", "unsupported disk arrangement")),
    };
    if matches!(sector_size, SectorSize::Bytes4096) {
        command.args(["--install-sector-size", "4096"]);
    }
    let _endpoints = if keyboard_console {
        let root = release_delivery::fixture_temp::TempDir::new("td-install-console")
            .map_err(|e| error("create installer endpoints", e))?;
        command
            .arg("--screen")
            .arg(native_server::child(root.path(), "screen")?)
            .arg("--keyboard")
            .arg(native_server::child(root.path(), "keyboard")?);
        Some(root)
    } else {
        None
    };
    boot_to_marker(
        command,
        plan.target_marker,
        timeout,
        AfterMarker::RequirePowerCut,
    )
}

pub(super) fn boot_writable_source(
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
        command,
        protocol::MEDIA_RELEASED_MARKER,
        timeout,
        AfterMarker::RequirePowerCut,
    )
}
