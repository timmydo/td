//! The owner's td-netd client. Escaped or truncated names never become operands.
use super::{report, Mode};
use std::io::Write;
use std::process::{Command, Stdio};
use td_ui::entry_model::EntryModel;

const CLIENT: &str = "/bin/td-netd";

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(super) enum Kind {
    Open,
    Personal,
    #[default]
    Unsupported,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(super) struct Network {
    name: [u8; 32],
    pub kind: Kind,
    pub signal: Option<i16>,
    pub joined: bool,
}

impl Network {
    pub fn name(&self) -> &str {
        std::str::from_utf8(&self.name)
            .unwrap_or_default()
            .trim_end_matches('\0')
    }

    fn parse(line: &str, mode: Mode) -> Option<Self> {
        let (prefix, suffix) = line.split_once('"')?;
        let (name, tail) = suffix.rsplit_once('"')?;
        if name.is_empty()
            || name.len() > 32
            || !name
                .bytes()
                .all(|b| (32..127).contains(&b) && !matches!(b, b'\\' | b'"'))
        {
            return None;
        }
        let (kind, signal) = match mode {
            Mode::Scan => {
                let (strength, kind) = prefix.split_once(" dBm  ")?;
                (kind.trim(), Some(strength.trim().parse().ok()?))
            }
            Mode::Saved => (prefix.trim(), None),
            Mode::Updates => return None,
        };
        let kind = match kind {
            "open" => Kind::Open,
            "wpa2" => Kind::Personal,
            "unsupported" if mode == Mode::Scan => Kind::Unsupported,
            _ => return None,
        };
        let joined = match tail {
            "" => false,
            "  (joined)" if mode == Mode::Saved => true,
            _ => return None,
        };
        let mut network = Self {
            kind,
            signal,
            joined,
            ..Self::default()
        };
        network
            .name
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(network)
    }

    fn command(self, mode: Mode) -> Option<Command> {
        if self.name().is_empty() {
            return None;
        }
        let mut cmd = Command::new(CLIENT);
        cmd.arg("wifi")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match (mode, self.kind) {
            (Mode::Saved, _) => {
                cmd.arg("forget");
            }
            (Mode::Scan, Kind::Personal) => {
                cmd.arg("join").stdin(Stdio::piped());
            }
            (Mode::Scan, Kind::Open) => {
                cmd.args(["join", "--open"]);
            }
            _ => return None,
        }
        cmd.args(["--", self.name()]);
        Some(cmd)
    }

    pub fn apply(self, mode: Mode, secret: Option<EntryModel>, launch: crate::Launch) -> bool {
        let Some(mut command) = self.command(mode) else {
            return false;
        };
        let password = mode == Mode::Scan && self.kind == Kind::Personal;
        if password != secret.is_some() || secret.as_ref().is_some_and(|s| !valid_key(s.text())) {
            return false;
        }
        let Ok(mut child) = command.spawn() else {
            return false;
        };
        let sent = match secret {
            None => true,
            Some(entry) => child
                .stdin
                .take()
                .is_some_and(|mut pipe| pipe.write_all(entry.text().as_bytes()).is_ok()),
        };
        drop(launch);
        child.wait().is_ok_and(|s| s.success()) && sent
    }
}

pub(super) fn valid_key(s: &str) -> bool {
    (8..=63).contains(&s.len()) && s.bytes().all(|b| (32..127).contains(&b))
        || s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) struct List {
    rows: [Network; 64],
    pub len: usize,
    pub skipped: bool,
}

impl List {
    pub fn get(&self, index: usize) -> Option<&Network> {
        self.rows.get(..self.len)?.get(index)
    }

    pub(super) fn parse(lines: &str, mode: Mode) -> Self {
        let mut list = Self {
            rows: [Network::default(); 64],
            len: 0,
            skipped: false,
        };
        if mode == Mode::Saved && lines.trim() == "td-netd: no saved Wi-Fi networks" {
            return list;
        }
        for line in lines.lines() {
            let Some(net) = Network::parse(line, mode) else {
                list.skipped = true;
                continue;
            };
            let Some(row) = list.rows.get_mut(list.len) else {
                list.skipped = true;
                break;
            };
            *row = net;
            list.len += 1;
        }
        list
    }

    pub fn load(mode: Mode) -> Option<Self> {
        let op = match mode {
            Mode::Scan => "scan",
            Mode::Saved => "list",
            Mode::Updates => return None,
        };
        let mut cmd = Command::new(CLIENT);
        cmd.args(["wifi", op]);
        let mut bytes = [0; 32768];
        Some(Self::parse(report(cmd, &mut bytes)?, mode))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn show_exact_names_and_never_reinterpret_an_option() {
        let list = List::parse(
            "open  \"--all\"  (joined)\nwpa2  \"two names\"\nwpa2  \"unsafe\\x00\"\n",
            Mode::Saved,
        );
        assert!(list.skipped);
        assert_eq!(list.len, 2);
        let first = *list.get(0).unwrap();
        assert!(first.joined);
        assert!(first
            .command(Mode::Saved)
            .unwrap()
            .get_args()
            .eq(["wifi", "forget", "--", "--all"]));
        let second = *list.get(1).unwrap();
        assert_eq!(second.name(), "two names");
        assert!(second.command(Mode::Scan).unwrap().get_args().eq([
            "wifi",
            "join",
            "--",
            "two names"
        ]));
    }
    #[test]
    fn nearby_security_and_signal_are_separate_from_the_name() {
        let rows=List::parse(" -56 dBm  wpa2         \"home\"\n -68 dBm  unsupported  \"guest\"\n -79 dBm  open         \"--open\"\n",Mode::Scan);
        assert!(!rows.skipped);
        let first = rows.get(0).unwrap();
        assert_eq!(first.signal, Some(-56));
        assert_eq!(first.kind, Kind::Personal);
        assert!(rows.get(1).unwrap().command(Mode::Scan).is_none());
        assert!(rows
            .get(2)
            .unwrap()
            .command(Mode::Scan)
            .unwrap()
            .get_args()
            .eq(["wifi", "join", "--open", "--", "--open"]));
        assert!(valid_key("12345678"));
        assert!(!valid_key("12345678\n"));
        assert!(valid_key(&"a".repeat(64)));
        assert!(!valid_key(&"g".repeat(64)));
    }
}
