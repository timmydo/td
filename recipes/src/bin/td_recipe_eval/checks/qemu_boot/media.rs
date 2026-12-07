//! Cold OVMF boots of the same hybrid image through optical and disk discovery.
use super::*;
pub(super) use crate::iso_image::{write_image, write_image_with_payloads};
use std::os::unix::fs::FileExt;

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let scratch =
        release_delivery::fixture_temp::TempDir::new_in(runner.scratch_dir(), "hybrid-media")
            .map_err(|e| native_console::error(runner.admission, "create media fixture", e))?;
    let (code, vars) = native_server::firmware(runner, scratch.path())?;
    let (kernel, initramfs) = build_kernel(runner)?;
    let disk = native_server::child(runner.admission, scratch.path(), "boot.iso")?;
    write_image(&disk, &kernel, &initramfs)?;
    let boot = |name: &str, attachment: &str, image: &Path| {
        println!(
            "   [native-boot-media] cold {name} boot of {}",
            image.display()
        );
        let mut command = Command::new(vmm);
        command
            .arg("--ovmf")
            .arg(&code)
            .arg(&vars)
            .args(["--memory-mib", "512", attachment])
            .arg(image);
        native_console::boot_to_marker(
            runner.admission,
            command,
            MARKER,
            boot_timeout(),
            native_console::AfterMarker::AllowReset,
        )
        .map_err(|e| native_console::context(runner.admission, name, e))?;
        Ok::<(), String>(())
    };
    boot("optical", "--cdrom-ro", &disk)?;
    boot("disk", "--disk-ro", &disk)?;

    // OVMF can discover El Torito even through a raw disk. Isolate each
    // path on private media while keeping the shared ESP at the same offset.
    let optical = native_server::child(runner.admission, scratch.path(), "optical-only.iso")?;
    isolate_discovery(&disk, &optical)
        .map_err(|e| native_console::error(runner.admission, "isolate hybrid boot paths", e))?;
    boot("El Torito only", "--cdrom-ro", &optical)?;
    boot("GPT only", "--disk-ro", &disk)?;
    println!("PASS: the hybrid ISO reached {MARKER} as optical and raw disk media, and through El Torito and GPT independently");
    Ok(())
}

fn isolate_discovery(disk: &Path, optical: &Path) -> std::io::Result<()> {
    let size = fs::copy(disk, optical)?;
    let last_sector = size
        .checked_sub(512)
        .ok_or(std::io::ErrorKind::UnexpectedEof)?;
    let file = OpenOptions::new().write(true).open(optical)?;
    file.write_all_at(&[0; 1024], 0)?;
    file.write_all_at(&[0; 512], last_sector)?;
    // The primary ISO descriptor, boot record, terminator and catalog
    // occupy blocks 16 through 19 of td's hybrid format.
    let file = OpenOptions::new().write(true).open(disk)?;
    file.write_all_at(&[0; 4 * 2048], 16 * td_engine::iso9660::BLOCK)
}

pub(super) fn optical_drive_arg(path: &Path) -> OsString {
    let mut arg = OsString::from("format=raw,media=cdrom,readonly=on,file=");
    let mut escaped = Vec::new();
    for &byte in path.as_os_str().as_bytes() {
        if byte == b',' {
            escaped.push(b',');
        }
        escaped.push(byte);
    }
    arg.push(OsString::from_vec(escaped));
    arg
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_engine::allocation::Alloc;

    #[test]
    fn optical_paths_preserve_commas_and_non_utf8_bytes() {
        let path = PathBuf::from(OsString::from_vec(b"/a,\xff.iso".to_vec()));
        assert_eq!(
            optical_drive_arg(&path).as_bytes(),
            b"format=raw,media=cdrom,readonly=on,file=/a,,\xff.iso"
        );
    }

    #[test]
    fn writable_media_plans_refuse_before_opening_files_or_spawning_qemu() {
        for attachment in [FirmwareAttachment::Optical, FirmwareAttachment::Usb] {
            let absent = Path::new("/td-media-test-must-not-open");
            let result = boot_source(
                &Alloc::UNLIMITED,
                "/td-media-test-must-not-execute",
                BootSource::Firmware {
                    code: absent,
                    vars: absent,
                    attachment,
                    installation_target: None,
                },
                BootPlan {
                    disk: Some(BootDisk::new(absent, false)),
                    mem: "512",
                    target_marker: MARKER,
                    kill_on_marker: true,
                    extra_append: "",
                    user_net: false,
                    audio: false,
                    physical_input: None,
                    capture_firefox_audio: false,
                    audio_switch: None,
                    tpm_socket: None,
                    side_channel: None,
                    answers: None,
                    cut: false,
                    keep_console: None,
                    screens: None,
                    devices: Devices::ALL,
                    screen: None,
                    shell: None,
                },
                absent,
                Duration::from_secs(1),
            );
            assert!(matches!(result, Err(message) if message ==
                "optical and USB media oracles require read-only disks"));
        }
    }
}
