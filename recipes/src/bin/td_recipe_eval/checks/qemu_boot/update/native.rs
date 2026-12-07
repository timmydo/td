//! Physical keyboard, scanout, ttyS0 and power for the native desktop oracle.
use super::{Guest, Input, Options, Result};
use crate::checks::qemu_boot::{native_console::Endpoints, native_input, native_server::child};
use std::{
    fs,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use td_engine::allocation::Alloc;

pub(super) struct Desktop<'a> {
    admission: &'a Alloc,
    dir: Endpoints,
    serial: PathBuf,
    keyboard: PathBuf,
    screen: PathBuf,
    control: PathBuf,
    tx: UnixDatagram,
}

use crate::checks::qemu_boot::native_console::error;
impl<'a> Desktop<'a> {
    pub(super) fn boot(
        admission: &'a Alloc,
        vmm: &Path,
        options: &Options,
        pass: u64,
        deadline: Instant,
        mut observe: impl FnMut(&str) -> Result<()>,
    ) -> Result<Guest<'a>> {
        let mut guest = Self::spawn(admission, vmm, options, pass, deadline, "")?;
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
        admission: &'a Alloc,
        vmm: &Path,
        options: &Options,
        pass: u64,
        deadline: Instant,
        extra: &str,
    ) -> Result<Guest<'a>> {
        Self::spawn_link(
            admission,
            vmm,
            options,
            pass,
            deadline,
            extra,
            None,
            Some(&options.disk),
        )
    }

    pub(super) fn spawn_link(
        admission: &'a Alloc,
        vmm: &Path,
        options: &Options,
        pass: u64,
        deadline: Instant,
        extra: &str,
        peer: Option<(UnixDatagram, &str)>,
        disk: Option<&Path>,
    ) -> Result<Guest<'a>> {
        let (input, network) = match peer {
            Some((socket, role)) => (Stdio::from(std::os::fd::OwnedFd::from(socket)), role),
            None => (Stdio::null(), "isolated"),
        };
        // Pathname sockets have a 107-byte limit independent of the volume path.
        let dir = Endpoints::new(admission, "td-rb")?;
        let mut directory = [0; crate::checks::qemu_boot::native_console::FD_PATH_BYTES];
        let sockets = dir.sockets(&mut directory)?;
        let desktop = Self {
            admission,
            serial: child(admission, sockets, "serial")?,
            keyboard: child(admission, sockets, "keyboard")?,
            screen: child(admission, sockets, "screen")?,
            control: child(admission, sockets, "power")?,
            tx: UnixDatagram::unbound()
                .map_err(|e| error(admission, "open desktop control sender", e))?,
            dir,
        };
        let mut log_buffer = [0; "serial-.log".len() + 20];
        let mut err_buffer = [0; "vmm-.log".len() + 20];
        let log_name =
            td_engine::allocation::format_into(&mut log_buffer, format_args!("serial-{pass}.log"))
                .map_err(|_| String::new())?;
        let err_name =
            td_engine::allocation::format_into(&mut err_buffer, format_args!("vmm-{pass}.log"))
                .map_err(|_| String::new())?;
        let append = td_engine::allocation::format_in(
            admission,
            format_args!("console=ttyS0 rdinit=/init panic=-1 {extra}"),
        )
        .map_err(|_| String::new())?;
        let log_path = child(admission, &options.work, log_name)?;
        let err_path = child(admission, &options.work, err_name)?;
        let log = super::private_file(&log_path)?;
        let err = super::private_file(&err_path)?;
        let mut cmd = Command::new(vmm);
        cmd.arg(&options.kernel)
            .arg(&options.selector)
            .arg(append)
            .args(["--memory-mib", "2048", "--net", network]);
        if let Some(disk) = disk {
            cmd.arg("--disk-rw").arg(disk);
        }
        desktop.dir.grant(admission, &mut cmd)?;
        let machine = cmd
            .args([
                "--serial-input",
                "serial",
                "--keyboard",
                "keyboard",
                "--screen",
                "screen",
                "--control",
                "power",
            ])
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(err)
            .spawn()
            .map_err(|e| error(admission, "start native desktop", e))?;
        Guest::from_child(machine, log, deadline, |_| Ok(Input::Native(desktop)))
    }

    pub(super) fn command(&self, command: &str, end: Instant) -> Result<()> {
        native_input::line(self.admission, &self.tx, &self.serial, command, end)
    }
    pub(super) fn cut(&self, end: Instant) -> Result<()> {
        native_input::send(self.admission, &self.tx, &self.control, b"stop", end)
    }
    pub(super) fn key(&self, keys: &[&str], end: Instant) -> Result<()> {
        native_input::key(self.admission, &self.tx, &self.keyboard, keys, end)
    }
    pub(super) fn capture(&self, path: &Path, end: Instant, bytes: &mut Vec<u8>) -> Result<()> {
        use crate::checks::qemu_boot::native_console;
        native_console::screen(self.admission, &self.screen, end, bytes)?;
        fs::write(path, bytes)
            .map_err(|e| error(self.admission, "retain native display capture", e))
    }
}
