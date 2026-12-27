//! The clean check of main (WARM-CHECKS.md, "The clean check"): about once
//! a week an idle worker runs every step on main's tip, from an empty disk
//! and with no pass lent, to find what kept outputs and reused passes hide.
use super::*;
use std::fs;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// Below the scratch: when the last one ended, whether the forge knows, and
/// what it found.
const FOUND: &str = "clean";
const FOUND_LIMIT: u64 = LIMIT as u64 + 64;
/// Held by the slot that runs one.
const LOCK: &str = "clean.lock";
/// How its directories' names begin.
pub(super) const TAG: &str = "forge-clean";
/// When this machine last had one that passed.
const PASSED: &str = "clean-passed";
/// A day before the disk that it left is too old to start from.
const AFTER_PASS: Duration = Duration::from_secs(6 * 24 * 60 * 60);
const AFTER_FAIL: Duration = Duration::from_secs(24 * 60 * 60);
/// So long after the last one that passed the next has the machine to itself.
const BOUND: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// The most a finding says.
pub(in crate::repository::integrate) const LIMIT: usize = 1024;

/// How a clean check ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::repository::integrate) enum Verdict {
    Pass,
    Fail,
    /// Without one, though it had the machine to itself.
    None,
    /// It runs, and has the machine to itself.
    Run,
}

impl Verdict {
    const WORDS: &[(&str, Self)] = &[
        ("pass", Self::Pass),
        ("fail", Self::Fail),
        ("none", Self::None),
        ("run", Self::Run),
    ];

    pub fn word(self) -> &'static str {
        let found = Self::WORDS.iter().find(|(_, verdict)| *verdict == self);
        found.map_or("", |(word, _)| word)
    }
}

/// What a clean check found: `COMMIT pass|fail|none|run CONTRADICTED`, `off`
/// if no pass is reused until one passes, then the names of steps that
/// failed, a line each and as many as fit.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(in crate::repository::integrate) struct Finding<'a> {
    pub commit: &'a str,
    pub verdict: Verdict,
    /// The steps that failed though an earlier check had passed them.
    pub contradicted: u64,
    pub off: bool,
    pub names: &'a str,
}

impl<'a> Finding<'a> {
    pub fn parse(text: &'a str) -> Option<Self> {
        let (head, names) = text.split_once('\n')?;
        let mut fields = head.split(' ');
        let commit = fields.next()?;
        let format = match commit.len() {
            40 => Format::Sha1,
            _ => Format::Sha256,
        };
        Id::from_hex(format, commit)?;
        let word = fields.next()?;
        let (_, verdict) = *Verdict::WORDS.iter().find(|(name, _)| *name == word)?;
        let contradicted = previous_number(fields.next()?).ok()?;
        let off = match fields.next() {
            None => false,
            Some("off") => true,
            Some(_) => return None,
        };
        let printable = |line: &str| {
            !line.is_empty() && line.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
        };
        (text.len() <= LIMIT
            && fields.next().is_none()
            && (names.is_empty() || names.ends_with('\n'))
            && names.lines().all(printable))
        .then_some(Self {
            commit,
            verdict,
            contradicted,
            off,
            names,
        })
    }
}

/// The finding of a finished check of `commit`, from its manifest.
fn finding<'a>(
    commit: &str,
    (verdict, contradicted, off): (Verdict, u64, bool),
    manifest: &[u8],
    buf: &'a mut [u8; LIMIT],
) -> io::Result<&'a str> {
    let mut out = buf.as_mut_slice();
    let off = if off { " off" } else { "" };
    writeln!(out, "{commit} {} {contradicted}{off}", verdict.word())?;
    for entry in manifest_entries(manifest) {
        let step = matches!(entry.kind, "preflight" | "cargo" | "gate" | "recipe-check");
        if step && entry.answer == "fail" && entry.name.len() < out.len() {
            writeln!(out, "{}", entry.name)?;
        }
    }
    let used = LIMIT - out.len();
    std::str::from_utf8(buf.get(..used).ok_or_else(invalid)?).map_err(|_| invalid())
}

/// The worker's note of the last one.
struct Last<'a> {
    ended: u64,
    told: bool,
    finding: Finding<'a>,
    text: &'a str,
}

impl<'a> Last<'a> {
    fn parse(note: &'a str) -> Option<Self> {
        let (head, text) = note.split_once('\n')?;
        let (ended, told) = head.split_once(' ')?;
        Some(Self {
            ended: ended.parse().ok()?,
            told: match told {
                "told" => true,
                "new" => false,
                _ => return None,
            },
            finding: Finding::parse(text)?,
            text,
        })
    }

    /// A clock set back says nothing of the age.
    fn due(&self, now: u64) -> bool {
        let wait = match self.finding.verdict {
            Verdict::Pass => AFTER_PASS,
            _ => AFTER_FAIL,
        };
        now.checked_sub(self.ended)
            .is_none_or(|age| age >= wait.as_secs())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

fn read_note(scratch: &Path) -> io::Result<Vec<u8>> {
    let mut buf = [0; 4096];
    let path = child_path(scratch, FOUND, &mut buf)?;
    td_fs::read_bounded_real_file(path, "clean check", FOUND_LIMIT)
}

fn write_note(scratch: &Path, ended: u64, told: bool, text: &str) -> io::Result<()> {
    let mut note = [0; FOUND_LIMIT as usize];
    let word = if told { "told" } else { "new" };
    let note =
        format_into(&mut note, format_args!("{ended} {word}\n{text}")).map_err(|_| invalid())?;
    let mut buf = [0; 4096];
    td_fs::replace(
        child_path(scratch, FOUND, &mut buf)?,
        note.as_bytes(),
        0o600,
    )
}

/// Removes what an interrupted one left, unless its guest still runs.
fn sweep(scratch: &Path) -> io::Result<()> {
    for entry in fs::read_dir(scratch)? {
        let entry = entry?;
        let ours = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(TAG))
            .is_some_and(|rest| rest.starts_with('-'));
        if !ours || !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        let guard = directory(&path)?;
        match guard.try_lock() {
            Ok(()) => td_fs::remove_owned_tree(&path)?,
            Err(fs::TryLockError::WouldBlock) => {
                return Err(io::Error::other("the guest of an earlier one still runs"))
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    Ok(())
}

/// Main's tip, its first parent and its tree.
fn tip<'a>(mirror: &Path, buf: &'a mut [u8; 512]) -> io::Result<[&'a str; 3]> {
    let line = landed::log(mirror, "-1", "--format=%H %T %P", MAIN, buf)?;
    let mut fields = line.trim_end().split(' ');
    let mut field = || {
        fields
            .next()
            .filter(|id| !id.is_empty())
            .ok_or_else(invalid)
    };
    let [commit, tree] = [field()?, field()?];
    Ok([commit, field()?, tree])
}

/// The claim of a check that only this machine knows. Its attempt is no
/// first one, so no pass is lent.
fn claim<'a>(
    [commit, parent, tree]: [&str; 3],
    suite: &[u8; 32],
    buf: &'a mut [u8; 1024],
) -> io::Result<&'a str> {
    let mut id = Sha256::new();
    id.update(b"td-forge clean check 1\n");
    id.update(commit.as_bytes());
    let id = Id::Sha256(id.finalize());
    let suite = Id::Sha256(*suite);
    format_into(
        buf,
        format_args!(
            "{id} full {id} {MAIN} 1:{commit} {parent} {commit} {parent} {commit} {tree} \
             candidate {suite} {id} 2 0 -"
        ),
    )
    .map_err(|_| invalid())
}

/// When this machine last had one that passed. It counts from its first look
/// on where it knows of none, or of one in the future.
fn passed_at(scratch: &Path, now: u64) -> io::Result<u64> {
    let mut buf = [0; 4096];
    let path = child_path(scratch, PASSED, &mut buf)?;
    let known = td_fs::read_bounded_real_file(path, "clean check time", 32).ok();
    let known = known.as_deref().and_then(|text| {
        let text = std::str::from_utf8(text).ok()?.strip_suffix('\n')?;
        text.parse::<u64>().ok().filter(|at| *at <= now)
    });
    match known {
        Some(at) => Ok(at),
        None => set_passed(scratch, now).map(|()| now),
    }
}

fn set_passed(scratch: &Path, at: u64) -> io::Result<()> {
    let mut text = [0; 32];
    let text = format_into(&mut text, format_args!("{at}\n")).map_err(|_| invalid())?;
    let mut buf = [0; 4096];
    let path = child_path(scratch, PASSED, &mut buf)?;
    td_fs::replace(path, text.as_bytes(), 0o600)
}

/// Whether main has gone too long without one that passed. After any other
/// end the next waits as ever.
fn overdue(scratch: &Path, now: u64) -> bool {
    let long = |at| now.saturating_sub(at) >= BOUND.as_secs();
    passed_at(scratch, now).is_ok_and(long)
        && look(scratch, |last| last.due(now)).is_none_or(|due| due)
}

/// Asks the note of the last one, if there is one.
fn look<T>(scratch: &Path, ask: impl FnOnce(&Last<'_>) -> T) -> Option<T> {
    let note = read_note(scratch).ok()?;
    Some(ask(&Last::parse(std::str::from_utf8(&note).ok()?)?))
}

/// Whether no pass is lent until a clean check passes.
pub(super) fn off(scratch: &Path) -> bool {
    look(scratch, |last| last.finding.off).unwrap_or(false)
}

/// Notes a check that has the machine to itself as one without a verdict,
/// which it stays if this worker dies.
fn begin(scratch: &Path, commit: &str) -> io::Result<()> {
    let mut text = [0; LIMIT];
    write_note(
        scratch,
        now(),
        false,
        finding(commit, (Verdict::None, 0, true), b"", &mut text)?,
    )
}

/// Undoes [`begin`] and [`Config::clean_runs`]: the forge is told again what
/// `note` says.
fn undo(scratch: &Path, note: &[u8]) -> io::Result<()> {
    match std::str::from_utf8(note).ok().and_then(Last::parse) {
        Some(last) => write_note(scratch, last.ended, false, last.text),
        None => tool::gone(fs::remove_file(child_path(scratch, FOUND, &mut [0; 4096])?)),
    }
}

/// Notes what one found that has ended now.
fn end(scratch: &Path, text: &str) -> io::Result<()> {
    let ended = now();
    if Finding::parse(text).is_some_and(|found| found.verdict == Verdict::Pass) {
        set_passed(scratch, ended)?;
    }
    write_note(scratch, ended, false, text)
}

impl Config {
    /// Only a worker with guests, a mirror of main and its own check tools
    /// runs clean checks, and not in its small slot.
    pub(in crate::repository::integrate::jobs) fn cleans(&self) -> bool {
        self.sync && !self.light && self.kvm.is_some() && Path::new(&self.builder).is_dir()
    }

    /// Whether the last one is too long ago, or the forge does not know what
    /// it found.
    pub(in crate::repository::integrate::jobs) fn clean_due(&self) -> bool {
        let due = |last: &Last<'_>| !last.told || last.due(now());
        self.cleans() && look(Path::new(&self.scratch), due).is_none_or(|due| due)
    }

    /// Whether one is to have the machine to itself now, and none runs.
    pub(in crate::repository::integrate::jobs) fn clean_overdue(&self) -> bool {
        self.cleans()
            && overdue(Path::new(&self.scratch), now())
            && self.clean_lock().is_ok_and(|lock| lock.is_some())
    }

    /// Held for a clean check. None if another slot holds it.
    pub(in crate::repository::integrate::jobs) fn clean_lock(
        &self,
    ) -> io::Result<Option<td_fs::HeldLock>> {
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(child_path(Path::new(&self.scratch), LOCK, &mut [0; 4096])?)?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(td_fs::HeldLock::new(lock))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Has the forge told by `tell` what the last one found, if it does not
    /// know.
    pub(in crate::repository::integrate::jobs) fn clean_tell(
        &self,
        _lock: &td_fs::HeldLock,
        tell: impl Fn(&str) -> bool,
    ) -> io::Result<()> {
        let scratch = Path::new(&self.scratch);
        let note = read_note(scratch).unwrap_or_default();
        match std::str::from_utf8(&note).ok().and_then(Last::parse) {
            Some(last) if !last.told && tell(last.text) => {
                write_note(scratch, last.ended, true, last.text)
            }
            _ => Ok(()),
        }
    }

    /// Before the forge is told that one runs, in place of what the last one
    /// found: whatever ends this one, it is told of that again.
    pub(in crate::repository::integrate::jobs) fn clean_untold(
        &self,
        _lock: &td_fs::HeldLock,
    ) -> io::Result<()> {
        let scratch = Path::new(&self.scratch);
        undo(scratch, &read_note(scratch).unwrap_or_default())
    }

    /// What the forge is told while one has the machine to itself: main's
    /// commit until it has `begun`, and then the one that it checks.
    pub(in crate::repository::integrate::jobs) fn clean_runs<'a>(
        &self,
        begun: bool,
        off: bool,
        buf: &'a mut [u8; LIMIT],
    ) -> Result<&'a str, Failure> {
        let run = (Verdict::Run, 0, off);
        if begun {
            let text = look(Path::new(&self.scratch), |last| {
                finding(last.finding.commit, run, b"", buf)
            });
            return Ok(text.ok_or_else(invalid)??);
        }
        let mut main = [0; 512];
        let [commit, ..] = tip(self.mirror()?, &mut main)?;
        Ok(finding(commit, run, b"", buf)?)
    }

    /// Whether no pass is lent until one passes.
    pub(in crate::repository::integrate::jobs) fn clean_off(&self) -> bool {
        off(Path::new(&self.scratch))
    }

    /// Whether there is a main to check, as of now.
    pub(in crate::repository::integrate::jobs) fn clean_ready(&self) -> Result<(), Failure> {
        self.clean_main(false, &mut [0; 512]).map(|_| ())
    }

    /// Runs one if one is due, until `stop`. One with `begun` has the machine
    /// to itself, and sets it when the note names the commit. If it then has
    /// no verdict no pass is lent until one passes.
    pub(in crate::repository::integrate::jobs) fn clean(
        &self,
        _lock: &td_fs::HeldLock,
        begun: Option<&AtomicBool>,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        let scratch = Path::new(&self.scratch);
        let note = read_note(scratch).unwrap_or_default();
        let last = std::str::from_utf8(&note).ok().and_then(Last::parse);
        if last.as_ref().is_some_and(|last| !last.due(now())) {
            return Ok(());
        }
        let was_off = last.is_some_and(|last| last.finding.off);
        let mut buf = [0; 512];
        let main = self.clean_main(begun.is_some(), &mut buf)?;
        if let Some(begun) = begun {
            begin(scratch, main[0])?;
            begun.store(true, Ordering::Release);
        }
        let mut text = [0; LIMIT];
        match self.run_clean(main, was_off, stop, &mut text) {
            Ok(text) => Ok(end(scratch, text)?),
            Err(e) => {
                if begun.is_some() && stop.load(Ordering::Acquire) {
                    undo(scratch, &note)?;
                }
                Err(e)
            }
        }
    }

    /// Main's tip, brought up to date. One that has the machine to itself
    /// takes the main there is when the forge cannot be reached.
    fn clean_main<'a>(&self, alone: bool, buf: &'a mut [u8; 512]) -> Result<[&'a str; 3], Failure> {
        let lock = directory(self.mirror()?)?;
        lock.lock()?;
        let _lock = td_fs::HeldLock::new(lock);
        if !self.fetch_main()? && !alone {
            return Err(io::Error::other("worker main unavailable").into());
        }
        Ok(tip(self.mirror()?, buf)?)
    }

    fn run_clean<'a>(
        &self,
        main: [&str; 3],
        was_off: bool,
        stop: &AtomicBool,
        text: &'a mut [u8; LIMIT],
    ) -> Result<&'a str, Failure> {
        sweep(Path::new(&self.scratch))?;
        let mut line = [0; 1024];
        let job = Request::parse(claim(main, &self.suite, &mut line)?)?;
        let id = |s: &str| Id::from_hex(job.format, s).ok_or_else(invalid);
        let mut header = [0; 512];
        let header = td_git::pack::candidate_header(
            &mut header,
            job.format,
            id(job.against)?,
            id(job.result)?,
        )?;
        let mut pack = Command::new("git")
            .current_dir(self.mirror()?)
            .env_clear()
            .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["--git-dir=.", "pack-objects", "--revs", "--stdout", "-q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut relay = Relay {
            progress: &mut |_| {},
            ended: &mut || stop.load(Ordering::Acquire),
            contradicted: 0,
        };
        let done: Result<_, Failure> = (|| {
            writeln!(
                pack.stdin.take().ok_or_else(invalid)?,
                "{}\n^{}",
                job.result,
                job.against
            )?;
            let packed = pack.stdout.take().ok_or_else(invalid)?;
            let input = header.as_bytes().chain(packed);
            let admission = td_alloc::Alloc::UNLIMITED;
            let report = execute(&admission, self, &job, input, None, None, &mut relay)?;
            let data = reports::load(&admission, &self.reports, &report.evidence, record::LIMIT)?;
            Ok((report, data))
        })();
        // It has ended, or nobody reads the rest of its output.
        let _ = pack.kill();
        let _ = pack.wait();
        let (report, data) = done?;
        let _ = writeln!(
            io::stderr().lock(),
            "td-forge: clean check of main {}: {}, report {}",
            job.result,
            report.verdict,
            Id::Sha256(report.evidence)
        );
        let manifest = Record::parse(&data)?.manifest;
        let ended = match report.verdict {
            "pass" => (Verdict::Pass, relay.contradicted, false),
            _ => (Verdict::Fail, relay.contradicted, was_off),
        };
        Ok(finding(main[0], ended, manifest, text)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "1111111111111111111111111111111111111111";
    const TWO: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn a_finding_names_the_commit_and_the_failed_steps() -> io::Result<()> {
        let line = |kind: &str, name: &str, answer: &str| {
            format!("{kind}\t{name}\t{answer}\t-\t1\t-\tthis\n")
        };
        let manifest = [
            line("phase", "ready", "fail"),
            line("cargo", "cargo test td-a", "fail"),
            line("cargo", "cargo test td-b", "pass"),
            line("recipe-check", "td-c#1", "fail"),
        ]
        .concat();
        let mut buf = [0; LIMIT];
        let ended = (Verdict::Fail, 1, false);
        let text = finding(ONE, ended, manifest.as_bytes(), &mut buf)?;
        let found = Finding::parse(text).ok_or_else(invalid)?;
        assert_eq!((found.commit, found.verdict), (ONE, Verdict::Fail));
        assert_eq!(found.contradicted, 1);
        assert_eq!(found.names, "cargo test td-a\ntd-c#1\n");
        // As many names as fit, each whole.
        let many = line("cargo", &"x".repeat(400), "fail").repeat(5);
        let mut buf = [0; LIMIT];
        let ended = (Verdict::Fail, 0, true);
        let text = finding(ONE, ended, many.as_bytes(), &mut buf)?;
        let found = Finding::parse(text).ok_or_else(invalid)?;
        assert_eq!((found.names.len(), found.off), (802, true));
        for bad in [
            "",
            ONE,
            &format!("{ONE} pass\n"),
            &format!("{ONE} maybe 0\n"),
            &format!("{ONE} pass 0 0\n"),
            &format!("{} pass 0\n", &ONE[1..]),
            &format!("{ONE} fail 0\nname"),
            &format!("{ONE} fail 0\n\n"),
            &format!("{ONE} fail 0\n<b>\u{7f}\n"),
            &format!("{ONE} fail 0\n{}\n", "x".repeat(LIMIT)),
        ] {
            assert_eq!(Finding::parse(bad), None, "{bad:?}");
        }
        Ok(())
    }

    #[test]
    fn it_is_due_six_days_after_a_pass_and_one_after_a_failure() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-clean")?;
        let day = 24 * 60 * 60;
        for (word, days) in [("pass", 6), ("fail", 1)] {
            let text = format!("{ONE} {word} 0\n");
            write_note(dir.path(), 1000, false, &text)?;
            let note = read_note(dir.path())?;
            let note = std::str::from_utf8(&note).map_err(|_| invalid())?;
            let last = Last::parse(note).ok_or_else(invalid)?;
            assert!(!last.told && last.text == text);
            assert!(!last.due(999 + days * day));
            assert!(last.due(1000 + days * day));
            assert!(last.due(999));
        }
        write_note(dir.path(), 1000, true, &format!("{ONE} pass 0\n"))?;
        let note = read_note(dir.path())?;
        assert!(note.starts_with(b"1000 told\n"));
        Ok(())
    }

    #[test]
    fn it_is_overdue_fourteen_days_after_the_last_that_passed() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-clean")?;
        let (scratch, day) = (dir.path(), 24 * 60 * 60);
        // A machine that knows of none counts from its first look.
        assert!(!overdue(scratch, 1000));
        assert!(!overdue(scratch, 999 + 14 * day));
        assert!(overdue(scratch, 1000 + 14 * day));
        // One that failed is no pass, and the next waits its day.
        let end = 1000 + 14 * day;
        write_note(scratch, end, true, &format!("{ONE} fail 0\n"))?;
        assert!(!overdue(scratch, end + day - 1));
        assert!(overdue(scratch, end + day));
        set_passed(scratch, end)?;
        assert!(!overdue(scratch, end + 14 * day - 1));
        // After a clock that ran ahead it counts anew.
        assert!(!overdue(scratch, 500));
        assert!(overdue(scratch, 500 + 14 * day));
        Ok(())
    }

    #[test]
    fn one_without_a_verdict_ends_the_reuse_until_one_passes() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-clean")?;
        let scratch = dir.path();
        let machine = Id::Sha256([7; 32]);
        let key = "a".repeat(64);
        let answers = format!("pass {key}\n");
        let admission = td_alloc::Alloc::UNLIMITED;
        passes::keep(&admission, scratch, &machine, ONE, answers.as_bytes());
        let mut nth = 0;
        let mut lent = || -> io::Result<bool> {
            nth += 1;
            let place = scratch.join(format!("lent-{nth}"));
            passes::lend(scratch, &machine, true, &place)?;
            Ok(fs::read_to_string(place)?.contains(&key))
        };
        assert!(lent()?);
        // It is so from its start on, whatever becomes of the worker.
        begin(scratch, ONE)?;
        assert!(!lent()?);
        let look = |ask: fn(&Last<'_>) -> bool| look(scratch, ask);
        assert_eq!(look(|last| !last.told && last.finding.off), Some(true));
        assert_eq!(look(|last| last.due(now())), Some(false));
        let mut buf = [0; LIMIT];
        end(
            scratch,
            finding(ONE, (Verdict::Fail, 0, true), b"", &mut buf)?,
        )?;
        assert!(!lent()?);
        set_passed(scratch, 1000)?;
        let mut buf = [0; LIMIT];
        end(
            scratch,
            finding(ONE, (Verdict::Pass, 0, false), b"", &mut buf)?,
        )?;
        assert!(lent()? && passed_at(scratch, now())? > 1000);
        Ok(())
    }

    #[test]
    fn one_that_the_owner_ended_leaves_the_note_as_it_was() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-clean")?;
        let scratch = dir.path();
        begin(scratch, ONE)?;
        undo(scratch, b"")?;
        assert!(!scratch.join(FOUND).exists());
        let text = format!("{TWO} fail 1\ntd-c#1\n");
        write_note(scratch, 1000, true, &text)?;
        let before = read_note(scratch)?;
        begin(scratch, ONE)?;
        undo(scratch, &before)?;
        // The forge has heard meanwhile that one runs.
        let after = look(scratch, |last| (last.ended, last.told, last.text == text));
        assert_eq!(after, Some((1000, false, true)));
        Ok(())
    }

    #[test]
    fn its_claim_is_one_that_borrows_no_pass() -> io::Result<()> {
        let mut buf = [0; 1024];
        let line = claim([ONE, TWO, TWO], &[7; 32], &mut buf)?;
        let job = Request::parse(line).map_err(|_| invalid())?;
        assert_eq!((job.result, job.against, job.tree), (ONE, TWO, TWO));
        assert!(job.clean() && job.attempt > 1 && job.prior.is_none());
        Ok(())
    }

    #[test]
    fn what_an_interrupted_one_left_goes_once_its_guest_has_ended() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-clean")?;
        let other = dir.join("forge-ready-1-1");
        let left = dir.join("forge-clean-1-1");
        td_fs::private_dir(&other)?;
        td_fs::private_dir(&left)?;
        let guest = directory(&left)?;
        guest.lock_shared()?;
        assert!(sweep(dir.path()).is_err() && left.exists());
        guest.unlock()?;
        sweep(dir.path())?;
        assert!(!left.exists() && other.exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires host Git"]
    fn it_takes_mains_tip_and_first_parent() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-clean")?;
        let git = |args: &[&str]| -> io::Result<String> {
            let out = Command::new("git")
                .current_dir(dir.path())
                .env_clear()
                .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
                .args(args)
                .output()?;
            assert!(out.status.success(), "{args:?}: {out:?}");
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        git(&["init", "-q", "--bare", "-b", "main", "."])?;
        let tree = git(&["hash-object", "-t", "tree", "-w", "--stdin"])?;
        let first = git(&["commit-tree", &tree, "-m", "one"])?;
        git(&["update-ref", MAIN, &first])?;
        assert!(tip(dir.path(), &mut [0; 512]).is_err());
        let second = git(&["commit-tree", &tree, "-p", &first, "-m", "two"])?;
        git(&["update-ref", MAIN, &second])?;
        let mut buf = [0; 512];
        assert_eq!(tip(dir.path(), &mut buf)?, [&*second, &*first, &*tree]);
        Ok(())
    }
}
