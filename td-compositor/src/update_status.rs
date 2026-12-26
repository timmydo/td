//! What the status bar says of a system update, from the two records the
//! administration service keeps for it (td-update/ADMIN.md, "The bar's
//! records"). The words are this module's; a record only selects them.

use std::fmt;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// Both records are exactly this long; any other length is no record.
const RECORD: usize = 65;
/// How long a running job's record may stay unchanged: four of its beats.
const SILENT: Duration = Duration::from_secs(60);

/// What the service says its newest job is doing or how it ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Queued,
    Fetching,
    Downloading,
    Verifying,
    Building,
    Installing,
    RollingBack,
    Restarting,
    RolledBack,
    Failed,
    RollbackFailed,
    RebootFailed,
}

impl Step {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "queued" => Self::Queued,
            "fetching" => Self::Fetching,
            "downloading" => Self::Downloading,
            "verifying" => Self::Verifying,
            "building" => Self::Building,
            "installing" => Self::Installing,
            "rolling-back" => Self::RollingBack,
            "restarting" => Self::Restarting,
            "rolled-back" => Self::RolledBack,
            "failed" => Self::Failed,
            "rollback-failed" => Self::RollbackFailed,
            "reboot-failed" => Self::RebootFailed,
            _ => return None,
        })
    }

    /// What a running job is doing, or `None` for one that is not running.
    fn doing(self) -> Option<&'static str> {
        match self {
            Self::Queued => Some("QUEUED"),
            Self::Fetching => Some("FETCHING"),
            Self::Downloading => Some("DOWNLOADING"),
            Self::Verifying => Some("VERIFYING"),
            Self::Building => Some("BUILDING"),
            Self::Installing => Some("INSTALLING"),
            Self::RollingBack => Some("ROLLING BACK"),
            Self::Restarting
            | Self::RolledBack
            | Self::Failed
            | Self::RollbackFailed
            | Self::RebootFailed => None,
        }
    }
}

/// The `job` record: `STEP START reboot|stay BEAT`, each field padded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Record {
    step: Step,
    /// The machine's uptime, in seconds, when the job started.
    start: u64,
    reboots: bool,
    beat: u64,
}

impl Record {
    fn parse(bytes: &[u8; RECORD]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
        let field = |from: usize, to: usize| text.get(from..to);
        if [15, 36, 43]
            .iter()
            .any(|&at| text.as_bytes().get(at) != Some(&b' '))
        {
            return None;
        }
        let number = |digits: &str| {
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| digits.parse().ok())?
        };
        Some(Self {
            step: Step::parse(field(0, 15)?.trim_end_matches(' '))?,
            start: number(field(16, 36)?)?,
            reboots: match field(37, 43)? {
                "reboot" => true,
                "stay  " => false,
                _ => return None,
            },
            beat: number(field(44, 64)?)?,
        })
    }
}

/// Where the records are, and td-boot's choice of the next boot.
pub struct Files<'a> {
    pub job: &'a Path,
    pub ready: &'a Path,
    pub selector: &'a Path,
}

/// A record as it was found: whole, not one, or not there.
enum Found {
    Whole([u8; RECORD]),
    Broken,
    Absent,
}

fn read(path: &Path) -> Found {
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800) // O_NOFOLLOW | O_NONBLOCK
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Found::Absent,
        Err(_) => return Found::Broken,
    };
    // One byte more than a record, so a longer file is not taken for one.
    let mut bytes = [0; RECORD + 1];
    match (file.read(&mut bytes), bytes.first_chunk()) {
        (Ok(RECORD), Some(record)) => Found::Whole(*record),
        _ => Found::Broken,
    }
}

/// Whether the installed deployment the service says awaits its first boot
/// is still the one the next boot takes. The selector decides: a rollback or
/// a newer installation moves it before the record can follow.
fn ready(files: &Files) -> bool {
    let Found::Whole(record) = read(files.ready) else {
        return false;
    };
    let Some((id, b"\n")) = record.split_at_checked(RECORD - 1) else {
        return false;
    };
    id.iter()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && std::fs::read_link(files.selector).is_ok_and(|target| {
            target
                .as_os_str()
                .as_bytes()
                .strip_prefix(b"../deployments/")
                == Some(id)
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Job {
    /// Running, for so many seconds where the machine's uptime is known.
    Running {
        step: Step,
        doing: &'static str,
        seconds: Option<u64>,
        reboots: bool,
    },
    Ended(Step),
    /// One was running and its record stopped changing or making sense.
    Unknown,
}

/// What the bar shows of updates; there is one only when it shows something.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Update {
    ready: bool,
    job: Option<Job>,
}

/// The sampler's memory of the running job's record: what it last read, and
/// when that last changed. The clock is this process's own, so a suspend
/// does not make a live service look silent.
#[derive(Default)]
pub struct Watch {
    running: Option<(Record, Instant)>,
}

impl Watch {
    pub fn sample(&mut self, files: &Files, uptime: Option<u64>, now: Instant) -> Option<Update> {
        let update = Update {
            job: self.job(files.job, uptime, now),
            ready: ready(files),
        };
        (update.ready || update.job.is_some()).then_some(update)
    }

    fn job(&mut self, path: &Path, uptime: Option<u64>, now: Instant) -> Option<Job> {
        let record = match read(path) {
            Found::Absent => {
                self.running = None;
                return None;
            }
            Found::Broken => None,
            Found::Whole(bytes) => Record::parse(&bytes),
        };
        let Some(record) = record else {
            // Nonsense says nothing by itself, only that a job this process
            // saw running can no longer be followed.
            return self.running.map(|_| Job::Unknown);
        };
        let Some(doing) = record.step.doing() else {
            self.running = None;
            return Some(Job::Ended(record.step));
        };
        let since = match self.running {
            Some((last, since)) if last == record => since,
            _ => now,
        };
        self.running = Some((record, since));
        if now.saturating_duration_since(since) >= SILENT {
            return Some(Job::Unknown);
        }
        Some(Job::Running {
            step: record.step,
            doing,
            seconds: uptime.map(|uptime| uptime.saturating_sub(record.start)),
            reboots: record.reboots,
        })
    }
}

/// An update's words: whole, or without what follows the state itself.
pub struct Words {
    pub update: Update,
    pub short: bool,
}

/// A space and the time since the job's start, `M:SS` or `H:MM:SS`.
struct Elapsed(Option<u64>);

impl fmt::Display for Elapsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(seconds) = self.0 else {
            return Ok(());
        };
        let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
        if hours > 0 {
            write!(f, " {hours}:{minutes:02}:{seconds:02}")
        } else {
            write!(f, " {minutes}:{seconds:02}")
        }
    }
}

impl fmt::Display for Words {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let will_reboot = |reboots| if reboots { ", WILL REBOOT" } else { "" };
        let (state, detail) = match (self.update.ready, self.update.job) {
            // A rollback and a restart under way outweigh a waiting update.
            (
                _,
                Some(Job::Running {
                    step: Step::RollingBack,
                    doing,
                    seconds,
                    reboots,
                }),
            ) => {
                write!(f, "{doing}{}", Elapsed(seconds))?;
                ("", will_reboot(reboots))
            }
            (_, Some(Job::Ended(Step::Restarting))) => ("UPDATE INSTALLED, REBOOTING", ""),
            (_, Some(Job::Ended(Step::RolledBack))) => ("ROLLED BACK, REBOOTING", ""),
            (true, job) => {
                f.write_str("UPDATE READY: REBOOT")?;
                match job {
                    Some(Job::Running {
                        doing,
                        seconds,
                        reboots,
                        ..
                    }) if !self.short => {
                        let reboot = will_reboot(reboots);
                        return write!(f, " (NEXT: {doing}{}{reboot})", Elapsed(seconds));
                    }
                    Some(Job::Ended(Step::RollbackFailed)) => {
                        ("", " (ROLLBACK FAILED: TD-ADMIN LOGS)")
                    }
                    Some(Job::Ended(Step::Failed)) => ("", " (NEXT FAILED: TD-ADMIN LOGS)"),
                    Some(Job::Unknown) => ("", " (NEXT: STATUS UNKNOWN)"),
                    // The restart that failed is the one the words ask for.
                    _ => ("", ""),
                }
            }
            (
                false,
                Some(Job::Running {
                    doing,
                    seconds,
                    reboots,
                    ..
                }),
            ) => {
                write!(f, "UPDATE {doing}{}", Elapsed(seconds))?;
                ("", will_reboot(reboots))
            }
            (false, Some(Job::Ended(Step::RollbackFailed))) => {
                ("ROLLBACK FAILED", ": TD-ADMIN LOGS")
            }
            (false, Some(Job::Ended(Step::RebootFailed))) => ("REBOOT FAILED", ": TD-ADMIN LOGS"),
            (false, Some(Job::Ended(_))) => ("UPDATE FAILED", ": TD-ADMIN LOGS"),
            (false, Some(Job::Unknown)) => ("UPDATE STATUS UNKNOWN", ": TD-ADMIN STATUS"),
            (false, None) => return Ok(()),
        };
        f.write_str(state)?;
        f.write_str(if self.short { "" } else { detail })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    const FIRST: &str = "7a09a8c734d4b3c17f528e8efad3923a101ad31eed035c807f484e521d2cd481";
    const SECOND: &str = "3fa1667e7de0276b11f61fe44554e76427f58b485684507748f815f40d458a3b";

    /// The service's directory and td-boot's selector.
    pub(crate) struct Records(crate::temp_dir::TempDir);

    impl Records {
        pub(crate) fn new() -> Self {
            let root = crate::temp_dir::TempDir::new("td-bar-update").unwrap();
            fs::create_dir(root.path().join("status")).unwrap();
            Self(root)
        }

        pub(crate) fn directory(&self) -> std::path::PathBuf {
            self.0.path().join("status")
        }

        pub(crate) fn selector(&self) -> std::path::PathBuf {
            self.0.path().join("current")
        }

        fn write(&self, name: &str, bytes: impl AsRef<[u8]>) {
            // By rename, as the service writes.
            let next = self.0.path().join("next");
            fs::write(&next, bytes).unwrap();
            fs::rename(next, self.directory().join(name)).unwrap();
        }

        pub(crate) fn job(&self, step: &str, start: u64, reboots: bool, beat: u64) {
            let reboots = if reboots { "reboot" } else { "stay" };
            self.write(
                "job",
                format!("{step:<15} {start:020} {reboots:<6} {beat:020}\n"),
            );
        }

        fn remove(&self, name: &str) {
            fs::remove_file(self.directory().join(name)).unwrap();
        }

        pub(crate) fn ready(&self, id: &str) {
            self.write("ready", format!("{id}\n"));
        }

        fn select(&self, id: &str) {
            let _ = fs::remove_file(self.selector());
            symlink(format!("../deployments/{id}"), self.selector()).unwrap();
        }

        /// An installed update the next boot takes.
        pub(crate) fn install(&self) {
            self.ready(FIRST);
            self.select(FIRST);
        }

        pub(crate) fn sample(
            &self,
            watch: &mut Watch,
            uptime: Option<u64>,
            now: Instant,
        ) -> Option<Update> {
            watch.sample(
                &Files {
                    job: &self.directory().join("job"),
                    ready: &self.directory().join("ready"),
                    selector: &self.selector(),
                },
                uptime,
                now,
            )
        }

        /// The bar's words, whole and short, for a compositor just started.
        fn words(&self, uptime: u64) -> Option<(String, String)> {
            let update = self.sample(&mut Watch::default(), Some(uptime), Instant::now())?;
            let words = |short| Words { update, short }.to_string();
            for text in [words(false), words(true)] {
                assert!(text.chars().all(crate::text::covered), "{text}");
            }
            Some((words(false), words(true)))
        }
    }

    /// Every state of a job, with no update waiting and with one, in
    /// characters the pinned font has.
    #[test]
    fn each_job_and_deployment_has_its_words() {
        let table: &[(&str, bool, &str, &str)] = &[
            ("queued", false, "UPDATE QUEUED 41:07", "QUEUED 41:07"),
            ("fetching", false, "UPDATE FETCHING 41:07", "FETCHING 41:07"),
            (
                "downloading",
                false,
                "UPDATE DOWNLOADING 41:07",
                "DOWNLOADING 41:07",
            ),
            (
                "verifying",
                false,
                "UPDATE VERIFYING 41:07",
                "VERIFYING 41:07",
            ),
            ("building", false, "UPDATE BUILDING 41:07", "BUILDING 41:07"),
            (
                "installing",
                false,
                "UPDATE INSTALLING 41:07",
                "INSTALLING 41:07",
            ),
        ];
        for &(step, reboots, alone, next) in table {
            let records = Records::new();
            records.job(step, 1000, reboots, 3);
            assert_eq!(records.words(3467), Some((alone.into(), alone.into())));
            records.install();
            assert_eq!(
                records.words(3467),
                Some((
                    format!("UPDATE READY: REBOOT (NEXT: {next})"),
                    "UPDATE READY: REBOOT".into()
                ))
            );
            // The job's own reboot is said, and is what a short form drops.
            records.job(step, 1000, true, 3);
            assert_eq!(
                records.words(3467).unwrap().0,
                format!("UPDATE READY: REBOOT (NEXT: {next}, WILL REBOOT)")
            );
            records.remove("ready");
            assert_eq!(
                records.words(3467),
                Some((format!("{alone}, WILL REBOOT"), alone.into()))
            );
        }
        for (step, reboots, alone, short, waiting) in [
            (
                "restarting",
                true,
                "UPDATE INSTALLED, REBOOTING",
                "UPDATE INSTALLED, REBOOTING",
                "UPDATE INSTALLED, REBOOTING",
            ),
            (
                "rolling-back",
                false,
                "ROLLING BACK 41:07",
                "ROLLING BACK 41:07",
                "ROLLING BACK 41:07",
            ),
            (
                "rolling-back",
                true,
                "ROLLING BACK 41:07, WILL REBOOT",
                "ROLLING BACK 41:07",
                "ROLLING BACK 41:07, WILL REBOOT",
            ),
            (
                "rolled-back",
                true,
                "ROLLED BACK, REBOOTING",
                "ROLLED BACK, REBOOTING",
                "ROLLED BACK, REBOOTING",
            ),
            (
                "failed",
                false,
                "UPDATE FAILED: TD-ADMIN LOGS",
                "UPDATE FAILED",
                "UPDATE READY: REBOOT (NEXT FAILED: TD-ADMIN LOGS)",
            ),
            (
                "rollback-failed",
                false,
                "ROLLBACK FAILED: TD-ADMIN LOGS",
                "ROLLBACK FAILED",
                "UPDATE READY: REBOOT (ROLLBACK FAILED: TD-ADMIN LOGS)",
            ),
            (
                "reboot-failed",
                true,
                "REBOOT FAILED: TD-ADMIN LOGS",
                "REBOOT FAILED",
                "UPDATE READY: REBOOT",
            ),
        ] {
            let records = Records::new();
            records.job(step, 1000, reboots, 3);
            assert_eq!(records.words(3467), Some((alone.into(), short.into())));
            records.install();
            assert_eq!(records.words(3467).unwrap().0, waiting);
        }
        let records = Records::new();
        assert_eq!(records.words(3467), None);
        records.install();
        let ready = "UPDATE READY: REBOOT".to_string();
        assert_eq!(records.words(3467), Some((ready.clone(), ready)));
    }

    #[test]
    fn the_time_runs_since_the_job_started() {
        let records = Records::new();
        records.job("building", 1000, false, 0);
        for (uptime, shown) in [
            (1000, "UPDATE BUILDING 0:00"),
            (1059, "UPDATE BUILDING 0:59"),
            (4599, "UPDATE BUILDING 59:59"),
            (4600, "UPDATE BUILDING 1:00:00"),
            (1000 + 36_061, "UPDATE BUILDING 10:01:01"),
            // A start the uptime has not reached is no time at all.
            (10, "UPDATE BUILDING 0:00"),
        ] {
            assert_eq!(records.words(uptime).unwrap().0, shown);
        }
        // An unreadable uptime leaves the time out rather than inventing one.
        let update = records
            .sample(&mut Watch::default(), None, Instant::now())
            .unwrap();
        let words = Words {
            update,
            short: false,
        };
        assert_eq!(words.to_string(), "UPDATE BUILDING");
    }

    /// Only the deployment the next boot takes is ready: not one a newer
    /// installation replaced or a rollback passed over, before or after the
    /// service rewrites its record.
    #[test]
    fn ready_follows_the_selector_and_never_the_record_alone() {
        let records = Records::new();
        records.ready(FIRST);
        assert_eq!(records.words(9), None, "no selector");
        records.select(FIRST);
        assert_eq!(records.words(9).unwrap().0, "UPDATE READY: REBOOT");
        // A second update is published: the selector moves first.
        records.select(SECOND);
        assert_eq!(records.words(9), None);
        records.job("installing", 1, false, 1);
        assert_eq!(records.words(9).unwrap().0, "UPDATE INSTALLING 0:08");
        records.ready(SECOND);
        records.remove("job");
        assert_eq!(records.words(9).unwrap().0, "UPDATE READY: REBOOT");
        // The attention menu's rollback writes no record.
        records.select(FIRST);
        assert_eq!(records.words(9), None);
        for target in [
            SECOND.to_string(),
            format!("../deployments/{SECOND}/"),
            format!("../deployments/{SECOND}0"),
            "../deployments/".into(),
        ] {
            fs::remove_file(records.selector()).unwrap();
            symlink(target, records.selector()).unwrap();
            assert_eq!(records.words(9), None);
        }
    }

    /// The directory is in `/run`, empty after a boot: a job from before it
    /// leaves nothing to show, whatever the selectors hold.
    #[test]
    fn a_boot_leaves_nothing_of_an_earlier_job() {
        let records = Records::new();
        records.job("failed", 1, false, 1);
        records.install();
        assert!(records.words(9).is_some());
        records.remove("job");
        records.remove("ready");
        assert_eq!(records.words(9), None);
        fs::remove_dir(records.directory()).unwrap();
        assert_eq!(records.words(9), None);
    }

    /// One compositor following one update after another.
    #[test]
    fn the_bar_follows_a_job_to_its_end_and_the_next() {
        let records = Records::new();
        let mut watch = Watch::default();
        let mut now = Instant::now();
        let mut uptime = 100;
        let mut step = |watch: &mut Watch| {
            now += Duration::from_secs(1);
            uptime += 1;
            records
                .sample(watch, Some(uptime), now)
                .map(|update| {
                    let short = false;
                    Words { update, short }.to_string()
                })
                .unwrap_or_default()
        };
        assert_eq!(step(&mut watch), "");
        records.job("queued", 101, false, 0);
        assert_eq!(step(&mut watch), "UPDATE QUEUED 0:01");
        records.job("building", 101, false, 0);
        assert_eq!(step(&mut watch), "UPDATE BUILDING 0:02");
        records.job("failed", 101, false, 0);
        assert_eq!(step(&mut watch), "UPDATE FAILED: TD-ADMIN LOGS");
        assert_eq!(step(&mut watch), "UPDATE FAILED: TD-ADMIN LOGS");
        // A compositor started now says the same.
        assert_eq!(step(&mut Watch::default()), "UPDATE FAILED: TD-ADMIN LOGS");
        records.job("fetching", 106, false, 0);
        assert_eq!(step(&mut watch), "UPDATE FETCHING 0:01");
        records.install();
        records.remove("job");
        assert_eq!(step(&mut watch), "UPDATE READY: REBOOT");
        assert_eq!(step(&mut Watch::default()), "UPDATE READY: REBOOT");
        // A cancelled job takes its record with it, and leaves the update.
        records.job("building", 109, true, 0);
        assert_eq!(
            step(&mut watch),
            "UPDATE READY: REBOOT (NEXT: BUILDING 0:01, WILL REBOOT)"
        );
        records.remove("job");
        assert_eq!(step(&mut watch), "UPDATE READY: REBOOT");
    }

    /// A service that stops beating is named after a minute, and followed
    /// again once it beats; a job that ended has nothing left to beat.
    #[test]
    fn a_silent_service_is_unknown_and_a_slow_one_is_not() {
        let records = Records::new();
        let mut watch = Watch::default();
        let start = Instant::now();
        let mut at = |seconds: u64| {
            let now = start + Duration::from_secs(seconds);
            let update = records.sample(&mut watch, Some(seconds), now).unwrap();
            let short = false;
            Words { update, short }.to_string()
        };
        records.job("building", 0, false, 1);
        assert_eq!(at(0), "UPDATE BUILDING 0:00");
        assert_eq!(at(59), "UPDATE BUILDING 0:59");
        records.job("building", 0, false, 2);
        assert_eq!(at(60), "UPDATE BUILDING 1:00");
        assert_eq!(at(119), "UPDATE BUILDING 1:59");
        assert_eq!(at(120), "UPDATE STATUS UNKNOWN: TD-ADMIN STATUS");
        records.install();
        assert_eq!(at(121), "UPDATE READY: REBOOT (NEXT: STATUS UNKNOWN)");
        records.remove("ready");
        records.job("building", 0, false, 3);
        assert_eq!(at(130), "UPDATE BUILDING 2:10");
        records.job("restarting", 0, true, 3);
        assert_eq!(at(131), "UPDATE INSTALLED, REBOOTING");
        assert_eq!(at(1000), "UPDATE INSTALLED, REBOOTING");
    }

    /// A record that is not whole and exact shows nothing, unless a job was
    /// seen running, which is then unknown.
    #[test]
    fn a_broken_record_shows_nothing_of_itself() {
        let whole = |step: &str| format!("{step:<15} {:020} {:<6} {:020}\n", 5, "stay", 7);
        assert_eq!(whole("building").len(), RECORD);
        let good = whole("building");
        let mut broken: Vec<Vec<u8>> = vec![
            Vec::new(),
            good.as_bytes()[..RECORD - 1].to_vec(),
            [good.as_bytes(), b"\n"].concat(),
            vec![b'x'; 1 << 20],
            vec![0xff; RECORD],
            whole("idle").into(),
            whole("Building").into(),
            whole(" building").into(),
            whole("").into(),
            good.replace("stay  ", "never ").into(),
            good.replace('\n', " ").into(),
        ];
        for at in [15, 16, 36, 43, 44] {
            let mut bytes = good.clone().into_bytes();
            bytes[at] = b'+';
            broken.push(bytes);
        }
        for bytes in broken {
            let records = Records::new();
            records.write("job", &bytes);
            assert_eq!(records.words(9), None, "{bytes:?}");
            let mut watch = Watch::default();
            let now = Instant::now();
            records.write("job", &good);
            assert!(records.sample(&mut watch, Some(9), now).is_some());
            records.write("job", &bytes);
            let update = records.sample(&mut watch, Some(9), now).unwrap();
            assert_eq!(update.job, Some(Job::Unknown));
        }
        for bytes in [
            Vec::new(),
            FIRST.into(),
            format!("{FIRST} ").into_bytes(),
            format!("{FIRST}\n\n").into_bytes(),
            format!("{}\n", FIRST.to_uppercase()).into_bytes(),
        ] {
            let records = Records::new();
            records.select(FIRST);
            records.write("ready", bytes);
            assert_eq!(records.words(9), None);
        }
        // A socket is not connected to, nor a directory listed: nothing in
        // a record's place can hold the sampler up.
        let records = Records::new();
        let _silent =
            std::os::unix::net::UnixListener::bind(records.directory().join("job")).unwrap();
        fs::create_dir(records.directory().join("ready")).unwrap();
        records.select(FIRST);
        assert_eq!(records.words(9), None);
        // A link is not followed.
        let records = Records::new();
        records.install();
        let kept = records.0.path().join("kept");
        fs::rename(records.directory().join("ready"), &kept).unwrap();
        symlink(&kept, records.directory().join("ready")).unwrap();
        assert_eq!(records.words(9), None);
        // In the place of a running job's record either is a record that can
        // no longer be read, not one that was taken away.
        for link in [true, false] {
            let records = Records::new();
            records.job("building", 5, false, 7);
            let (mut watch, now) = (Watch::default(), Instant::now());
            assert!(records.sample(&mut watch, Some(9), now).is_some());
            let job = records.directory().join("job");
            fs::rename(&job, records.0.path().join("kept")).unwrap();
            if link {
                symlink(records.0.path().join("kept"), &job).unwrap();
            } else {
                std::os::unix::net::UnixListener::bind(&job).unwrap();
            }
            let update = records.sample(&mut watch, Some(9), now).unwrap();
            assert_eq!(update.job, Some(Job::Unknown), "{link}");
            fs::remove_file(&job).unwrap();
            assert_eq!(records.sample(&mut watch, Some(9), now), None);
        }
    }
}
