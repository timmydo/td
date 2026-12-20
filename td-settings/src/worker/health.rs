//! Bounded desktop view of the worker's current session.
use super::{State, Summary};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Link {
    Connecting,
    Idle,
    Busy,
    Stale,
    Offline,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Age(u64);

impl fmt::Display for Age {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            s @ 0..=59 => write!(f, "{s}s"),
            s @ 60..=3599 => write!(f, "{}m", s / 60),
            s @ 3600..=86399 => write!(f, "{}h", s / 3600),
            s if s / 86400 < 10000 => write!(f, "{}d", s / 86400),
            _ => f.write_str("9999d+"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Health {
    pub link: Link,
    pub contact: Option<Age>,
    pub active: u8,
    pub idle: u8,
    pub blocked: u8,
    pub completed: u64,
    pub failed: u64,
    pub uptime: Age,
    pub issue: Option<(&'static str, Age)>,
}

impl Summary {
    pub(crate) fn diagnostics(text: &str) -> Option<Self> {
        let (summary, line) = text.strip_suffix('\n')?.rsplit_once('\n')?;
        let mut summary = Self::parse(summary)?;
        if !matches!(summary.state, State::Running | State::Draining) {
            return (line == "health offline - 0 0 0 0 0 0 none -").then_some(summary);
        }
        let mut words = line.strip_prefix("health ")?.split(' ');
        let link = match words.next()? {
            "connecting" => Link::Connecting,
            "idle" => Link::Idle,
            "busy" => Link::Busy,
            "stale" => Link::Stale,
            "offline" => Link::Offline,
            "unavailable" => Link::Unavailable,
            _ => return None,
        };
        let last = words.next()?;
        let active: u8 = words.next()?.parse().ok()?;
        let idle: u8 = words.next()?.parse().ok()?;
        let blocked: u8 = words.next()?.parse().ok()?;
        let completed = words.next()?.parse().ok()?;
        let failed = words.next()?.parse().ok()?;
        let uptime = Age(words.next()?.parse().ok()?);
        let age = |text: &str| {
            let value = text.parse::<u64>().ok()?;
            (value <= uptime.0).then_some(Age(value))
        };
        let contact = if last == "-" { None } else { Some(age(last)?) };
        let reason = match words.next()? {
            "none" => None,
            "transport" => Some("connection"),
            "protocol" => Some("protocol"),
            "assignment" => Some("assignment"),
            "check" => Some("check"),
            "local" => Some("local worker"),
            "interrupted" => Some("interruption"),
            "settled" => Some("job ended on the forge"),
            _ => return None,
        };
        let issue = match (reason, words.next()?) {
            (None, "-") => None,
            (Some(label), when) => Some((label, age(when)?)),
            _ => return None,
        };
        if words.next().is_some()
            || usize::from(active) + usize::from(idle) + usize::from(blocked) > summary.slots
            || failed > completed
            || (link == Link::Busy) != (active != 0)
            || (link == Link::Idle) != (active == 0 && idle > 0)
            || (idle > 0 && contact?.0 > 15)
            || (contact.is_none() && (link == Link::Stale || completed > 0))
        {
            return None;
        }
        summary.health = Some(Health {
            link,
            contact,
            active,
            idle,
            blocked,
            completed,
            failed,
            uptime,
            issue,
        });
        Some(summary)
    }
}
