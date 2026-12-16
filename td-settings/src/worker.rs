//! The worker owns its settings. This adapter never handles profile contents.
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
    pub slots: usize,
    pub jobs: [Option<[u8; 12]>; 16],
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
        Some(Self { state, slots, jobs })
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
        None => "summary",
        Some(Action::Enable) => "enable",
        Some(Action::Disable) => "disable",
    };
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
    Some((Summary::parse(text)?, ok))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_path_and_operations_only() {
        for (op, literal) in [
            (None, "summary"),
            (Some(Action::Enable), "enable"),
            (Some(Action::Disable), "disable"),
        ] {
            let cmd = command(op);
            assert_eq!(cmd.get_program(), "/bin/td-forge");
            assert!(cmd.get_args().eq(["worker", literal]));
        }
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
