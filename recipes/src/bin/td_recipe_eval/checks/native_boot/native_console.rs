//! Bounded serial capture for native boots that cut power at a complete marker.
use super::install::{interrupted_lengths, protocol};
use super::*;
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use td_engine::allocation;
use td_engine::allocation::Alloc;
const SERIAL_BYTES: usize = 1024 * 1024;
const FRAME_BYTES: usize = b"P6\n1280 800\n255\n".len() + 1280 * 800 * 3;

pub(super) fn error(
    admission: &allocation::Alloc,
    context: &str,
    cause: impl std::fmt::Display,
) -> String {
    allocation::format_in(admission, format_args!("{context}: {cause}")).unwrap_or_default()
}

pub(super) fn append_console(
    admission: &allocation::Alloc,
    text: &mut String,
    prefix: &str,
    bytes: &[u8],
    invalid: &str,
) -> Result<(), String> {
    let len = bytes
        .utf8_chunks()
        .try_fold(prefix.len(), |len, chunk| {
            len.checked_add(chunk.valid().len())?
                .checked_add(if chunk.invalid().is_empty() {
                    0
                } else {
                    invalid.len()
                })
        })
        .ok_or_else(String::new)?;
    allocation::reserve_string_in(admission, text, len).map_err(|_| String::new())?;
    let mut append =
        |s: &str| allocation::push_str_in(admission, text, s).map_err(|_| String::new());
    append(prefix)?;
    for chunk in bytes.utf8_chunks() {
        append(chunk.valid())?;
        if !chunk.invalid().is_empty() {
            append(invalid)?;
        }
    }
    Ok(())
}

pub(super) fn context(admission: &Alloc, context: &str, reason: String) -> String {
    if reason.is_empty() {
        return reason;
    }
    allocation::format_in(admission, format_args!("{context}: {reason}")).unwrap_or(reason)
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
    pub(super) fn new(admission: &Alloc, tag: &str) -> Result<Self, String> {
        use std::os::unix::fs::OpenOptionsExt;
        let owner = super::release_delivery::fixture_temp::TempDir::new(tag)
            .map_err(|e| error(admission, "create endpoint directory", e))?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(0x10000 | 0x20000)
            .open(owner.path())
            .map_err(|e| error(admission, "open endpoint directory", e))?;
        Ok(Self { owner, directory })
    }
    pub(super) fn files(&self) -> &Path {
        self.owner.path()
    }
    pub(super) fn sockets<'a>(&'a self, storage: &'a mut [u8]) -> Result<&'a Path, String> {
        fd_path(&self.directory, storage)
    }
    pub(super) fn grant(&self, admission: &Alloc, command: &mut Command) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        let info = self
            .directory
            .metadata()
            .map_err(|e| error(admission, "stat endpoint directory", e))?;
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
    admission: &Alloc,
    command: Command,
    marker: &str,
    timeout: Duration,
    end: AfterMarker,
) -> Result<BootResult, String> {
    boot_to_marker_then(admission, command, marker, timeout, end, |_| Ok(()))
}

pub(super) fn boot_to_marker_then(
    admission: &Alloc,
    command: Command,
    marker: &str,
    timeout: Duration,
    end: AfterMarker,
    inspect: impl FnOnce(Instant) -> Result<(), String>,
) -> Result<BootResult, String> {
    let mut inspect = Some(inspect);
    boot_through_markers(
        admission,
        command,
        &[marker],
        timeout,
        end,
        |_, deadline| inspect.take().map_or(Ok(()), |inspect| inspect(deadline)),
    )
}

/// Boots to each marker in turn on one console, calling `after` with the
/// marker's index and the boot's deadline once it appears, then reaps the
/// guest as `end` says. The evidence latches at the last marker.
pub(super) fn boot_through_markers(
    admission: &Alloc,
    command: Command,
    markers: &[&str],
    timeout: Duration,
    end: AfterMarker,
    after: impl FnMut(usize, Instant) -> Result<(), String>,
) -> Result<BootResult, String> {
    boot_through_markers_kept(admission, command, markers, timeout, end, after, None)
}

/// `boot_to_marker`, with td-vmm's whole raw console also written to
/// `keep` once the guest is reaped: every byte the capture read, then
/// what td-vmm wrote after the marker until its output closed.
pub(super) fn boot_to_marker_kept(
    admission: &Alloc,
    command: Command,
    marker: &str,
    timeout: Duration,
    end: AfterMarker,
    keep: &mut File,
) -> Result<BootResult, String> {
    boot_through_markers_kept(
        admission,
        command,
        &[marker],
        timeout,
        end,
        |_, _| Ok(()),
        Some(keep),
    )
}

/// Writes td-vmm's raw console to `keep`: `read`, then the rest of
/// `serial` until td-vmm, reaped, closes it.
fn keep_raw(
    admission: &Alloc,
    serial: &mut UnixStream,
    read: &[u8],
    keep: &mut File,
) -> Result<(), String> {
    keep.write_all(read)
        .map_err(|e| error(admission, "keep native console", e))?;
    serial
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| error(admission, "serial timeout", e))?;
    let mut chunk = [0; 8192];
    let mut rest = 0usize;
    loop {
        let n = match serial.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(error(admission, "drain native console", e)),
        };
        rest = rest.saturating_add(n);
        if rest > SERIAL_BYTES {
            return Err(error(admission, "native console after the marker", rest));
        }
        keep.write_all(chunk.get(..n).unwrap_or_default())
            .map_err(|e| error(admission, "keep native console", e))?;
    }
}

#[allow(clippy::too_many_arguments)]
fn boot_through_markers_kept(
    admission: &Alloc,
    mut command: Command,
    markers: &[&str],
    timeout: Duration,
    end: AfterMarker,
    mut after: impl FnMut(usize, Instant) -> Result<(), String>,
    keep: Option<&mut File>,
) -> Result<BootResult, String> {
    let last = *markers.last().ok_or("a native boot needs a marker")?;
    let mut bytes =
        allocation::with_capacity_in(admission, SERIAL_BYTES).map_err(|_| String::new())?;
    let (mut serial, output) =
        UnixStream::pair().map_err(|e| error(admission, "guest serial", e))?;
    let start = Instant::now();
    let deadline = start
        .checked_add(timeout)
        .ok_or("native boot deadline overflow")?;
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(output)))
        .spawn()
        .map_err(|e| error(admission, "start td-vmm", e))?;
    drop(command);
    let mut guest = native_server::Guest(child);
    let mut cursor = 0;
    for (index, marker) in markers.iter().enumerate() {
        let result = capture(
            admission,
            &mut serial,
            &mut bytes,
            SERIAL_BYTES,
            marker,
            start,
            timeout,
            &mut cursor,
        );
        if let Err(reason) = result {
            if reason.is_empty() {
                return Err(reason);
            }
            let tail = bytes
                .get(bytes.len().saturating_sub(6000)..)
                .unwrap_or_default();
            let mut report = reason;
            let _ = append_console(admission, &mut report, "\n", tail, "");
            return Err(report);
        }
        after(index, deadline)?;
    }
    let marker = last;
    let reset = match end {
        AfterMarker::RequirePowerCut => guest.stop().map(|()| false),
        AfterMarker::AllowReset => guest.stop_or_reset(),
    }
    .map_err(|e| error(admission, "reap guest at marker", e))?;
    if let Some(keep) = keep {
        keep_raw(admission, &mut serial, &bytes, keep)?;
    }
    let mut evidence = ConsoleEvidence::default();
    latch_console_evidence_from(&mut evidence, &bytes, marker.as_bytes(), true);
    let console =
        String::from_utf8(bytes).map_err(|e| error(admission, "invalid guest console", e))?;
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
pub(super) fn screen(
    admission: &Alloc,
    path: &Path,
    end: Instant,
    bytes: &mut Vec<u8>,
) -> Result<(), String> {
    let bytes = frame_storage(admission, bytes)?;
    read_frame(admission, path, end, bytes)
}

pub(super) fn frame_storage<'a>(
    admission: &Alloc,
    storage: &'a mut Vec<u8>,
) -> Result<&'a mut [u8], String> {
    allocation::resize_in(admission, storage, FRAME_BYTES, 0).map_err(|_| String::new())?;
    Ok(storage.as_mut_slice())
}

pub(super) fn reserve_frame(admission: &Alloc) -> Result<Vec<u8>, String> {
    allocation::with_capacity_in(admission, FRAME_BYTES).map_err(|_| String::new())
}

pub(super) fn read_frame(
    admission: &Alloc,
    path: &Path,
    end: Instant,
    bytes: &mut [u8],
) -> Result<(), String> {
    let time_left = || {
        end.checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| error(admission, "native display", "deadline reached"))
    };
    let mut socket =
        UnixStream::connect(path).map_err(|e| error(admission, "connect to native display", e))?;
    let mut tail = &mut *bytes;
    while !tail.is_empty() {
        socket
            .set_read_timeout(Some(time_left()?))
            .map_err(|e| error(admission, "set display timeout", e))?;
        let n = socket
            .read(tail)
            .map_err(|e| error(admission, "read display", e))?;
        if n == 0 {
            return Err(error(admission, "native display", "incomplete PPM"));
        }
        tail = tail
            .get_mut(n..)
            .ok_or_else(|| error(admission, "native display", "invalid read"))?;
    }
    socket
        .set_read_timeout(Some(time_left()?))
        .map_err(|e| error(admission, "set display timeout", e))?;
    match socket.read(&mut [0]) {
        Ok(0) => (),
        Ok(_) => return Err(error(admission, "native display", "oversized PPM")),
        Err(e) => return Err(error(admission, "finish display capture", e)),
    }
    if !bytes.starts_with(b"P6\n1280 800\n255\n") {
        return Err(error(admission, "native display", "unexpected PPM header"));
    }
    Ok(())
}

// Scan each complete line once, retaining the framed inventory and journal
// for the same validators used by the other installer machines.
fn capture(
    admission: &Alloc,
    serial: &mut UnixStream,
    bytes: &mut Vec<u8>,
    limit: usize,
    marker: &str,
    start: Instant,
    timeout: Duration,
    cursor: &mut usize,
) -> Result<(), String> {
    allocation::reserve_vec_exact(admission, bytes, limit.saturating_sub(bytes.len()))
        .map_err(|_| String::new())?;
    let mut chunk = [0; 8192];
    // Lines a previous marker's read already brought in are scanned first.
    let mut line_start = *cursor;
    let mut unscanned = *cursor < bytes.len();
    loop {
        if std::mem::take(&mut unscanned) {
            if let Some(found) = scan(admission, bytes, *cursor, &mut line_start, marker)? {
                *cursor = found;
                return Ok(());
            }
            continue;
        }
        let old = bytes.len();
        let count = chunk.len().min(limit.saturating_sub(old));
        if count == 0 {
            return Err(error(
                admission,
                "serial limit exceeded waiting for",
                marker,
            ));
        }
        let remaining = timeout
            .checked_sub(start.elapsed())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| error(admission, "guest timed out waiting for", marker))?;
        serial
            .set_read_timeout(Some(remaining))
            .map_err(|e| error(admission, "serial timeout", e))?;
        let n = match serial.read(chunk.get_mut(..count).ok_or_else(String::new)?) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // The receive timeout expired at the boot deadline.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(error(admission, "guest timed out waiting for", marker));
            }
            other => other.map_err(|e| error(admission, "read serial", e))?,
        };
        if n == 0 {
            return Err(error(admission, "guest closed serial before", marker));
        }
        allocation::extend_from_slice_in(admission, bytes, chunk.get(..n).ok_or_else(String::new)?)
            .map_err(|_| String::new())?;
        let window = bytes
            .get(old.saturating_sub(KERNEL_PANIC.len() - 1)..)
            .ok_or_else(String::new)?;
        if contains(window, KERNEL_PANIC) {
            return Err(error(admission, "kernel panic waiting for", marker));
        }
        if let Some(found) = scan(admission, bytes, old, &mut line_start, marker)? {
            *cursor = found;
            return Ok(());
        }
    }
}

/// Scans the complete lines among `bytes[from..]`, returning the offset
/// after the line that reports `marker`.
fn scan(
    admission: &Alloc,
    bytes: &[u8],
    from: usize,
    line_start: &mut usize,
    marker: &str,
) -> Result<Option<usize>, String> {
    for i in from..bytes.len() {
        if bytes.get(i) == Some(&b'\n') {
            let line = bytes
                .get(*line_start..i)
                .and_then(|b| std::str::from_utf8(b).ok());
            *line_start = i + 1;
            let reached = if marker == protocol::INTERRUPTED_MARKER {
                line.and_then(interrupted_lengths).is_some()
            } else {
                line.is_some_and(|line| reports_marker(line, marker))
            };
            if reached {
                return Ok(Some(i + 1));
            }
            if line.is_some_and(|line| reports_marker(line, protocol::REFUSAL_COMPLETE_MARKER)) {
                return Err(error(
                    admission,
                    "installer refused while waiting for",
                    marker,
                ));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn markers_that_arrive_in_one_read_are_each_found() {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"boot\nFIRST\nnoise\nSECOND\n").unwrap();
        let mut bytes = Vec::new();
        let mut cursor = 0;
        for marker in ["FIRST", "SECOND"] {
            // The writer stays open: a second read would time out.
            capture(
                &Alloc::UNLIMITED,
                &mut reader,
                &mut bytes,
                64,
                marker,
                Instant::now(),
                Duration::from_millis(200),
                &mut cursor,
            )
            .unwrap();
        }
        assert_eq!(cursor, bytes.len());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn serial_marker_must_fit_and_leaves_the_following_byte_unread() {
        for count in [4, 5] {
            let (mut reader, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(b"DONE\nX").unwrap();
            let mut bytes = Vec::with_capacity(count);
            let result = capture(
                &Alloc::new(0),
                &mut reader,
                &mut bytes,
                count,
                "DONE",
                Instant::now(),
                Duration::from_secs(1),
                &mut 0,
            );
            assert_eq!(result.is_ok(), count == 5);
            assert_eq!(bytes, b"DONE\n".get(..count).unwrap());
            let mut tail = [0];
            reader.read_exact(&mut tail).unwrap();
            assert_eq!(tail[0], if count == 5 { b'X' } else { b'\n' });
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_silent_guest_times_out_naming_its_marker() {
        let (mut reader, _writer) = UnixStream::pair().unwrap();
        let mut bytes = Vec::with_capacity(64);
        let result = capture(
            &Alloc::new(4096),
            &mut reader,
            &mut bytes,
            64,
            "DONE",
            Instant::now(),
            Duration::from_millis(50),
            &mut 0,
        );
        let reason = result.unwrap_err();
        assert!(reason.contains("guest timed out waiting for"), "{reason}");
        assert!(reason.contains("DONE"), "{reason}");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn serial_capture_reserves_the_callers_byte_limit_before_reading() {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"DONE\n").unwrap();
        let mut bytes = Vec::with_capacity(4);
        let mut run = |policy: &Alloc| {
            capture(
                policy,
                &mut reader,
                &mut bytes,
                5,
                "DONE",
                Instant::now(),
                Duration::from_secs(1),
                &mut 0,
            )
        };
        assert_eq!(run(&Alloc::new(0)), Err(String::new()));
        assert_eq!(run(&Alloc::new(1)), Ok(()));
        assert_eq!(bytes, b"DONE\n");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn repeated_frames_reuse_exact_display_storage_and_refuse_before_connecting() {
        use super::super::release_delivery::fixture_temp::TempDir;
        use std::os::unix::net::UnixListener;
        let root = TempDir::new("native-display-storage").unwrap();
        let path = root.path().join("screen");
        let end = Instant::now() + Duration::from_secs(10);
        let denied = Alloc::new(0);
        let mut buffer = Vec::with_capacity(FRAME_BYTES - 1);
        assert_eq!(screen(&denied, &path, end, &mut buffer), Err(String::new()));
        assert!(buffer.is_empty());
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let one = Alloc::new(1);
        std::thread::scope(|scope| {
            let server = scope.spawn(|| -> std::io::Result<()> {
                for color in [3, 7] {
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((s, _)) => break s,
                            Err(e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    && Instant::now() < end =>
                            {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
                    let header = b"P6\n1280 800\n255\n";
                    stream.write_all(header)?;
                    stream.write_all(&vec![color; FRAME_BYTES - header.len()])?;
                }
                Ok(())
            });
            {
                screen(&one, &path, end, &mut buffer).unwrap();
                assert_eq!(buffer.last(), Some(&3));
                let first = buffer.as_ptr();
                screen(&denied, &path, end, &mut buffer).unwrap();
                assert_eq!(buffer.last(), Some(&7));
                assert_eq!(buffer.as_ptr(), first);
            }
            server.join().unwrap().unwrap();
        });
    }

    #[test]
    fn lossy_console_growth_preserves_existing_text_on_refusal() {
        let mut text = String::from("boot");
        let bytes = b"guest\xff failed";
        let len = "\nguest� failed".len();
        text.shrink_to_fit();
        assert_eq!(
            append_console(&Alloc::new(0), &mut text, "\n", bytes, "�"),
            Err(String::new())
        );
        assert_eq!(text, "boot");
        assert!(append_console(&Alloc::new(1), &mut text, "\n", bytes, "�").is_ok());
        assert_eq!(text.len(), 4 + len);
        assert_eq!(text, "boot\nguest� failed");
    }

    #[test]
    fn diagnostic_context_returns_the_owned_reason_when_storage_is_refused() {
        let one = Alloc::new(1);
        assert!(context(&one, "phase", String::new()).is_empty());
        let reason = String::from("stopped");
        let original = reason.as_ptr();
        let result = context(&Alloc::new(0), "phase", reason);
        assert_eq!(result.as_ptr(), original);
        assert_eq!(result, "stopped");
        assert_eq!(
            context(&Alloc::UNLIMITED, "phase", result),
            "phase: stopped"
        );
        assert!(allocation::string_in(&one, "still available").is_ok());
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::indexing_slicing)]
    fn endpoint_grant_names_the_pinned_directory_without_reservations() {
        use std::os::unix::fs::MetadataExt;
        let admission = Alloc::new(0);
        let endpoints = Endpoints::new(&admission, "td-endpoint-grant").unwrap();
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
        endpoints.grant(&admission, &mut command).unwrap();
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
                    &Alloc::UNLIMITED,
                    &mut reader,
                    &mut Vec::new(),
                    input.len(),
                    marker,
                    Instant::now(),
                    Duration::from_secs(2),
                    &mut 0,
                )
                .is_ok(),
                expected
            );
        }
        Ok(())
    }
}
