//! Physical keyboard, scanout, ttyS0 and power for the native desktop oracle.
use super::{Guest, Options, Result};
use crate::checks::native_boot::{native_console::Endpoints, native_input, native_server::child};
use std::{
    fs,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use td_engine::allocation::Alloc;

/// What td-boot reports of a second disk it cannot read.
const UNREADABLE_DISK: &str = "td-boot: /dev/vdb: cannot be read at byte 65536 (";

/// A disk that the installer wrote, booted through firmware with these
/// further SATA disks: its own loader finds the kernel and the selector.
pub(super) struct Installed {
    pub(super) code: PathBuf,
    pub(super) vars: PathBuf,
    pub(super) beside: Vec<PathBuf>,
}

pub(super) enum Profile {
    Fixture,
    Release,
    Installed(Installed),
}

impl Profile {
    fn arguments(&self) -> &'static [&'static str] {
        match self {
            Self::Fixture => &["--acpi", "--memory-mib", "2048", "--control", "power"],
            // Firmware boots always have ACPI.
            Self::Installed(_) => &["--memory-mib", "4096", "--sound", "silent"],
            // End a normal release boot through ttyS0 for an orderly shutdown.
            Self::Release => &[
                "--acpi",
                "--cpus",
                "4",
                "--memory-mib",
                "12288",
                "--sound",
                "silent",
            ],
        }
    }
}

pub(super) enum Link {
    Isolated,
    User,
    Server(UnixDatagram),
    Client(UnixDatagram),
}

impl Link {
    fn transport(self) -> (Stdio, &'static str) {
        let (socket, role) = match self {
            Self::Isolated => return (Stdio::null(), "isolated"),
            Self::User => return (Stdio::null(), "user"),
            Self::Server(socket) => (socket, "pair-server"),
            Self::Client(socket) => (socket, "pair-client"),
        };
        (Stdio::from(std::os::fd::OwnedFd::from(socket)), role)
    }
}

pub(super) struct Desktop<'a> {
    admission: &'a Alloc,
    dir: Endpoints,
    serial: PathBuf,
    keyboard: PathBuf,
    screen: PathBuf,
    control: Option<PathBuf>,
    usb_port: PathBuf,
    tx: UnixDatagram,
}

use crate::checks::native_boot::native_console::error;
impl<'a> Desktop<'a> {
    pub(super) fn boot(
        admission: &'a Alloc,
        vmm: &Path,
        options: &Options,
        pass: u64,
        deadline: Instant,
        link: Link,
        mut observe: impl FnMut(&str) -> Result<()>,
    ) -> Result<Guest<'a>> {
        let mut guest = Self::spawn_link(
            admission,
            vmm,
            options,
            pass,
            deadline,
            "",
            link,
            Some(&options.disk),
        )?;
        let mut running = false;
        let mut passed_over = false;
        guest.until(Duration::from_secs(1800), |line| {
            if let (Some(disk), false) = (&options.failing, running) {
                // td-vmm has it open by now, and fails each read past its end.
                fs::File::create(disk).map_err(|e| error(admission, "fail second disk", e))?;
                running = true;
            }
            passed_over |= line.starts_with(UNREADABLE_DISK);
            observe(line)?;
            Ok(crate::checks::native_boot::reports_marker(
                line,
                td_recipe::shared::SYSTEM_BOOT_SUCCESS_MARKER,
            )
            .then_some(()))
        })?;
        if running && !passed_over {
            return Err("the selector did not report the disk that cannot be read".into());
        }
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
            Link::Isolated,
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
        link: Link,
        disk: Option<&Path>,
    ) -> Result<Guest<'a>> {
        let (input, network) = link.transport();
        // Pathname sockets have a 107-byte limit independent of the volume path.
        let dir = Endpoints::new(admission, "td-rb")?;
        let mut directory = [0; crate::checks::native_boot::native_console::FD_PATH_BYTES];
        let sockets = dir.sockets(&mut directory)?;
        let desktop = Self {
            admission,
            serial: child(admission, sockets, "serial")?,
            keyboard: child(admission, sockets, "keyboard")?,
            screen: child(admission, sockets, "screen")?,
            usb_port: child(admission, sockets, "usb-port")?,
            control: match options.profile {
                Profile::Fixture => Some(child(admission, sockets, "power")?),
                Profile::Release | Profile::Installed(_) => None,
            },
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
        let system = match &options.profile {
            Profile::Installed(installed) => {
                cmd.arg("--ovmf").arg(&installed.code).arg(&installed.vars);
                for disk in &installed.beside {
                    cmd.arg("--sata-disk-rw").arg(disk);
                }
                "--install-target"
            }
            Profile::Fixture | Profile::Release => {
                cmd.arg(&options.kernel).arg(&options.selector).arg(append);
                "--disk-rw"
            }
        };
        cmd.args(options.profile.arguments())
            .args(["--net", network]);
        if let Some(disk) = disk {
            cmd.arg(system).arg(disk);
        }
        if let Some(disk) = &options.failing {
            fs::File::create(disk)
                .and_then(|file| file.set_len(64 << 20))
                .map_err(|e| error(admission, "create second disk", e))?;
            cmd.arg("--seed-ro").arg(disk);
        }
        if let Some(stick) = &options.stick {
            cmd.arg("--usb-stick").arg(stick).arg("usb-port");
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
            ])
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(err)
            .spawn()
            .map_err(|e| error(admission, "start native desktop", e))?;
        Guest::from_child(machine, log, deadline, desktop)
    }

    pub(super) fn command(&self, command: &str, end: Instant) -> Result<()> {
        native_input::line(self.admission, &self.tx, &self.serial, command, end)
    }
    pub(super) fn cut(&self, end: Instant) -> Result<()> {
        let socket = self.control.as_deref().ok_or_else(|| {
            error(
                self.admission,
                "power cut",
                "release guests require serial shutdown",
            )
        })?;
        native_input::send(self.admission, &self.tx, socket, b"stop", end)
    }
    /// `attach` the stick to the USB port or `detach` it.
    pub(super) fn usb_port(&self, word: &[u8], end: Instant) -> Result<()> {
        native_input::send(self.admission, &self.tx, &self.usb_port, word, end)
    }
    pub(super) fn key(&self, keys: &[&str], end: Instant) -> Result<()> {
        native_input::key(self.admission, &self.tx, &self.keyboard, keys, end)
    }
    pub(super) fn capture(&self, path: &Path, end: Instant, bytes: &mut Vec<u8>) -> Result<()> {
        use crate::checks::native_boot::native_console;
        native_console::screen(self.admission, &self.screen, end, bytes)?;
        fs::write(path, bytes)
            .map_err(|e| error(self.admission, "retain native display capture", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_profile_has_acpi() {
        for profile in [Profile::Fixture, Profile::Release] {
            assert!(profile.arguments().contains(&"--acpi"));
        }
    }

    #[test]
    fn only_the_user_link_uses_the_host_network() {
        assert_eq!(
            include_str!("admin/public.rs")
                .matches("Link::User")
                .count(),
            1
        );
        assert_eq!(
            include_str!("../update.rs")
                .split_once("\nmod tests {")
                .unwrap()
                .0
                .matches("Link::User")
                .count(),
            1
        );
        for caller in [
            include_str!("admin.rs"),
            include_str!("admin/local.rs"),
            include_str!("desktop.rs"),
        ] {
            assert!(!caller.contains("Link::User"));
        }
        let (server, client) = UnixDatagram::pair().unwrap();
        for (link, expected) in [
            (Link::Isolated, "isolated"),
            (Link::User, "user"),
            (Link::Server(server), "pair-server"),
            (Link::Client(client), "pair-client"),
        ] {
            assert_eq!(link.transport().1, expected);
        }
    }
}
