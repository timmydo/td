//! Boot the installer fixture through pinned OVMF on KVM.
use super::*;
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use td_engine::allocation;

fn error(context: &str, cause: impl std::fmt::Display) -> String {
    allocation::format(format_args!("{context}: {cause}")).unwrap_or_default()
}

pub(super) fn boot(
    vmm: &Path,
    source: BootSource<'_>,
    plan: BootPlan<'_>,
    timeout: Duration,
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
        (FirmwareAttachment::Optical, Some(target)) => {
            command
                .arg("--cdrom-ro")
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
    let (mut serial, output) = UnixStream::pair().map_err(|e| error("installer serial", e))?;
    let start = Instant::now();
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(output)))
        .spawn()
        .map_err(|e| error("start td-vmm", e))?;
    drop(command);
    let mut guest = native_server::Guest(child);
    let mut bytes = Vec::new();
    let marker = plan.target_marker;
    if let Err(reason) = capture(&mut serial, &mut bytes, marker, start, timeout) {
        let tail = bytes
            .get(bytes.len().saturating_sub(6000)..)
            .unwrap_or_default();
        let mut report = reason;
        allocation::push_str(&mut report, "\n").map_err(|_| String::new())?;
        for chunk in tail.utf8_chunks() {
            allocation::push_str(&mut report, chunk.valid()).map_err(|_| String::new())?;
        }
        return Err(report);
    }
    guest
        .stop()
        .map_err(|e| error("cut power at installer marker", e))?;
    let mut evidence = ConsoleEvidence::default();
    latch_console_evidence_from(&mut evidence, &bytes, marker.as_bytes(), true);
    let console = String::from_utf8(bytes).map_err(|e| error("invalid installer console", e))?;
    Ok(BootResult {
        evidence,
        exited_clean: false,
        marker_killed: true,
        reason: String::new(),
        console,
        elapsed: start.elapsed(),
        firefox_audio: FirefoxAudioCapture::NotRequested,
    })
}

// Scan each complete line once, retaining the framed inventory and journal
// for the same validators used by the other installer machines.
fn capture(
    serial: &mut UnixStream,
    bytes: &mut Vec<u8>,
    marker: &str,
    start: Instant,
    timeout: Duration,
) -> Result<(), String> {
    let mut chunk = [0; 8192];
    let mut line_start = 0;
    loop {
        let remaining = timeout
            .checked_sub(start.elapsed())
            .filter(|d| !d.is_zero())
            .ok_or("guest timed out")?;
        serial
            .set_read_timeout(Some(remaining))
            .map_err(|e| error("serial timeout", e))?;
        let n = match serial.read(&mut chunk) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => other.map_err(|e| error("read serial", e))?,
        };
        if n == 0 {
            return Err(error("guest closed serial before", marker));
        }
        if bytes.len() + n > 1024 * 1024 {
            return Err(error("serial limit exceeded waiting for", marker));
        }
        let old = bytes.len();
        allocation::extend_from_slice(bytes, chunk.get(..n).ok_or("invalid serial read")?)
            .map_err(|_| String::new())?;
        let window = bytes
            .get(old.saturating_sub(KERNEL_PANIC.len() - 1)..)
            .ok_or("invalid serial offset")?;
        if contains(window, KERNEL_PANIC) {
            return Err(error("kernel panic waiting for", marker));
        }
        for i in old..bytes.len() {
            if bytes.get(i) == Some(&b'\n') {
                let line = bytes
                    .get(line_start..i)
                    .and_then(|b| std::str::from_utf8(b).ok());
                line_start = i + 1;
                let reached = if marker == protocol::INTERRUPTED_MARKER {
                    line.and_then(interrupted_lengths).is_some()
                } else {
                    line.is_some_and(|line| reports_marker(line, marker))
                };
                if reached {
                    return Ok(());
                }
                if line.is_some_and(|line| reports_marker(line, protocol::REFUSAL_COMPLETE_MARKER))
                {
                    return Err(error("installer refused while waiting for", marker));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installer_requires_a_complete_marker_and_refuses_a_panicking_guest() -> std::io::Result<()> {
        let interrupted = protocol::INTERRUPTED_MARKER;
        for (marker, input, expected) in [
            ("DONE", "noise\nDONE-WRONG\nDONE", false),
            ("DONE", "noise\nDONE\r\n", true),
            ("DONE", "Kernel panic - not syncing\nDONE\n", false),
            (
                interrupted,
                "TD-INSTALL-PUBLICATION-INTERRUPTED 4 10\r\n",
                true,
            ),
            (
                interrupted,
                "TD-INSTALL-PUBLICATION-INTERRUPTED 4 10",
                false,
            ),
            (interrupted, "TD-INSTALL-PUBLICATION-INTERRUPTED\n", false),
            (
                interrupted,
                "TD-INSTALL-PUBLICATION-INTERRUPTED 4 10 extra\n",
                false,
            ),
        ] {
            let (mut reader, mut writer) = UnixStream::pair()?;
            writer.write_all(input.as_bytes())?;
            drop(writer);
            assert_eq!(
                capture(
                    &mut reader,
                    &mut Vec::new(),
                    marker,
                    Instant::now(),
                    Duration::from_secs(2)
                )
                .is_ok(),
                expected
            );
        }
        Ok(())
    }
}
