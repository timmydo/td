//! The launcher owns a monitor and, when available, a separate window.
//! Only the launcher touches the controlling terminal.
use super::{diagnostic, error, DIAGNOSTICS};
use std::{
    env,
    ffi::OsString,
    io,
    os::{fd::AsFd, unix::net::UnixDatagram},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};
use td_fs::{SocketPath, TempDir};
use td_pty::RelayTerminal;
use td_ui::wayland;

const POLL: Duration = Duration::from_millis(50);
const USAGE: &str = "usage: td-vmm-viewer --launch serial|window TD-VMM ARGS...";

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn finished(status: ExitStatus) -> Result<(), String> {
    if status.success() {
        Ok(())
    } else {
        Err(
            td_alloc::format_in(&DIAGNOSTICS, format_args!("td-vmm exited with {status}"))
                .unwrap_or_default(),
        )
    }
}

fn display() -> bool {
    match wayland::endpoint(
        env::var_os("WAYLAND_SOCKET"),
        env::var_os("WAYLAND_DISPLAY"),
        env::var_os("XDG_RUNTIME_DIR"),
    ) {
        Ok(wayland::Endpoint::Path(path)) => path.exists(),
        Ok(wayland::Endpoint::Inherited(_)) => true,
        Err(_) => false,
    }
}

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let serial = match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("serial") => true,
        Some("window") => false,
        _ => return Err(diagnostic(USAGE)),
    };
    let window = display();
    if !serial && !window {
        return Err(diagnostic("window mode requires a Wayland display"));
    }
    let mut command = Command::new(args.next().ok_or_else(|| diagnostic(USAGE))?);
    command.args(args).stdin(Stdio::null());
    // Keep socket names short even when the staged images live deep in TMPDIR.
    let dir = TempDir::new_in(Path::new("/tmp"), "td-console")
        .map_err(|e| error("create console directory", e))?;
    let socket = |name: &str| {
        let mut bytes = [0; SocketPath::MAX_LEN];
        let path =
            td_alloc::format_into(&mut bytes, format_args!("{}/{name}", dir.path().display()))
                .map_err(|_| diagnostic("console path too long"))?;
        SocketPath::new(Path::new(path)).map_err(|e| error("console path", e))
    };
    let devices = [socket("screen")?, socket("keys")?, socket("tablet")?];
    for (flag, path) in ["--screen", "--keyboard", "--pointer"]
        .into_iter()
        .zip(&devices)
    {
        command.arg(flag).arg(path.as_path());
    }
    let input = serial.then(|| socket("serial")).transpose()?;
    if let Some(path) = input {
        command.arg("--serial-input").arg(path.as_path());
    }
    let mut monitor = Process(command.spawn().map_err(|e| error("start td-vmm", e))?);
    let start = Instant::now();
    while !devices
        .iter()
        .chain(&input)
        .all(|s| td_fs::check_private_socket(s.as_path()).is_ok())
    {
        if let Some(status) = monitor
            .0
            .try_wait()
            .map_err(|e| error("wait for monitor", e))?
        {
            finished(status)?;
            return Err(diagnostic("td-vmm exited before console startup"));
        }
        if start.elapsed() >= Duration::from_secs(30) {
            return Err(diagnostic("timed out waiting for td-vmm consoles"));
        }
        thread::sleep(POLL);
    }

    // Spawn before RelayTerminal blocks signals on this thread.
    let mut viewer = if window {
        let exe = env::current_exe().map_err(|e| error("locate viewer", e))?;
        Some(Process(
            Command::new(exe)
                .env_remove("TD_VM_INSTANCE")
                .args(devices.iter().map(SocketPath::as_path))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .map_err(|e| error("start viewer", e))?,
        ))
    } else {
        None
    };
    let Some(path) = input else {
        return supervise(&mut monitor, &mut viewer, None);
    };
    let socket = UnixDatagram::unbound()
        .and_then(|s| {
            s.connect(path.as_path())?;
            Ok(s)
        })
        .map_err(|e| error("connect serial input", e))?;
    let input = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| error("duplicate terminal", e))?;
    let mut relay =
        Relay::enter(socket, input.into()).map_err(|e| error("enter serial console", e))?;
    let result = supervise(&mut monitor, &mut viewer, Some(&mut relay));
    // Keep termination signals blocked until no child can write the terminal.
    drop(viewer);
    drop(monitor);
    drop(dir);
    result.and(
        relay
            .terminal
            .restore()
            .map_err(|e| error("restore terminal", e)),
    )
}

// The monitor can still be exiting when its console sockets close.
// Give its actual exit status precedence over a disconnected frontend.
fn console_end(monitor: &mut Process, fallback: Result<(), String>) -> Result<(), String> {
    let start = Instant::now();
    loop {
        if let Some(status) = monitor
            .0
            .try_wait()
            .map_err(|e| error("wait for monitor", e))?
        {
            return finished(status);
        }
        if start.elapsed() >= Duration::from_secs(1) {
            return fallback;
        }
        thread::sleep(POLL);
    }
}

fn supervise(
    monitor: &mut Process,
    viewer: &mut Option<Process>,
    mut relay: Option<&mut Relay>,
) -> Result<(), String> {
    loop {
        if let Some(status) = monitor
            .0
            .try_wait()
            .map_err(|e| error("wait for monitor", e))?
        {
            return finished(status);
        }
        if let Some(window) = viewer {
            if let Some(status) = window
                .0
                .try_wait()
                .map_err(|e| error("wait for viewer", e))?
            {
                *viewer = None;
                if relay.is_none() {
                    // With no terminal, closing the window ends this boot.
                    return console_end(
                        monitor,
                        if status.success() {
                            Ok(())
                        } else {
                            Err(diagnostic("viewer failed"))
                        },
                    );
                }
                if !status.success() {
                    eprintln!("viewer failed, continuing on the serial console\r");
                }
            }
        }
        if let Some(relay) = relay.as_mut() {
            match relay.step() {
                Ok(true) => return Ok(()),
                Ok(false) => (),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    ) =>
                {
                    return console_end(monitor, Err(error("serial input disconnected", e)));
                }
                Err(e) => return Err(error("serial console", e)),
            }
        } else {
            thread::sleep(POLL);
        }
    }
}

struct Relay {
    terminal: RelayTerminal,
    socket: UnixDatagram,
    escape: bool,
    bytes: [u8; td_pty::MAX_INPUT_BYTES],
    pending: usize,
}

impl Relay {
    fn enter(socket: UnixDatagram, input: std::fs::File) -> io::Result<Self> {
        socket.set_write_timeout(Some(POLL))?;
        Ok(Self {
            terminal: RelayTerminal::enter(input)?,
            socket,
            escape: false,
            bytes: [0; td_pty::MAX_INPUT_BYTES],
            pending: 0,
        })
    }

    fn step(&mut self) -> io::Result<bool> {
        if self.terminal.signal()?.is_some() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // Always read, even when the guest has stopped draining its UART.
        let mut input = [0; 4096];
        let n = match self.terminal.read(&mut input) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => 0,
            Err(e) => return Err(e),
        };
        let batch = input.get_mut(..n).ok_or(io::ErrorKind::InvalidData)?;
        let Some(len) = translate(&mut self.escape, batch) else {
            return Ok(true);
        };
        let end = self.pending.saturating_add(len);
        if let Some(space) = self.bytes.get_mut(self.pending..end) {
            space.copy_from_slice(batch.get(..len).ok_or(io::ErrorKind::InvalidData)?);
            self.pending = end;
        } else {
            eprintln!("serial input queue full, dropped {len} bytes\r");
        }
        while self.pending != 0 {
            let packet = self
                .bytes
                .get(..self.pending.min(4096))
                .ok_or(io::ErrorKind::InvalidData)?;
            match self.socket.send(packet) {
                Ok(n) if n == packet.len() => {
                    let queue = self
                        .bytes
                        .get_mut(..self.pending)
                        .ok_or(io::ErrorKind::InvalidData)?;
                    queue.rotate_left(n);
                    self.pending -= n;
                }
                Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    break
                }
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }
}

// Ctrl-A prefixes a local command, including across reads. Doubling it
// sends one literal Ctrl-A. Keep all other bytes in their original order.
fn translate(escape: &mut bool, bytes: &mut [u8]) -> Option<usize> {
    let mut used = 0;
    for index in 0..bytes.len() {
        let byte = *bytes.get(index)?;
        if *escape {
            *escape = false;
            if matches!(byte, b'x' | b'X') {
                return None;
            }
        } else if byte == 1 {
            *escape = true;
            continue;
        }
        *bytes.get_mut(used)? = byte;
        used += 1;
    }
    Some(used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn terminal_forwards_control_bytes_and_reserves_quit_for_the_host() {
        let pty = td_pty::Pty::open().unwrap();
        let (host, guest) = UnixDatagram::pair().unwrap();
        guest
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut relay = Relay::enter(host, pty.peer().unwrap()).unwrap();
        pty.master().write_all(b"\x03\r\x04").unwrap();
        let mut got = Vec::new();
        for _ in 0..4 {
            assert!(!relay.step().unwrap());
            let mut buf = [0; 4];
            let n = guest.recv(&mut buf).unwrap();
            got.extend_from_slice(buf.get(..n).unwrap());
            if got.len() >= 3 {
                break;
            }
        }
        assert_eq!(got, b"\x03\r\x04");
        pty.master().write_all(b"\x01x").unwrap();
        assert!((0..4).any(|_| relay.step().unwrap()));
        relay.terminal.restore().unwrap();
        guest.set_nonblocking(true).unwrap();
        assert_eq!(
            guest.recv(&mut [0; 4]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn local_quit_works_even_when_the_guest_stops_reading() {
        let pty = td_pty::Pty::open().unwrap();
        let (host, _guest) = UnixDatagram::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        while host.send(&[0; 4096]).is_ok() {}
        assert_eq!(
            host.send(b"x").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        host.set_nonblocking(false).unwrap();
        let mut relay = Relay::enter(host, pty.peer().unwrap()).unwrap();
        pty.master().write_all(b"x").unwrap();
        assert!(!relay.step().unwrap());
        assert_ne!(relay.pending, 0);
        pty.master().write_all(b"\x01X").unwrap();
        assert!((0..4).any(|_| relay.step().unwrap()));
    }

    #[test]
    fn serial_escape_crosses_reads_and_quotes_itself() {
        let mut escape = false;
        let mut batch = *b"\x03\x01\x01x\r\x01";
        assert_eq!(translate(&mut escape, &mut batch), Some(4));
        assert!(batch.starts_with(b"\x03\x01x\r"));
        let mut quit = *b"X";
        assert_eq!(translate(&mut escape, &mut quit), None);
        assert_eq!(translate(&mut escape, &mut [1, b'x']), None);
    }
}
