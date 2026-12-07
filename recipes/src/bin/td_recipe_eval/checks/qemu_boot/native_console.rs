//! Bounded serial capture for native boots that cut power at a complete marker.
use super::install::{interrupted_lengths, protocol};
use super::*;
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use td_engine::allocation;

pub(super) fn error(context: &str, cause: impl std::fmt::Display) -> String {
    allocation::format(format_args!("{context}: {cause}")).unwrap_or_default()
}

/// Keep the exact directory alive on both sides. Client lookups use our
/// open descriptor even if an ancestor gets renamed after the guest starts.
pub(super) struct Endpoints {
    owner: super::release_delivery::fixture_temp::TempDir,
    directory: File,
}

pub(super) const FD_PATH_BYTES: usize = b"/proc/self/fd/".len() + 10;

pub(super) fn fd_path<'a>(file: &'a File, storage: &'a mut [u8]) -> Result<&'a Path, String> {
    use std::os::fd::AsRawFd;
    allocation::format_into(storage, format_args!("/proc/self/fd/{}", file.as_raw_fd()))
        .map(Path::new)
        .map_err(|_| String::new())
}

impl Endpoints {
    pub(super) fn new(tag: &str) -> Result<Self, String> {
        use std::os::unix::fs::OpenOptionsExt;
        let owner = super::release_delivery::fixture_temp::TempDir::new(tag)
            .map_err(|e| error("create endpoint directory", e))?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(0x10000 | 0x20000)
            .open(owner.path())
            .map_err(|e| error("open endpoint directory", e))?;
        Ok(Self { owner, directory })
    }
    pub(super) fn files(&self) -> &Path {
        self.owner.path()
    }
    pub(super) fn sockets<'a>(&'a self, storage: &'a mut [u8]) -> Result<&'a Path, String> {
        fd_path(&self.directory, storage)
    }
    pub(super) fn grant(&self, command: &mut Command) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        let info = self
            .directory
            .metadata()
            .map_err(|e| error("stat endpoint directory", e))?;
        let mut dev = [0; 20];
        let mut ino = [0; 20];
        let device = allocation::format_into(&mut dev, format_args!("{}", info.dev()))
            .map_err(|_| String::new())?;
        let inode = allocation::format_into(&mut ino, format_args!("{}", info.ino()))
            .map_err(|_| String::new())?;
        command
            .arg("--endpoint-dir")
            .arg(self.files())
            .arg(device)
            .arg(inode);
        Ok(())
    }
}

pub(super) enum AfterMarker {
    RequirePowerCut,
    AllowReset,
}

pub(super) fn boot_to_marker(
    command: Command,
    marker: &str,
    timeout: Duration,
    end: AfterMarker,
) -> Result<BootResult, String> {
    boot_to_marker_then(command, marker, timeout, end, |_| Ok(()))
}

pub(super) fn boot_to_marker_then(
    mut command: Command,
    marker: &str,
    timeout: Duration,
    end: AfterMarker,
    inspect: impl FnOnce(Instant) -> Result<(), String>,
) -> Result<BootResult, String> {
    let (mut serial, output) = UnixStream::pair().map_err(|e| error("guest serial", e))?;
    let start = Instant::now();
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(output)))
        .spawn()
        .map_err(|e| error("start td-vmm", e))?;
    drop(command);
    let mut guest = native_server::Guest(child);
    let mut bytes = Vec::new();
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
    inspect(
        start
            .checked_add(timeout)
            .ok_or("native boot deadline overflow")?,
    )?;
    let reset = match end {
        AfterMarker::RequirePowerCut => guest.stop().map(|()| false),
        AfterMarker::AllowReset => guest.stop_or_reset(),
    }
    .map_err(|e| error("reap guest at marker", e))?;
    let mut evidence = ConsoleEvidence::default();
    latch_console_evidence_from(&mut evidence, &bytes, marker.as_bytes(), true);
    let console = String::from_utf8(bytes).map_err(|e| error("invalid guest console", e))?;
    Ok(BootResult {
        evidence,
        exited_clean: reset,
        marker_killed: !reset,
        reason: String::new(),
        console,
        elapsed: start.elapsed(),
        firefox_audio: FirefoxAudioCapture::NotRequested,
    })
}

/// Read one complete 1280×800 scanout and require EOF under one deadline.
pub(super) fn screen(path: &Path, end: Instant) -> Result<Vec<u8>, String> {
    let time_left = || {
        end.checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| error("native display", "deadline reached"))
    };
    let mut socket =
        UnixStream::connect(path).map_err(|e| error("connect to native display", e))?;
    const FRAME: usize = b"P6\n1280 800\n255\n".len() + 1280 * 800 * 3;
    let mut bytes = td_engine::allocation::filled(FRAME, 0).map_err(|_| String::new())?;
    let mut tail = bytes.as_mut_slice();
    while !tail.is_empty() {
        socket
            .set_read_timeout(Some(time_left()?))
            .map_err(|e| error("set display timeout", e))?;
        let n = socket.read(tail).map_err(|e| error("read display", e))?;
        if n == 0 {
            return Err(error("native display", "incomplete PPM"));
        }
        tail = tail
            .get_mut(n..)
            .ok_or_else(|| error("native display", "invalid read"))?;
    }
    socket
        .set_read_timeout(Some(time_left()?))
        .map_err(|e| error("set display timeout", e))?;
    match socket.read(&mut [0]) {
        Ok(0) => (),
        Ok(_) => return Err(error("native display", "oversized PPM")),
        Err(e) => return Err(error("finish display capture", e)),
    }
    if !bytes.starts_with(b"P6\n1280 800\n255\n") {
        return Err(error("native display", "unexpected PPM header"));
    }
    Ok(bytes)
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
    #[allow(clippy::unwrap_used, clippy::indexing_slicing)]
    fn endpoint_grant_names_the_pinned_directory_without_reservations() {
        use std::os::unix::fs::MetadataExt;
        allocation::with_reservation_limit(0, || {
            let endpoints = Endpoints::new("td-endpoint-grant").unwrap();
            let mut storage = [0; FD_PATH_BYTES];
            let path = endpoints.sockets(&mut storage).unwrap();
            let info = std::fs::metadata(path).unwrap();
            let len = path.as_os_str().len();
            assert!(endpoints
                .sockets(&mut storage[..len - 1])
                .unwrap_err()
                .is_empty());
            assert!(endpoints.sockets(&mut storage[..len]).is_ok());
            let mut command = Command::new("td-vmm");
            endpoints.grant(&mut command).unwrap();
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(
                args,
                [
                    std::ffi::OsStr::new("--endpoint-dir"),
                    endpoints.files().as_os_str(),
                    std::ffi::OsStr::new(&info.dev().to_string()),
                    std::ffi::OsStr::new(&info.ino().to_string())
                ]
            );
        });
    }

    #[test]
    fn a_completed_reset_can_satisfy_media_but_never_an_installer_power_cut() -> std::io::Result<()>
    {
        let exited = |arg: &str| -> std::io::Result<native_server::Guest> {
            let mut child = Command::new(env::current_exe()?)
                .arg(arg)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            child.wait()?;
            Ok(native_server::Guest(child))
        };
        assert!(exited("--list")?.stop_or_reset()?);
        assert!(exited("--list")?.stop().is_err());
        assert!(exited("--invalid-test-option")?.stop_or_reset().is_err());
        Ok(())
    }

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
