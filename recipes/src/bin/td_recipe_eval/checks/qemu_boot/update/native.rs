//! Physical keyboard, scanout, ttyS0 and power for the native desktop oracle.
use super::{Guest, Input, Options, Result};
use crate::checks::qemu_boot::{native_server::child, release_delivery::fixture_temp::TempDir};
use std::{
    fs,
    io::Read,
    os::unix::net::{UnixDatagram, UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(super) struct Desktop {
    _dir: TempDir,
    serial: PathBuf,
    keyboard: PathBuf,
    screen: PathBuf,
    control: PathBuf,
    tx: UnixDatagram,
}

fn error(context: &str, cause: impl std::fmt::Display) -> String {
    td_engine::allocation::format(format_args!("{context}: {cause}")).unwrap_or_default()
}
fn time_left(end: Instant) -> Result<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|t| !t.is_zero())
        .ok_or_else(|| error("native desktop", "deadline reached"))
}

impl Desktop {
    pub(super) fn boot(
        vmm: &Path,
        options: &Options,
        pass: u64,
        deadline: Instant,
        mut observe: impl FnMut(&str) -> Result<()>,
    ) -> Result<Guest> {
        let mut guest = Self::spawn(vmm, options, pass, deadline, "")?;
        guest.until(Duration::from_secs(1800), |line| {
            observe(line)?;
            Ok(crate::checks::qemu_boot::reports_marker(
                line,
                td_recipe::shared::SYSTEM_BOOT_SUCCESS_MARKER,
            )
            .then_some(()))
        })?;
        Ok(guest)
    }

    pub(super) fn spawn(
        vmm: &Path,
        options: &Options,
        pass: u64,
        deadline: Instant,
        extra: &str,
    ) -> Result<Guest> {
        // Pathname sockets have a 107-byte limit independent of the volume path.
        let dir = TempDir::new("td-rb").map_err(|e| error("create desktop endpoints", e))?;
        let desktop = Self {
            serial: child(dir.path(), "serial")?,
            keyboard: child(dir.path(), "keyboard")?,
            screen: child(dir.path(), "screen")?,
            control: child(dir.path(), "power")?,
            tx: UnixDatagram::unbound().map_err(|e| error("open desktop control sender", e))?,
            _dir: dir,
        };
        let log_name = td_engine::allocation::format(format_args!("serial-{pass}.log"))
            .map_err(|_| String::new())?;
        let err_name = td_engine::allocation::format(format_args!("vmm-{pass}.log"))
            .map_err(|_| String::new())?;
        let log = super::private_file(&child(&options.work, &log_name)?)?;
        let err = super::private_file(&child(&options.work, &err_name)?)?;
        let machine = Command::new(vmm)
            .arg(&options.kernel)
            .arg(&options.selector)
            .arg(
                td_engine::allocation::format(format_args!(
                    "console=ttyS0 rdinit=/init panic=-1 {extra}"
                ))
                .map_err(|_| String::new())?,
            )
            .args(["--memory-mib", "2048", "--net", "isolated", "--disk-rw"])
            .arg(&options.disk)
            .arg("--serial-input")
            .arg(&desktop.serial)
            .arg("--keyboard")
            .arg(&desktop.keyboard)
            .arg("--screen")
            .arg(&desktop.screen)
            .arg("--control")
            .arg(&desktop.control)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(err)
            .spawn()
            .map_err(|e| error("start native desktop", e))?;
        Guest::from_child(machine, log, deadline, |_| Ok(Input::Native(desktop)))
    }

    fn send(&self, path: &Path, bytes: &[u8], end: Instant) -> Result<()> {
        self.tx
            .set_write_timeout(Some(time_left(end)?))
            .map_err(|e| error("set desktop input timeout", e))?;
        if self
            .tx
            .send_to(bytes, path)
            .map_err(|e| error("send desktop input", e))?
            != bytes.len()
        {
            return Err(error("desktop input", "short datagram"));
        }
        Ok(())
    }
    pub(super) fn command(&self, command: &str, end: Instant) -> Result<()> {
        for chunk in command.as_bytes().chunks(4096) {
            self.send(&self.serial, chunk, end)?;
        }
        self.send(&self.serial, b"\n", end)
    }
    pub(super) fn cut(&self, end: Instant) -> Result<()> {
        self.send(&self.control, b"stop", end)
    }
    pub(super) fn key(&self, keys: &[&str], end: Instant) -> Result<()> {
        for release in [false, true] {
            for i in 0..keys.len() {
                let at = if release { keys.len() - 1 - i } else { i };
                let (extended, code) = match keys.get(at).copied() {
                    Some("ctrl") => (0, 0x14),
                    Some("alt") => (0, 0x11),
                    Some("esc") => (0, 0x76),
                    Some("ret") => (0, 0x5a),
                    Some("delete") => (2, 0x71),
                    Some("b") => (0, 0x32),
                    Some("h") => (0, 0x33),
                    Some("q") => (0, 0x15),
                    Some("u") => (0, 0x3c),
                    _ => return Err(error("native keyboard", "unsupported key")),
                };
                self.send(&self.keyboard, &[extended | u8::from(release), code], end)?;
            }
            if !release {
                thread::sleep(time_left(end)?.min(Duration::from_millis(40)));
            }
        }
        Ok(())
    }
    pub(super) fn capture(&self, path: &Path, end: Instant) -> Result<Vec<u8>> {
        let mut socket =
            UnixStream::connect(&self.screen).map_err(|e| error("connect to native display", e))?;
        const FRAME: usize = b"P6\n1280 800\n255\n".len() + 1280 * 800 * 3;
        let mut bytes = td_engine::allocation::filled(FRAME, 0).map_err(|_| String::new())?;
        let mut tail = bytes.as_mut_slice();
        while !tail.is_empty() {
            socket
                .set_read_timeout(Some(time_left(end)?))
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
            .set_read_timeout(Some(time_left(end)?))
            .map_err(|e| error("set display timeout", e))?;
        match socket.read(&mut [0]) {
            Ok(0) => (),
            Ok(_) => return Err(error("native display", "oversized PPM")),
            Err(e) => return Err(error("finish display capture", e)),
        }
        fs::write(path, &bytes).map_err(|e| error("retain native display capture", e))?;
        Ok(bytes)
    }
}
