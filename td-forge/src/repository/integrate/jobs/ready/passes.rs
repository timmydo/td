//! The steps this machine's full checks have passed (WARM-CHECKS.md,
//! "Reused passes"). The trusted builder keys a step by all it reads. The
//! worker lends the passes to the next check and takes in what that check
//! answers; it never judges a key. What it keeps is one file that only costs
//! time to lose.
use super::*;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter};

/// Below the scratch: `list` and, for a change, `part`.
const STORE: &str = "passes";
const LIST: &str = "list";
/// The list's first line ends in the machine its answers hold for. Then
/// `pass KEY COMMIT` and `fail KEY`, the oldest first.
const MAGIC: &str = "td-forge passes 1 ";
/// What the builder reads, and its own list's first line.
pub(super) const LENT: &str = ".td-build-cache/forge-passes";
const LENT_MAGIC: &[u8] = b"td-forge-passes 1\n";
/// What it writes: a line `pass KEY` or `fail KEY` each.
pub(super) const ANSWERS: &str = ".td-build-cache/forge-answers";
/// The most of it a guest's reply carries, which the worker holds in memory.
/// A step's answer takes 70 bytes.
pub(super) const ANSWERS_LIMIT: usize = 1 << 20;
/// Some thirty checks of everything.
const LINES: usize = 16 * 1024;
/// Longer than any line of a list.
const LINE: usize = 160;

type Key = [u8; 32];

#[derive(Clone, Copy, PartialEq, Debug)]
struct Answer {
    key: Key,
    passed: bool,
}

/// One line of answers, or of a list without the commit.
fn answer(line: &str) -> Option<Answer> {
    let (word, key) = line.split_once(' ')?;
    let passed = match word {
        "pass" => true,
        "fail" => false,
        _ => return None,
    };
    let key = checks::digest(key).ok()?;
    Some(Answer { key, passed })
}

/// A list's line: the answer, and for a pass the commit it was earned at.
fn kept(line: &str) -> Option<(Answer, &str)> {
    let (head, commit) = match line.strip_prefix("pass ") {
        Some(rest) => {
            let (key, commit) = rest.split_once(' ')?;
            (line.get(..5 + key.len())?, commit)
        }
        None => (line, ""),
    };
    let answer = answer(head)?;
    let named = matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit());
    (named == answer.passed).then_some((answer, commit))
}

/// What a guest answered. None if it is not whole answers.
fn parse(admission: &impl Reservations, text: &[u8]) -> Option<Vec<Answer>> {
    let mut out = Vec::new();
    let text = std::str::from_utf8(text).ok()?;
    if !text.is_empty() && !text.ends_with('\n') {
        return None;
    }
    for line in text.lines() {
        td_alloc::push_in(admission, &mut out, answer(line)?).ok()?;
    }
    Some(out)
}

/// What the answers added to the list and took from it.
#[derive(Default, PartialEq, Debug)]
pub(super) struct Change {
    pub passed: u64,
    pub failed: u64,
    /// Passes on the list whose step now failed on the same inputs.
    pub contradicted: u64,
}

pub(super) struct Store<'a> {
    dir: &'a Path,
    machine: &'a Id,
    _lock: td_fs::HeldLock,
}

impl<'a> Store<'a> {
    pub(super) fn open(
        scratch: &Path,
        machine: &'a Id,
        buf: &'a mut [u8; 4096],
    ) -> io::Result<Self> {
        let dir = child_path(scratch, STORE, buf)?;
        td_fs::private_dir(dir)?;
        let lock = directory(dir)?;
        lock.lock()?;
        Ok(Self {
            dir,
            machine,
            _lock: td_fs::HeldLock::new(lock),
        })
    }

    /// Each line of the list, if this machine as it is now earned it.
    fn each(&self, mut visit: impl FnMut(Answer, &str) -> io::Result<()>) -> io::Result<()> {
        let mut buf = [0; 4096];
        let file = match td_fs::open_real_file(child_path(self.dir, LIST, &mut buf)?, "passes") {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?.0,
        };
        let mut input = BufReader::new(file);
        let mut line = [0; LINE];
        let mut head = [0; LINE];
        let head = format_into(&mut head, format_args!("{MAGIC}{}", self.machine))
            .map_err(|_| invalid())?;
        if next(&mut input, &mut line)? != Some(head) {
            return Ok(());
        }
        while let Some(text) = next(&mut input, &mut line)? {
            if let Some((answer, commit)) = kept(text) {
                visit(answer, commit)?;
            }
        }
        Ok(())
    }

    /// The passes as the builder reads them. A step that failed once has
    /// none, whatever it answered before or since.
    pub(super) fn lend(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(LENT_MAGIC)?;
        self.each(|answer, commit| match answer.passed {
            true => writeln!(out, "{} {commit}", Id::Sha256(answer.key)),
            false => Ok(()),
        })
    }

    /// Takes in what a check of `commit` answered. A pass on the list stays
    /// as it is, a failure takes its place and stays.
    pub(super) fn keep(
        &self,
        admission: &impl Reservations,
        commit: &str,
        answers: &[u8],
    ) -> io::Result<Change> {
        let mut new = parse(admission, answers).ok_or_else(invalid)?;
        // One failure among a step's answers counts, wherever it stands.
        new.sort_unstable_by_key(|a| (a.key, a.passed));
        new.dedup_by_key(|a| a.key);
        let find = |key: &Key| {
            let at = new.binary_search_by_key(key, |a| a.key).ok()?;
            new.get(at)
        };
        let mut change = Change::default();
        let mut lines = new.len();
        self.each(|old, _| {
            lines += usize::from(find(&old.key).is_none());
            Ok(())
        })?;
        let mut excess = lines.saturating_sub(LINES);
        let mut buf = [0; 4096];
        let part = child_path(self.dir, "part", &mut buf)?;
        tool::gone(fs::remove_file(part))?;
        let mut out = BufWriter::new(File::create_new(part)?);
        writeln!(out, "{MAGIC}{}", self.machine)?;
        let mut known = td_alloc::filled_vec(admission, new.len(), false)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        self.each(|old, commit| {
            let again = find(&old.key);
            if old.passed && again.is_some_and(|a| !a.passed) {
                change.contradicted += 1;
                return Ok(());
            }
            if let Ok(at) = new.binary_search_by_key(&old.key, |a| a.key) {
                if let Some(known) = known.get_mut(at) {
                    *known = true;
                }
            } else if excess > 0 {
                excess -= 1;
                return Ok(());
            }
            write(&mut out, &old, commit)
        })?;
        for (answer, _) in new.iter().zip(&known).filter(|(_, known)| !**known) {
            match answer.passed {
                true => change.passed += 1,
                false => change.failed += 1,
            }
            write(&mut out, answer, commit)?;
        }
        let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
        file.sync_all()?;
        fs::rename(part, child_path(self.dir, LIST, &mut [0; 4096])?)?;
        directory(self.dir)?.sync_all()?;
        Ok(change)
    }
}

fn write(out: &mut impl Write, answer: &Answer, commit: &str) -> io::Result<()> {
    let key = Id::Sha256(answer.key);
    match answer.passed {
        true => writeln!(out, "pass {key} {commit}"),
        false => writeln!(out, "fail {key}"),
    }
}

/// The next line without its end. One too long, or not text, ends the list.
fn next<'b>(input: &mut impl BufRead, buf: &'b mut [u8; LINE]) -> io::Result<Option<&'b str>> {
    let mut used = 0;
    loop {
        let from = input.fill_buf()?;
        let Some(byte) = from.first().copied() else {
            return Ok(None);
        };
        input.consume(1);
        if byte == b'\n' {
            return Ok(buf.get(..used).and_then(|b| std::str::from_utf8(b).ok()));
        }
        let Some(place) = buf.get_mut(used) else {
            return Ok(None);
        };
        *place = byte;
        used += 1;
    }
}

/// The lent list's name on the job's disk.
pub(super) const INPUT: &str = "passes";

/// Whether a check is lent what earlier ones passed. A first one is. One
/// that a person repeats is not, as it is to say more than the last. The
/// second run is where the first one ran: its failures are struck from this
/// list, and only this one.
pub(super) fn lends(reports: &File, job: &Request<'_>) -> bool {
    match &job.first {
        None => job.attempt == 1,
        Some(first) => reports::held(reports, first),
    }
}

/// Writes to `place` what a check need not run again: nothing unless it
/// `lends`, and nothing to any while the clean check of main has no verdict.
/// A list that cannot be read costs its time, not the check.
pub(super) fn lend(scratch: &Path, machine: &Id, lends: bool, place: &Path) -> io::Result<()> {
    let mut out = BufWriter::new(File::create_new(place)?);
    if lends && !clean::off(scratch) {
        let mut buf = [0; 4096];
        let lent = Store::open(scratch, machine, &mut buf).and_then(|store| store.lend(&mut out));
        if let Err(e) = lent {
            let _ = writeln!(io::stderr().lock(), "td-forge: passes not lent: {e}");
            drop(out);
            return fs::write(place, LENT_MAGIC);
        }
    } else {
        out.write_all(LENT_MAGIC)?;
    }
    out.flush()
}

/// Takes in what a finished check of `commit` answered; what cannot be kept
/// is run again by the next one. Returns how many steps failed that an
/// earlier check had passed.
pub(super) fn keep(
    admission: &impl Reservations,
    scratch: &Path,
    machine: &Id,
    commit: &str,
    answers: &[u8],
) -> u64 {
    let mut buf = [0; 4096];
    let kept = Store::open(scratch, machine, &mut buf)
        .and_then(|store| store.keep(admission, commit, answers));
    let _ = match &kept {
        Ok(change) => writeln!(
            io::stderr().lock(),
            "td-forge: passes new={} failed={} contradicted={}",
            change.passed,
            change.failed,
            change.contradicted
        ),
        Err(e) => writeln!(io::stderr().lock(), "td-forge: passes not kept: {e}"),
    };
    kept.map_or(0, |change| change.contradicted)
}

/// What the builder left of its answers in the checkout below `job`, or
/// nothing. Read as the user the checkout's code ran as.
pub(super) fn read_answers(admission: &impl Reservations, job: &Path) -> Vec<u8> {
    let read = || -> io::Result<Vec<u8>> {
        let mut leaf = [0; 128];
        let leaf = format_into(&mut leaf, format_args!("repo/{ANSWERS}")).map_err(|_| invalid())?;
        let mut buf = [0; 4096];
        let (file, meta) = td_fs::open_real_file(child_path(job, leaf, &mut buf)?, "answers")?;
        let len = usize::try_from(meta.len()).map_err(|_| invalid())?;
        if len > ANSWERS_LIMIT {
            return Err(invalid());
        }
        let mut out = td_alloc::filled_vec(admission, len, 0)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        (&file).read_exact(&mut out)?;
        Ok(out)
    };
    read().unwrap_or_default()
}

/// What follows the report in a guest's reply: answers, then zeros.
pub(super) fn reply(mut rest: Vec<u8>) -> Vec<u8> {
    let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
    rest.truncate(end);
    rest
}

#[cfg(test)]
mod tests {
    use super::*;

    static ALLOC: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    const A: &str = "a111111111111111111111111111111111111111111111111111111111111111";
    const B: &str = "b111111111111111111111111111111111111111111111111111111111111111";
    const C: &str = "c111111111111111111111111111111111111111111111111111111111111111";
    const ONE: &str = "1111111111111111111111111111111111111111";
    const TWO: &str = "2222222222222222222222222222222222222222";

    struct Machine(td_fs::TempDir, Id);

    impl Machine {
        fn new() -> io::Result<Self> {
            Ok(Self(
                td_fs::TempDir::new("forge-passes")?,
                Id::Sha256([7; 32]),
            ))
        }

        fn lent(&self) -> io::Result<String> {
            let mut buf = [0; 4096];
            let mut out = Vec::new();
            Store::open(self.0.path(), &self.1, &mut buf)?.lend(&mut out)?;
            Ok(String::from_utf8_lossy(&out).into_owned())
        }

        fn keep(&self, commit: &str, answers: &str) -> io::Result<Change> {
            let mut buf = [0; 4096];
            Store::open(self.0.path(), &self.1, &mut buf)?.keep(&ALLOC, commit, answers.as_bytes())
        }
    }

    #[test]
    fn a_pass_is_lent_with_its_commit_until_the_step_fails() -> io::Result<()> {
        let m = Machine::new()?;
        assert_eq!(m.lent()?, "td-forge-passes 1\n");
        let change = m.keep(ONE, &format!("pass {A}\npass {B}\nfail {C}\n"))?;
        assert_eq!((change.passed, change.failed), (2, 1));
        assert_eq!(change.contradicted, 0);
        let both = format!("td-forge-passes 1\n{A} {ONE}\n{B} {ONE}\n");
        assert_eq!(m.lent()?, both);
        // The commit of the first pass stays.
        m.keep(TWO, &format!("pass {A}\n"))?;
        assert_eq!(m.lent()?, both);
        let change = m.keep(TWO, &format!("pass {A}\nfail {A}\n"))?;
        assert_eq!(change.contradicted, 1);
        assert_eq!(m.lent()?, format!("td-forge-passes 1\n{B} {ONE}\n"));
        // A later pass does not outweigh the failure.
        let change = m.keep(TWO, &format!("pass {A}\npass {C}\n"))?;
        assert_eq!(change, Change::default());
        assert_eq!(m.lent()?, format!("td-forge-passes 1\n{B} {ONE}\n"));
        Ok(())
    }

    #[test]
    fn a_second_run_is_lent_passes_where_the_first_one_ran() -> io::Result<()> {
        let dir = td_fs::TempDir::new("forge-reports")?;
        let reports = File::open(dir.path())?;
        let (tip, base, key) = ("b".repeat(40), "c".repeat(40), "a".repeat(64));
        let lends = |end: &str| {
            let line = format!("{key} full {key} refs/heads/work/example 1:{tip} {base} {tip} {base} {tip} {tip} split {key} {key} {end}");
            Request::parse(&line)
                .map(|job| super::lends(&reports, &job))
                .ok()
        };
        let second = format!("2 1 {key}");
        assert_eq!(lends("1 0 -"), Some(true));
        assert_eq!(lends("2 0 -"), Some(false));
        assert_eq!(lends(&second), Some(false));
        fs::write(dir.join(&key), "")?;
        assert_eq!(lends(&second), Some(true));
        assert_eq!(lends("2 0 -"), Some(false));
        Ok(())
    }

    #[test]
    fn a_check_that_is_to_run_everything_is_lent_an_empty_list() -> io::Result<()> {
        let m = Machine::new()?;
        m.keep(ONE, &format!("pass {A}\n"))?;
        for (lends, lent) in [(true, m.lent()?), (false, "td-forge-passes 1\n".into())] {
            let place = m.0.join(lends.to_string());
            lend(m.0.path(), &m.1, lends, &place)?;
            assert_eq!(fs::read_to_string(place)?, lent);
        }
        assert!(m.lent()?.contains(A));
        Ok(())
    }

    #[test]
    fn another_machine_or_a_broken_list_lends_nothing() -> io::Result<()> {
        let mut m = Machine::new()?;
        m.keep(ONE, &format!("pass {A}\n"))?;
        let list = m.0.join("passes/list");
        let text = fs::read_to_string(&list)?;
        m.1 = Id::Sha256([8; 32]);
        assert_eq!(m.lent()?, "td-forge-passes 1\n");
        m.keep(ONE, &format!("pass {B}\n"))?;
        assert_eq!(m.lent()?, format!("td-forge-passes 1\n{B} {ONE}\n"));
        m.1 = Id::Sha256([7; 32]);
        for bad in [
            text.replace("passes 1", "passes 2"),
            text.replace(&format!(" {ONE}"), ""),
            text.replace(ONE, "elsewhere"),
            text.replace("pass a", "pass x"),
            text.replace('\n', " "),
        ] {
            fs::write(&list, bad)?;
            assert_eq!(m.lent()?, "td-forge-passes 1\n");
        }
        fs::write(&list, &text)?;
        assert_ne!(m.lent()?, "td-forge-passes 1\n");
        for bad in [
            "pass",
            "pass x\n",
            &format!("pass {B}"),
            &format!("lent {B}\n"),
        ] {
            assert!(m.keep(TWO, bad).is_err(), "{bad:?}");
        }
        assert_eq!(fs::read_to_string(&list)?, text);
        Ok(())
    }

    #[test]
    fn the_oldest_lines_go_first() -> io::Result<()> {
        let m = Machine::new()?;
        let key = |n: usize| format!("{:064x}", n + 1);
        let mut all = String::new();
        for n in 0..LINES {
            all.push_str(&format!("pass {}\n", key(n)));
        }
        m.keep(ONE, &all)?;
        m.keep(TWO, &format!("pass {A}\npass {B}\n"))?;
        let lent = m.lent()?;
        assert_eq!(lent.lines().count(), LINES + 1);
        assert!(!lent.contains(&key(1)) && lent.contains(&key(2)) && lent.contains(B));
        // A full list has room for what it knows, passed again or failed.
        let again = format!("pass {}\nfail {}\npass {C}\n", key(4), key(5));
        m.keep(TWO, &again)?;
        let lent = m.lent()?;
        assert_eq!(lent.lines().count(), LINES);
        assert!(!lent.contains(&key(2)) && lent.contains(&key(3)));
        Ok(())
    }

    #[test]
    fn a_reply_ends_at_its_first_zero() {
        assert_eq!(reply(b"pass x\n\0\0".to_vec()), b"pass x\n");
        assert_eq!(reply(b"\0\0".to_vec()), b"");
        assert_eq!(reply(Vec::new()), b"");
    }
}
