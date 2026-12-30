//! The service loops that wait because the store has no room or no time for
//! them. Each says so in the run directory, which is no part of the disk that
//! the store fills, and `status` and the queue page read it there.
use super::*;
use overrides::Utc;
use std::fs;
use std::time::Duration;
use td_alloc::SmallText;

/// Followed by the service's name.
const FILE: &str = "stalled-";
/// How long a service counts as waiting after it last tried. It tries each
/// minute or at its longer interval, so one that says nothing has ended.
const FRESH: Duration = Duration::from_secs(600);
const LIMIT: u64 = 64;

/// The services that say so. That of a mirror has its name after a colon.
const ROLES: &[&str] = &["check-queue", "prepare-live"];
const MIRROR: &str = "publish-live:";
/// The result of a check that ended, followed by a colon and its job.
pub(super) const RESULT: &str = "check-result";

type Name = SmallText<96>;

/// Whether a file is of one of them: the names are written as they are.
fn known(service: &str) -> bool {
    if let Some(name) = service.strip_prefix(MIRROR) {
        return mirror::check_name(name).is_ok();
    }
    match service.split_once(':') {
        Some((RESULT, job)) => Id::from_hex(Format::Sha256, job).is_some(),
        _ => ROLES.contains(&service),
    }
}

fn word(why: Passing) -> &'static str {
    match why {
        Passing::Room => "room",
        Passing::Busy => "busy",
    }
}

/// What a service loop says of itself, after each pass.
pub(super) struct Service {
    file: Option<Name>,
    since_ms: Option<u64>,
    /// No file is left, not even of the process before this one.
    clear: bool,
}

impl Service {
    pub(super) fn new(role: &str, name: Option<&str>) -> Self {
        let mut buf = [0; 96];
        let file = match name {
            None => format_into(&mut buf, format_args!("{FILE}{role}")),
            Some(name) => format_into(&mut buf, format_args!("{FILE}{role}:{name}")),
        };
        Self {
            file: file.ok().and_then(SmallText::copy),
            since_ms: None,
            clear: false,
        }
    }

    /// Why the store refused the pass, if it did. Nothing depends on this
    /// but what people read, so a failure is no more than that.
    pub(super) fn tell(&mut self, why: Option<Passing>) {
        let Some(file) = &self.file else {
            return;
        };
        let Some(why) = why else {
            self.since_ms = None;
            self.clear = self.clear
                || restart::at(file.as_str(), |path| match fs::remove_file(path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                })
                .is_ok();
            return;
        };
        self.clear = false;
        let since = *self.since_ms.get_or_insert_with(checks::timestamp_ms);
        let mut buf = [0; LIMIT as usize];
        if let Ok(text) = format_into(&mut buf, format_args!("{} {since}\n", word(why))) {
            let _ = restart::write(file.as_str(), text.as_bytes());
        }
    }
}

/// A service that waits.
pub(super) struct Wait {
    service: Name,
    why: Passing,
    since_ms: u64,
    tried_ms: u64,
}

fn parse(text: &str) -> Option<(Passing, u64)> {
    let (why, since) = text.strip_suffix('\n')?.split_once(' ')?;
    let why = [Passing::Room, Passing::Busy]
        .into_iter()
        .find(|w| word(*w) == why)?;
    Some((why, since.parse().ok()?))
}

/// The services that wait now, by name.
pub(super) fn all(admission: &impl Reservations) -> Result<Vec<Wait>, Failure> {
    let mut all = Vec::new();
    let run = std::env::var_os("TD_FORGE_RUN").ok_or(Failure::Config)?;
    for entry in fs::read_dir(run)? {
        let entry = entry?;
        let file = entry.file_name();
        let service = file.to_str().and_then(|file| file.strip_prefix(FILE));
        let Some(service) = service.filter(|s| known(s)).and_then(Name::copy) else {
            continue;
        };
        // It may go meanwhile.
        let Ok(tried) = entry.metadata().and_then(|meta| meta.modified()) else {
            continue;
        };
        let Ok(text) = td_fs::read_bounded_real_file(&entry.path(), "service note", LIMIT) else {
            continue;
        };
        let said = std::str::from_utf8(&text).ok().and_then(parse);
        let fresh = tried.elapsed().unwrap_or_default() <= FRESH;
        let Some((why, since_ms)) = said.filter(|_| fresh) else {
            continue;
        };
        let tried = tried.duration_since(std::time::UNIX_EPOCH);
        let wait = Wait {
            service,
            why,
            since_ms,
            tried_ms: tried.map_or(0, |t| u64::try_from(t.as_millis()).unwrap_or(0)),
        };
        td_alloc::push_in(admission, &mut all, wait).map_err(|_| refs::Error::Allocation)?;
    }
    all.sort_unstable_by(|a, b| a.service.as_str().cmp(b.service.as_str()));
    Ok(all)
}

/// For a person, or with `{:#}` for a program.
impl std::fmt::Display for Wait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (service, why) = (self.service.as_str(), self.why);
        let (since, tried) = (Utc(self.since_ms), Utc(self.tried_ms));
        if f.alternate() {
            let why = word(why);
            return write!(f, "{service} {why} since {since:#} tried {tried:#}");
        }
        write!(
            f,
            "{service} waits since {since}, as {why}. It last tried at {tried}, and goes on by itself."
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_note_is_exactly_what_a_service_writes() {
        assert_eq!(parse("room 7\n"), Some((Passing::Room, 7)));
        assert_eq!(parse("busy 7\n"), Some((Passing::Busy, 7)));
        for text in [
            "",
            "room 7",
            "room\n",
            "full 7\n",
            "room -7\n",
            "room 7 8\n",
        ] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_service_has_a_name_that_can_be_written_anywhere() {
        for name in ["prepare-live", "check-queue", "publish-live:primary"] {
            assert!(known(name), "{name}");
        }
        assert!(known(&format!("check-result:{}", "a1".repeat(32))));
        for name in [
            "",
            "publish-live",
            "publish-live:",
            "publish-live:<b>",
            "publish-live:a b",
            "publish-live:a\nupdate",
            "check-result",
            "check-result:",
            "check-result:a1",
            "<b>",
            "other",
        ] {
            assert!(!known(name), "{name}");
        }
    }

    #[test]
    fn a_wait_is_words_for_a_program_and_a_sentence_for_a_person() {
        let wait = Wait {
            service: Name::copy("publish-live:primary").unwrap(),
            why: Passing::Room,
            since_ms: 0,
            tried_ms: 60_000,
        };
        assert_eq!(
            format!("{wait:#}"),
            "publish-live:primary room since 1970-01-01T00:00Z tried 1970-01-01T00:01Z"
        );
        assert_eq!(
            wait.to_string(),
            "publish-live:primary waits since 1970-01-01 00:00 UTC, as the forge's store has no room now. It last tried at 1970-01-01 00:01 UTC, and goes on by itself."
        );
    }
}
