//! Drive the shipped server installer on a disposable disk under UEFI.
use super::super::{boot_timeout, native_console, native_input};
use super::{child, error, Guest};
use std::{
    fs::File,
    io::{self, BufRead, BufReader},
    os::fd::OwnedFd,
    os::unix::net::{UnixDatagram, UnixStream},
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};
use td_engine::allocation::Alloc;

pub(super) fn from_iso(
    admission: &Alloc,
    vmm: &Path,
    code: &Path,
    vars: &Path,
    iso: &Path,
    disk: &Path,
    deployment: &str,
    grants: &[String; 2],
) -> Result<(), String> {
    File::create_new(disk)
        .and_then(|f| f.set_len(8 << 30))
        .map_err(|e| error(admission, "create server installation disk", e))?;
    let endpoints = native_console::Endpoints::new(admission, "server-setup")?;
    let mut storage = [0; native_console::FD_PATH_BYTES];
    let serial = child(admission, endpoints.sockets(&mut storage)?, "serial")?;
    let tx = UnixDatagram::unbound().map_err(|e| error(admission, "create input socket", e))?;
    let (output, writer) = UnixStream::pair().map_err(|e| error(admission, "create console", e))?;
    let mut command = Command::new(vmm);
    command.arg("--ovmf").arg(code).arg(vars);
    endpoints.grant(admission, &mut command)?;
    let mut guest = Guest(
        command
            .arg("--cdrom-ro")
            .arg(iso)
            .arg("--install-target")
            .arg(disk)
            .args(["--memory-mib", "4096", "--serial-input", "serial"])
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .spawn()
            .map_err(|e| error(admission, "boot published server installer", e))?,
    );
    drop(command);
    let start = Instant::now();
    let end = start
        .checked_add(boot_timeout())
        .ok_or("boot deadline overflow")?;
    let mut reader = BufReader::new(output);
    let mut phase = 0;
    let mut storage = [0; 512];
    loop {
        let length = read_line(&mut reader, &mut storage, end)
            .map_err(|e| error(admission, "server installation console", e))?;
        let Some(line) = length
            .and_then(|n| storage.get(..n))
            .and_then(|s| std::str::from_utf8(s).ok())
        else {
            continue;
        };
        let line = line.trim_end_matches('\r');
        let answer = match phase {
            0 if line.starts_with("Enter the destination kernel name ") => Some("vda"),
            1 if line == "Hostname [td-server]" => Some("td-server"),
            2 if line.starts_with("Time zone [Etc/UTC]") => Some("Etc/UTC"),
            3 if line.strip_prefix("Deployment ") == Some(deployment) => None,
            4 if grants.first().is_some_and(|g| g == line) => None,
            5 if grants.last().is_some_and(|g| g == line) => None,
            6 if line.starts_with("To erase the reviewed disk, type ") => {
                let answer = line
                    .strip_prefix("To erase the reviewed disk, type ")
                    .and_then(|s| s.strip_suffix(". Return cancels."))
                    .filter(|s| {
                        s.strip_prefix("ERASE vda ").is_some_and(|n| {
                            n.len() == 8 && n.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                    })
                    .ok_or(
                        "server installation review did not name the private disk and fresh code",
                    )?;
                Some(answer)
            }
            7 if line.starts_with("Installation complete. Type POWEROFF or REBOOT") => {
                Some("POWEROFF")
            }
            8 if super::super::reports_marker(line, super::SYSTEM_SHUTDOWN_MARKER) => None,
            9 if line.ends_with("reboot: Power down") => break,
            _ if line.contains("Kernel panic")
                || line.contains("reboot: Restarting system")
                || line.starts_with("td-setup: ")
                || line.starts_with("No eligible destination disk") =>
            {
                return Err(error(admission, "server installation refused", line))
            }
            _ => continue,
        };
        if let Some(answer) = answer {
            native_input::line(admission, &tx, &serial, answer, end)?;
        }
        phase += 1;
    }
    guest.wait_reset(admission, start, boot_timeout())
}

/// Ignore oversized boot records without retaining their contents.
fn read_line(
    input: &mut BufReader<UnixStream>,
    buffer: &mut [u8],
    end: Instant,
) -> io::Result<Option<usize>> {
    let mut used = Some(0usize);
    loop {
        let remaining = end
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        input.get_ref().set_read_timeout(Some(remaining))?;
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let newline = bytes.iter().position(|b| *b == b'\n');
        let length = newline.unwrap_or(bytes.len());
        if let Some(offset) = used {
            used = offset.checked_add(length).filter(|n| *n <= buffer.len());
            if let Some(target) = used.and_then(|n| buffer.get_mut(offset..n)) {
                target.copy_from_slice(bytes.get(..length).ok_or(io::ErrorKind::InvalidData)?);
            }
        }
        input.consume(length + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(used);
        }
    }
}
