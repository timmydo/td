//! Read-only observations and fixed actions available to the desktop user.
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::FileTypeExt;
use std::process::{Command, Stdio};
use td_ui::{theme, theme_file};

pub(super) const APPS: &[(&str, &str)] = &[
    ("Text Editor", "td-editor"),
    ("Photos", "td-photo"),
    ("Task Manager", "td-taskmgr"),
    ("Sound", "td-mixer"),
    ("Sound Recorder", "td-recorder"),
    ("Disk Usage", "td-dua"),
    ("Software", "td-software"),
    ("Code Review", "td-review"),
    ("Coding Agent", "td-agent"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Tool {
    Sound,
    Recorder,
    Disk,
    Tasks,
}
pub(super) const TOOLS: &[(Tool, &str, &str)] = &[
    (Tool::Sound, "Sound", "Outputs and app volume"),
    (Tool::Recorder, "Recorder", "Record audio or test speakers"),
    (Tool::Disk, "Disk Usage", "Explore files and reclaim space"),
    (
        Tool::Tasks,
        "Task Manager",
        "Processes and resource history",
    ),
];

impl Tool {
    fn path(self) -> &'static str {
        match self {
            Self::Sound | Self::Recorder => "/bin/td-mixer",
            Self::Disk => "/bin/td-dua",
            Self::Tasks => "/bin/td-taskmgr",
        }
    }

    pub(super) fn command(self) -> Command {
        let mut cmd = Command::new(self.path());
        if self == Self::Recorder {
            cmd.arg("--recorder");
        }
        cmd.env_remove("WAYLAND_SOCKET").stdin(Stdio::null());
        cmd
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Field {
    Host,
    Zone,
    Auto,
    Utc,
}
pub(super) const FIELDS: &[(Field, &str)] = &[
    (Field::Host, "Computer name"),
    (Field::Zone, "Time zone"),
    (Field::Auto, "Automatic sync"),
    (Field::Utc, "UTC at refresh"),
];

impl Field {
    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::Host => "my-laptop",
            Self::Zone => "America/Los_Angeles",
            Self::Auto => "on or off",
            Self::Utc => "YYYY-MM-DDTHH:MM:SSZ",
        }
    }

    pub(super) fn help(self) -> &'static str {
        match self {
            Self::Host => "Lowercase name. Restart to use it.",
            Self::Zone => "Use a zone name such as Etc/UTC.",
            Self::Auto => "Two-source NTP is unauthenticated.",
            Self::Utc => "Exact UTC at approval. Sync may adjust.",
        }
    }

    pub(super) fn request(self, value: &str) -> Option<Command> {
        // The hostname client shares a dispatcher with space-delimited
        // requests. Only one name can leave this editor.
        if value.is_empty() || value.len() > 64 || !value.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let mut cmd = Command::new("/bin/td-authd");
        match self {
            Field::Host => {
                if value.len() > 63
                    || !value.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-')
                    })
                {
                    return None;
                }
                cmd.arg("request-hostname");
            }
            Field::Zone => {
                cmd.args(["time", "timezone"]);
            }
            Field::Auto if matches!(value, "on" | "off") => {
                cmd.args(["time", "automatic"]);
            }
            Field::Auto => return None,
            Field::Utc => {
                cmd.args(["time", "set"]);
            }
        }
        cmd.arg(value)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Some(cmd)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Line([u8; 96]);
impl Default for Line {
    fn default() -> Self {
        Self([0; 96])
    }
}
impl Line {
    pub(super) fn parse(text: &str) -> Self {
        let mut line = Self::default();
        if !text.is_empty() && text.bytes().all(|b| (32..127).contains(&b)) {
            if let Some(dst) = line.0.get_mut(..text.len()) {
                dst.copy_from_slice(text.as_bytes());
            }
        }
        line
    }
    pub(super) fn network(status: &str) -> Self {
        if !status.bytes().all(|b| (32..127).contains(&b)) {
            return Self::default();
        }
        // Show the cause even in a narrow window with a long SSID.
        if status
            .contains("the access point ended the key handshake; the passphrase is likely wrong")
        {
            return Self::parse("Wi-Fi password is likely wrong.");
        }
        let link = status.split(" netmask ").next().unwrap_or_default();
        let mut line = Self::default();
        for (dst, byte) in line.0.iter_mut().zip(link.bytes()) {
            *dst = byte;
        }
        line
    }

    pub(super) fn text(&self) -> Option<&str> {
        let text = std::str::from_utf8(&self.0).ok()?.trim_end_matches('\0');
        (!text.is_empty()).then_some(text)
    }
}

pub(super) fn read(mut input: impl Read, buf: &mut [u8]) -> Option<&str> {
    let mut len = 0;
    while len < buf.len() {
        let n = match input.read(buf.get_mut(len..)?) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if n == 0 {
            return Some(std::str::from_utf8(buf.get(..len)?).ok()?.trim());
        }
        len += n;
    }
    None
}

fn file<'a>(path: &str, buf: &'a mut [u8]) -> Option<&'a str> {
    read(File::open(path).ok()?, buf)
}

fn attribute(path: &str) -> Line {
    Line::parse(file(path, &mut [0; 256]).unwrap_or_default())
}

pub(super) fn report(mut command: Command, buf: &mut [u8]) -> Option<&str> {
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let text = child.stdout.take().and_then(|out| read(out, buf));
    child.wait().ok()?.success().then_some(text)?
}

#[derive(Default)]
pub(super) struct State {
    pub host: Line,
    pub kernel: Line,
    pub build: Line,
    pub network: Line,
    pub battery: Line,
    pub saved: Line,
    pub zone: Line,
    pub sync: Line,
    pub utc: Line,
    pub last: Line,
    pub intake: bool,
    pub themes: [Option<&'static theme::Theme>; APPS.len()],
    pub tools: [bool; TOOLS.len()],
}

impl State {
    pub(super) fn current(&self, field: Field) -> Option<&str> {
        match field {
            Field::Host => &self.saved,
            Field::Zone => &self.zone,
            Field::Auto => &self.sync,
            Field::Utc => &self.utc,
        }
        .text()
    }

    pub(super) fn clock(&mut self, text: &str) {
        for line in text.lines() {
            let Some((name, value)) = line.split_once(": ") else {
                continue;
            };
            let dst = match name {
                "Timezone" if value != "unavailable" => &mut self.zone,
                "Automatic sync" if matches!(value, "on" | "off") => &mut self.sync,
                "UTC" => &mut self.utc,
                "Last sync" => &mut self.last,
                _ => continue,
            };
            *dst = Line::parse(value);
        }
    }

    pub(super) fn observe() -> Self {
        let mut buf = [0; 4096];
        let mut state = Self {
            host: attribute("/proc/sys/kernel/hostname"),
            saved: attribute("/etc/hostname"),
            kernel: attribute("/proc/sys/kernel/osrelease"),
            intake: std::path::Path::new("/bin/td-authd").is_file()
                && fs::symlink_metadata("/run/td-authd/1000/hostname")
                    .is_ok_and(|m| m.file_type().is_socket()),
            ..Self::default()
        };
        if let Some(os) = file("/etc/os-release", &mut buf) {
            if let Some(value) = os.lines().find_map(|s| s.strip_prefix("PRETTY_NAME=")) {
                state.build = Line::parse(value.trim_matches('"'));
            }
        }
        if let Some(line) = file("/run/td-netd/status", &mut buf) {
            state.network = Line::network(line);
        }
        for path in [
            "/sys/class/power_supply/BAT0/capacity",
            "/sys/class/power_supply/BAT1/capacity",
        ] {
            if let Some(level) = file(path, &mut buf)
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|n| *n <= 100)
            {
                if let Ok(s) = td_alloc::format_into(&mut buf, format_args!("{level}%")) {
                    state.battery = Line::parse(s);
                }
                break;
            }
        }
        let mut clock = Command::new("/bin/td-time");
        clock.arg("status");
        if let Some(text) = report(clock, &mut buf) {
            state.clock(text);
        }
        for (dst, (_, id)) in state.themes.iter_mut().zip(APPS) {
            *dst = theme_file::host_path(id)
                .and_then(|p| theme_file::read(&p).ok())
                .map(|choice| choice.unwrap_or(&theme::SAND));
        }
        for (dst, (tool, _, _)) in state.tools.iter_mut().zip(TOOLS) {
            *dst = std::path::Path::new(tool.path()).is_file();
        }
        state
    }
}

pub(super) fn save(index: usize, choice: &'static theme::Theme) -> bool {
    APPS.get(index)
        .and_then(|(_, id)| theme_file::host_path(id))
        .is_some_and(|p| theme_file::write(&p, choice).is_ok())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn fixed_clients_and_literal_operands() {
        for (field, value, args) in [
            (Field::Host, "td-box", &["request-hostname", "td-box"][..]),
            (Field::Zone, "Etc/UTC", &["time", "timezone", "Etc/UTC"]),
            (Field::Auto, "off", &["time", "automatic", "off"]),
            (
                Field::Utc,
                "2026-12-01T00:00:00Z",
                &["time", "set", "2026-12-01T00:00:00Z"],
            ),
        ] {
            let cmd = field.request(value).unwrap();
            assert_eq!(cmd.get_program(), "/bin/td-authd");
            assert!(cmd.get_args().eq(args.iter().copied()));
        }
        for bad in [
            "",
            "time automatic on",
            "volume remove drive",
            "td\n",
            "td;echo",
            "td\0box",
            &"a".repeat(64),
        ] {
            assert!(Field::Host.request(bad).is_none());
        }
        assert!(Field::Auto.request("yes").is_none());
        assert!(Tool::Recorder.command().get_args().eq(["--recorder"]));
        for tool in [Tool::Sound, Tool::Disk, Tool::Tasks] {
            assert_eq!(tool.command().get_args().len(), 0);
            assert!(tool.path().starts_with("/bin/td-"));
        }
    }

    #[test]
    fn long_wifi_reports_keep_the_failure_reason_visible() {
        let status = r#"wlan0: joining "home" failed: the access point ended the key handshake; the passphrase is likely wrong; retrying in 30 seconds"#;
        assert!(Line::network(status)
            .text()
            .unwrap()
            .contains("likely wrong"));
        assert!(Line::parse(status).text().is_none());
        let scan = format!("wlan0: scanning for {}", "a".repeat(140));
        assert!(Line::network(&scan)
            .text()
            .unwrap()
            .starts_with("wlan0: scanning"));
        assert!(Line::network(&format!("{scan}\n")).text().is_none());
        assert_eq!(Line::network("up netmask 255").text(), Some("up"));
    }

    #[test]
    fn bounded_observations_and_incomplete_clock_status() {
        assert_eq!(read(&b"ok\n"[..], &mut [0; 4]), Some("ok"));
        assert_eq!(read(&b"long"[..], &mut [0; 4]), None);
        for bad in ["", "a\nb", "a\0b", &"a".repeat(97)] {
            assert_eq!(Line::parse(bad).text(), None);
        }
        let mut state = State::default();
        state.clock("UTC: 2026-10-10T11:00:00Z\nTimezone: unavailable\nAutomatic sync: unknown\n");
        assert_eq!(state.current(Field::Utc), Some("2026-10-10T11:00:00Z"));
        assert_eq!(state.current(Field::Zone), None);
        assert_eq!(state.current(Field::Auto), None);
        state.clock("Automatic sync: on\nTimezone: Europe/Paris\n");
        assert_eq!(state.current(Field::Zone), Some("Europe/Paris"));
        assert_eq!(state.current(Field::Auto), Some("on"));
    }
}
