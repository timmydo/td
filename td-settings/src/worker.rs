//! The worker owns its settings. This adapter never handles profile contents.
mod health;
pub(crate) use health::{Health, Link};
use std::io::{self, Read};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum State {
    Disabled,
    Preparing,
    Enabled,
    Running,
    Draining,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) struct Summary {
    pub state: State,
    pub health: Option<Health>,
    pub slots: usize,
    pub jobs: [Option<[u8; 12]>; 16],
    pub refresh: Option<Refresh>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Refresh {
    pub slots: usize,
    token: [u8; 64],
    suite: [u8; 64],
}

impl Refresh {
    pub fn suite(&self) -> &str {
        std::str::from_utf8(&self.suite).unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Enable,
    Disable,
}

impl Summary {
    pub fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let (state, slots) = lines.next()?.split_once(' ')?;
        let state = match state {
            "disabled" => State::Disabled,
            "preparing" => State::Preparing,
            "enabled" => State::Enabled,
            "running" => State::Running,
            "draining" => State::Draining,
            _ => return None,
        };
        let slots = slots.parse().ok()?;
        let mut jobs = [None; 16];
        if slots > jobs.len() {
            return None;
        }
        for line in lines {
            let (slot, id) = line.strip_prefix("slot ")?.split_once(' ')?;
            let pos = slot.parse::<usize>().ok()?.checked_sub(1)?;
            let short = if id == "unknown" {
                *b"unknown     "
            } else if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                id.as_bytes().get(..12)?.try_into().ok()?
            } else {
                return None;
            };
            // An interrupted job can outlive its slot configuration.
            let item = jobs.get_mut(pos)?;
            if item.is_some() {
                return None;
            }
            *item = Some(short);
        }
        Some(Self {
            state,
            slots,
            jobs,
            health: None,
            refresh: None,
        })
    }

    pub fn settings(text: &str) -> Option<Self> {
        let Some((head, tail)) = text.split_once("\nrefresh ") else {
            return Self::diagnostics(text);
        };
        let (token, suite) = tail.strip_suffix('\n')?.split_once(' ')?;
        let mut summary = Self::diagnostics(text.get(..=head.len())?)?;
        if summary.action() != Some(Action::Enable) {
            return None;
        }
        let hex = |s: &str| -> Option<[u8; 64]> {
            s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                .then_some(())?;
            s.as_bytes().try_into().ok()
        };
        summary.refresh = Some(Refresh {
            slots: summary.slots,
            token: hex(token)?,
            suite: hex(suite)?,
        });
        Some(summary)
    }

    pub fn unconfigured(&self) -> bool {
        self.state == State::Disabled && self.slots == 0 && self.count() == 0
    }

    pub fn count(self) -> usize {
        self.jobs.iter().flatten().count()
    }

    pub fn action(&self) -> Option<Action> {
        match self.state {
            State::Enabled | State::Running => Some(Action::Disable),
            State::Disabled if self.slots != 0 && self.count() == 0 => Some(Action::Enable),
            _ => None,
        }
    }
}

fn command(action: Option<Action>) -> Command {
    let op = match action {
        None => "settings",
        Some(Action::Enable) => "enable",
        Some(Action::Disable) => "disable",
    };
    worker(op)
}

fn worker(op: &'static str) -> Command {
    let mut command = Command::new("/bin/td-forge");
    command
        .args(["worker", op])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::null());
    command
}

pub(super) fn update(action: Option<Action>) -> Option<(Summary, bool)> {
    // Read back after failures too, including partial writes or a concurrent change.
    let ok = action.is_none_or(|op| command(Some(op)).status().is_ok_and(|s| s.success()));
    let mut child = command(None).stdout(Stdio::piped()).spawn().ok()?;
    let mut buf = [0; 2048];
    let mut rest = &mut buf[..];
    let read = io::copy(&mut child.stdout.take()?.take(2048), &mut rest);
    child.wait().ok()?.success().then_some(())?;
    let n = usize::try_from(read.ok()?)
        .ok()
        .filter(|n| *n < buf.len())?;
    let text = std::str::from_utf8(buf.get(..n)?).ok()?;
    Some((Summary::settings(text)?, ok))
}

// Only the preconfigured SSH aliases may select transport identities.
fn alias(value: &str) -> bool {
    value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_'))
}

fn absolute(value: &str) -> bool {
    value.starts_with('/') && value.len() > 1 && !value.split('/').any(|part| part == "..")
}

fn source(value: &str) -> bool {
    if absolute(value) {
        return true;
    }
    let pair = if let Some(url) = value
        .strip_prefix("ssh://")
        .or_else(|| value.strip_prefix("https://"))
    {
        url.split_once('/')
    } else {
        value.split_once(':').filter(|(_, p)| !p.starts_with("//"))
    };
    pair.is_some_and(|(host, path)| {
        alias(host)
            && !path.is_empty()
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b'~'))
    })
}

pub(super) type Fields<'a> = [&'a str; 6];
pub(super) type Problem = (usize, &'static str);

pub(super) fn validate(fields: Fields<'_>, refresh: Option<&Refresh>) -> Result<(), Problem> {
    for (i, field) in fields.iter().enumerate() {
        if field.is_empty() || field.trim() != *field {
            return Err((i, "Enter a value without surrounding space."));
        }
        if field.len() > 1024 || !field.bytes().all(|b| (32..=126).contains(&b)) {
            return Err((i, "Use one line of printable ASCII text."));
        }
    }
    let [root, main, dest, host, slots, suite] = fields;
    if !absolute(root) {
        return Err((0, "Use an absolute path to the td checkout."));
    }
    if !source(main) {
        return Err((1, "Use reader:repo.git or an absolute path."));
    }
    let path = std::path::Path::new(dest);
    if !absolute(dest) || dest.len() > 970 || dest.contains(':') || path.starts_with("/tmp") {
        return Err((2, "Use a new absolute path outside /tmp."));
    }
    if path.starts_with(root) || std::path::Path::new(root).starts_with(path) {
        return Err((2, "Keep the cache and checkout separate."));
    }
    if refresh.is_none() && !alias(host) {
        return Err((3, "Use the SSH alias for builder access."));
    }
    if !matches!(slots.parse::<u8>(), Ok(1..=16)) || !slots.bytes().all(|b| b.is_ascii_digit()) {
        return Err((4, "Choose 1 to 16 slots."));
    }
    if suite.len() != 64
        || !suite
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || suite.bytes().all(|b| b == b'0')
    {
        return Err((5, "Use 64 lowercase hex digits for the suite."));
    }
    Ok(())
}

pub(super) fn prepare(fields: Fields<'_>, refresh: Option<&Refresh>) -> Result<Command, Problem> {
    validate(fields, refresh)?;
    let [root, main, dest, host, slots, suite] = fields;
    if let Some(previous) = refresh {
        let token =
            std::str::from_utf8(&previous.token).map_err(|_| (0, "Read the profile again."))?;
        let mut cmd = worker("refresh");
        cmd.args([token, suite, root, main, dest]);
        return Ok(cmd);
    }
    let mut cmd = worker("setup-new");
    cmd.args([
        slots,
        suite,
        root,
        main,
        dest,
        "--connect",
        "/bin/ssh",
        "-T",
        "-oBatchMode=yes",
        host,
        "ready",
    ]);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_path_and_operations_only() {
        for (op, literal) in [
            (None, "settings"),
            (Some(Action::Enable), "enable"),
            (Some(Action::Disable), "disable"),
        ] {
            let cmd = command(op);
            assert_eq!(cmd.get_program(), "/bin/td-forge");
            assert!(cmd.get_args().eq(["worker", literal]));
        }
    }

    #[test]
    fn setup_only_uses_the_fixed_ssh_and_literal_fields() {
        let valid = [
            "/home/test/my checkout",
            "reader:td.git",
            "/builds/test",
            "worker.example",
            "2",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ];
        let cmd = prepare(valid, None).ok();
        let [root, main, dest, host, slots, suite] = valid;
        assert!(cmd.is_some_and(|cmd| cmd.get_program() == "/bin/td-forge"
            && cmd.get_args().eq([
                "worker",
                "setup-new",
                slots,
                suite,
                root,
                main,
                dest,
                "--connect",
                "/bin/ssh",
                "-T",
                "-oBatchMode=yes",
                host,
                "ready"
            ])));
        for (i, bad) in [
            (0, "../td"),
            (0, "/a/../td"),
            (0, "/td\n--connect"),
            (1, "ext::cmd"),
            (1, "-o:td.git"),
            (1, "https://token@example/td.git"),
            (1, "http://example/td.git"),
            (1, "other://example/td.git"),
            (1, "reader:bad;command"),
            (1, "ssh://example"),
            (2, "/tmp/cache"),
            (2, "/home/test/my checkout/cache"),
            (2, "/home/test"),
            (2, "/a:b"),
            (3, "-oUser=nobody"),
            (3, "host -q"),
            (3, "host\ncmd"),
            (4, "0"),
            (4, "17"),
            (5, "abcd"),
        ] {
            let mut fields = valid;
            if let Some(slot) = fields.get_mut(i) {
                *slot = bad;
            }
            assert!(
                matches!(prepare(fields, None),Err((at,_)) if at==i),
                "{bad}"
            );
        }
        for v in [
            "/srv/td.git",
            "ssh://reader/td.git",
            "https://forge.example/td.git",
        ] {
            assert!(source(v));
        }
    }

    #[test]
    fn only_offer_maintenance_for_a_disabled_drained_snapshot() {
        let digest = "1".repeat(64);
        let record = |summary: &str, token: &str| {
            Summary::settings(&format!(
                "{summary}\nhealth offline - 0 0 0 0 0 0 none -\nrefresh {token} {digest}\n"
            ))
        };
        for bad in [
            "enabled 1",
            "running 1",
            "draining 1",
            "preparing 1",
            "disabled 0",
            "disabled 3\nslot 2 unknown",
        ] {
            assert!(record(bad, &digest).is_none());
        }
        for bad in ["short", &"A".repeat(64), &"g".repeat(64)] {
            assert!(record("disabled 1", bad).is_none());
        }
        assert!(record("disabled 1", &digest).is_some_and(|s| s.refresh.is_some()));
    }

    #[test]
    fn actions_follow_the_profile_and_interrupted_work() {
        for (text, op) in [
            ("disabled 0", None),
            ("disabled 2", Some(Action::Enable)),
            ("enabled 2", Some(Action::Disable)),
            ("running 2\nslot 2 unknown", Some(Action::Disable)),
            ("draining 2", None),
            ("preparing 2", None),
            ("disabled 2\nslot 1 unknown", None),
            ("disabled 0\nslot 16 unknown", None),
        ] {
            assert_eq!(Summary::parse(text).and_then(|s| s.action()), op);
        }
        for bad in [
            "enabled 17",
            "held 0",
            "running 2\nslot 0 unknown",
            "disabled 1\nslot 1 unknown\nslot 1 unknown",
            "running 1\nslot 1 invalid",
        ] {
            assert!(Summary::parse(bad).is_none());
        }
    }
}
