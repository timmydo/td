//! What the compositor's control socket answers (td-compositor/DESIGN.md
//! §15, "Application requests"): the status line, and a status's body,
//! read as untrusted bounded text. Pure.

use td_std::prelude::*;

pub use crate::flathub_app::{
    Admitted, CacheStatus, DeployStatus, GenerationStatus, Part, Progress, Refusal, Stage, Status,
};

/// Presentation shared by application and runtime records. Runtime
/// generations have no application payload; the wire records stay distinct.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewStatus {
    pub name: String,
    pub cache: Option<ViewCache>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewCache {
    pub current: Option<ViewGeneration>,
    pub previous: Option<ViewGeneration>,
    pub checked: Option<u64>,
    pub refused: Option<Refusal>,
    pub progress: Option<Progress>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewGeneration {
    pub generation: u64,
    pub serves: bool,
    pub application: Option<DeployStatus>,
    pub runtime: DeployStatus,
}

impl ViewStatus {
    fn parse(name: &str, text: &str) -> Result<Self, String> {
        if crate::flathub_app::flathub_runtime(name).is_some() {
            let status = crate::flathub_app::RuntimeStatus::parse(text)?;
            let generation = |g: crate::flathub_app::RuntimeGenerationStatus| ViewGeneration {
                generation: g.generation,
                serves: g.serves,
                application: None,
                runtime: g.runtime,
            };
            Ok(Self {
                name: status.name,
                cache: Some(ViewCache {
                    current: status.current.map(generation),
                    previous: status.previous.map(generation),
                    checked: status.checked,
                    refused: status.refused,
                    progress: status.progress,
                }),
            })
        } else {
            let status = Status::parse(text)?;
            let generation = |g: GenerationStatus| ViewGeneration {
                generation: g.generation,
                serves: g.serves,
                application: Some(g.application),
                runtime: g.runtime,
            };
            Ok(Self {
                name: status.name,
                cache: status.cache.map(|cache| ViewCache {
                    current: cache.current.map(generation),
                    previous: cache.previous.map(generation),
                    checked: cache.checked,
                    refused: cache.refused,
                    progress: cache.progress,
                }),
            })
        }
    }
}

/// Why a request got no `ok`, and whether that says root did not act on
/// it: an `error` answer or a request never written does; an
/// `unavailable` answer, or a conversation cut after the request was
/// written, does not (td-compositor/DESIGN.md §15).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    pub reason: String,
    pub definite: bool,
}

/// The most of an answer td-software reads: a status's three lines and
/// td-app's 4 KiB record, with room.
pub const MAX_ANSWER_BYTES: usize = 8192;

/// An operation root runs as the application's account.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Install,
    Update,
    Remove,
    DeleteData,
}

const OPERATIONS: &[(Operation, &str)] = &[
    (Operation::Install, "install"),
    (Operation::Update, "update"),
    (Operation::Remove, "remove"),
    (Operation::DeleteData, "delete-data"),
];

impl Operation {
    /// The control socket's verb.
    pub fn word(self) -> &'static str {
        OPERATIONS
            .iter()
            .find(|(operation, _)| *operation == self)
            .map_or("install", |(_, word)| word)
    }

    fn parse(word: &str) -> Option<Self> {
        OPERATIONS
            .iter()
            .find(|(_, known)| *known == word)
            .map(|(operation, _)| *operation)
    }

    /// What it is doing, for a sentence: "Installing".
    pub fn doing(self) -> &'static str {
        match self {
            Self::Install => "Installing",
            Self::Update => "Checking for an update to",
            Self::Remove => "Removing",
            Self::DeleteData => "Deleting the data of",
        }
    }

    /// Its name as a noun: "install".
    pub fn noun(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Update => "check",
            Self::Remove => "removal",
            Self::DeleteData => "data deletion",
        }
    }
}

/// What root last read of the application's status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Record {
    /// No read has finished yet.
    Unread,
    /// Read after the last operation ended.
    Current(ViewStatus),
    /// Read before the last operation ended; a new read is under way.
    Older(ViewStatus),
    /// The last read failed.
    Failed,
}

/// One status answer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    /// What root runs on the application now.
    pub operation: Option<Operation>,
    /// The last operation that ended, and its refusal when it failed.
    pub last: Option<(Operation, Option<String>)>,
    pub record: Record,
}

/// How often a Flathub application's status is asked: while something
/// changes the cache, while nothing does, when root's record says the
/// image ships it after all, and after a failure. One the registry does
/// not declare from Flathub is never asked: the image ships it.
pub const POLL_ACTIVE_MS: u64 = 1000;
pub const POLL_IDLE_MS: u64 = 15_000;
pub const POLL_IMAGE_MS: u64 = 60_000;
pub const POLL_RETRY_MS: u64 = 5_000;

/// One outstanding request per application. Refreshes during a read coalesce.
#[derive(Default)]
pub struct Poll {
    asking: bool,
    next: u64,
    last: u64,
    again: bool,
}

impl Poll {
    pub fn asking(&self) -> bool {
        self.asking
    }

    pub fn begin(&mut self, now: u64, cached: bool, active_runtime: bool) -> bool {
        if active_runtime {
            self.next = self.next.min(self.last.saturating_add(POLL_ACTIVE_MS));
        }
        if !cached || self.asking || now < self.next {
            return false;
        }
        self.asking = true;
        self.last = now;
        true
    }

    pub fn refresh(&mut self) {
        self.next = 0;
        self.again = self.asking;
    }

    pub fn schedule(&mut self, now: u64) {
        self.next = now;
    }

    pub fn finish(&mut self, now: u64, snapshot: Option<&Snapshot>, pending: bool) {
        self.asking = false;
        let again = core::mem::take(&mut self.again);
        self.next = match snapshot {
            Some(snapshot) => snapshot.next_poll(now, again, pending),
            None => now.saturating_add(POLL_RETRY_MS),
        };
    }
}

impl Snapshot {
    /// Next successful status deadline in the caller's millisecond clock.
    pub fn next_poll(&self, now: u64, again: bool, pending: bool) -> u64 {
        let delay = if again {
            0
        } else if self.busy()
            || pending
            || matches!(
                self.record,
                Record::Unread | Record::Older(_) | Record::Failed
            )
        {
            POLL_ACTIVE_MS
        } else if matches!(&self.record, Record::Current(status) if status.cache.is_none()) {
            POLL_IMAGE_MS
        } else {
            POLL_IDLE_MS
        };
        now.saturating_add(delay)
    }

    /// The record, current or older.
    pub fn status(&self) -> Option<&ViewStatus> {
        match &self.record {
            Record::Current(status) | Record::Older(status) => Some(status),
            Record::Unread | Record::Failed => None,
        }
    }

    /// The cache, for a Flathub application's record.
    pub fn cache(&self) -> Option<&ViewCache> {
        self.status()?.cache.as_ref()
    }

    /// Whether anything is changing the cache: root's operation, or a
    /// writer td-app's lock shows, which another path may have started.
    pub fn busy(&self) -> bool {
        self.operation.is_some() || self.cache().is_some_and(|cache| cache.progress.is_some())
    }
}

/// A reason as the window shows one: no control characters, at most 200
/// characters.
pub fn shown(reason: &str) -> String {
    reason
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(200)
        .collect()
}

/// The body of an `ok` answer, or what a refusal said: an `error` is
/// definite, an `unavailable` not (td-compositor/DESIGN.md §15).
pub fn answer(text: &str) -> Result<&str, Failure> {
    let unknown = |reason: &str| Failure {
        reason: reason.to_string(),
        definite: false,
    };
    let (status, body) = text
        .split_once('\n')
        .ok_or_else(|| unknown("the compositor's answer was cut short"))?;
    if status == "ok" {
        return Ok(body);
    }
    if let Some(reason) = status.strip_prefix("error ") {
        return Err(Failure {
            reason: shown(reason),
            definite: true,
        });
    }
    if let Some(reason) = status.strip_prefix("unavailable ") {
        return Err(unknown(&shown(reason)));
    }
    Err(unknown("the compositor's answer has no status"))
}

fn field<'a>(line: Option<&'a str>, key: &str) -> Result<&'a str, String> {
    line.and_then(|line| line.strip_prefix(key))
        .and_then(|rest| rest.strip_prefix('='))
        .ok_or_else(|| format!("the status has no {key}= line"))
}

/// A status's body for `name`: the three lines, then td-app's record,
/// which must name `name`.
pub fn parse(name: &str, body: &str) -> Result<Snapshot, String> {
    if body.len() > MAX_ANSWER_BYTES {
        return Err("the status is too large".into());
    }
    let mut lines = body.splitn(4, '\n');
    let operation = match field(lines.next(), "operation")? {
        "none" => None,
        word => Some(Operation::parse(word).ok_or("the status names no operation")?),
    };
    let last = match field(lines.next(), "last")? {
        "none" => None,
        line => {
            let mut parts = line.splitn(3, '\t');
            let verb = parts
                .next()
                .and_then(Operation::parse)
                .ok_or("the status's last operation is malformed")?;
            match (parts.next(), parts.next()) {
                (Some("ok"), None) => Some((verb, None)),
                (Some("failed"), Some(reason)) if !reason.is_empty() => {
                    Some((verb, Some(shown(reason))))
                }
                _ => return Err("the status's last operation is malformed".into()),
            }
        }
    };
    let state = field(lines.next(), "record")?;
    let record = lines.next().unwrap_or_default();
    let read = |record: &str| -> Result<ViewStatus, String> {
        let status = ViewStatus::parse(name, record)?;
        if status.name != name {
            return Err("the status is another application's".into());
        }
        Ok(status)
    };
    let record = match (state, record) {
        ("unread", "") => Record::Unread,
        ("failed", "") => Record::Failed,
        ("current", record) => Record::Current(read(record)?),
        ("older", record) => Record::Older(read(record)?),
        _ => return Err("the status's record is malformed".into()),
    };
    Ok(Snapshot {
        operation,
        last,
        record,
    })
}

/// Wrap details on ASCII spaces, splitting longer words at scalar
/// boundaries. Stop scanning when the visible rows are full.
pub fn wrap(mut text: &str, columns: usize) -> impl Iterator<Item = &str> {
    let columns = columns.max(1);
    core::iter::from_fn(move || {
        text = text.trim_start_matches(' ');
        if text.is_empty() {
            return None;
        }
        let end = match text.char_indices().nth(columns) {
            None => text.len(),
            Some((i, ' ')) => i,
            Some((i, _)) => text.get(..i)?.rfind(' ').unwrap_or(i),
        };
        let (line, rest) = text.split_at_checked(end)?;
        text = rest;
        Some(line)
    })
}

#[cfg(test)]
mod poll_tests {
    use super::*;
    #[test]
    fn detail_rows_preserve_internal_spaces_and_split_long_words() {
        assert!(wrap("  a  b ccccé", 4).eq(["a  b", "cccc", "é"]));
        assert!(wrap("éßa  b ", 0).eq(["é", "ß", "a", "b"]));
        assert!(wrap("a   b ", 3).eq(["a  ", "b "]));
        assert_eq!(wrap("   ", 3).next(), None);
    }
    #[test]
    fn requests_never_overlap_and_runtime_demand_shortens_a_retry() {
        let mut poll = Poll::default();
        assert!(!poll.begin(10, false, true));
        assert!(poll.begin(10, true, false));
        poll.refresh();
        assert!(!poll.begin(11, true, true));
        poll.finish(11, None, false);
        assert!(!poll.begin(10 + POLL_ACTIVE_MS, true, false));
        assert!(poll.begin(10 + POLL_ACTIVE_MS, true, true));
        poll.finish(u64::MAX - 1, None, false);
        assert!(!poll.begin(u64::MAX - 1, true, false));
        assert!(poll.begin(u64::MAX, true, false));
    }

    #[test]
    fn an_explicit_refresh_takes_priority_and_deadlines_saturate() {
        let snapshot = Snapshot {
            operation: None,
            last: None,
            record: Record::Current(ViewStatus {
                name: String::new(),
                cache: None,
            }),
        };
        assert_eq!(snapshot.next_poll(42, false, false), 42 + POLL_IMAGE_MS);
        assert_eq!(snapshot.next_poll(42, false, true), 42 + POLL_ACTIVE_MS);
        assert_eq!(snapshot.next_poll(42, true, true), 42);
        assert_eq!(snapshot.next_poll(u64::MAX - 1, false, false), u64::MAX);
    }
}
