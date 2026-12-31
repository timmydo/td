//! What a machine says of itself to the forge: DESIGN.md, "What a machine
//! reports".
use super::*;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Room for a whole report. td-mux has at most 256 sessions, whose lines
/// come to 14 KiB, and what goes before them to less than 2 KiB.
pub(super) const LIMIT: usize = 16 << 10;
/// The build folders that a report names: enough to see what fills a disk.
pub(super) const FOLDERS: usize = 10;
/// The most of a folder's name. Git allows a branch twice that.
pub(super) const FOLDER_NAME: usize = 100;
/// Between two reports.
const EVERY: Duration = Duration::from_secs(60);
/// A machine is away once three reports in a row did not come.
pub(super) const FRESH: Duration = Duration::from_secs(180);
/// The longest wait for the forge to take a report: the next is due then.
const SEND: Duration = Duration::from_secs(60);
/// The longest wait for td-mux, which asks its sessions one after another.
const LIST: Duration = Duration::from_secs(10);

/// The name of a machine or of an account: also what `td-mux://` and `ssh`
/// take for a host.
pub(super) fn valid(name: &str) -> bool {
    check_name(name).is_ok()
}

/// td-mux's own rule for the name of a session.
fn session(name: &str) -> bool {
    name.len() <= 32 && valid(name)
}

/// A report as its lines are, each a word and its values. The sessions are
/// the last of it.
#[derive(Default, Debug, PartialEq)]
pub(super) struct Report<'a> {
    /// What `--machine` gave.
    pub name: Option<&'a str>,
    pub host: Option<&'a str>,
    pub account: Option<&'a str>,
    /// The commit of the td system that runs.
    pub system: Option<Id>,
    /// The average of the last minute, and the cores.
    pub load: Option<(&'a str, u64)>,
    /// Free and in all, in MiB.
    pub memory: Option<(u64, u64)>,
    /// Free and in all, in GiB.
    pub disk: Option<(u64, u64)>,
    /// Its reviewer gives no reviews until a person acts: DESIGN.md, "When
    /// the reviewer needs you".
    pub paused: Option<()>,
    /// The largest build folders, in MiB and by branch.
    folders: [Option<(u64, &'a str)>; FOLDERS],
    /// Their lines, if td-mux could be asked.
    sessions: Option<&'a str>,
}

impl<'a> Report<'a> {
    /// Refuses a line that is not whole or says what its word cannot. A word
    /// from a later version is passed over. An empty text is a torn file.
    pub(super) fn parse(text: &'a str) -> Option<Self> {
        let mut report = Self::default();
        if text.is_empty() {
            return None;
        }
        let mut rest = text;
        while !rest.is_empty() {
            let (line, after) = rest.split_once('\n')?;
            rest = after;
            let (word, value) = line.split_once(' ')?;
            let name = || Some(value).filter(|name| valid(name));
            match word {
                "machine" => once(&mut report.name, name()?)?,
                "host" => once(&mut report.host, name()?)?,
                "account" => once(&mut report.account, name()?)?,
                "system" => once(&mut report.system, restart::commit(value)?)?,
                "load" => once(&mut report.load, load(value)?)?,
                "memory" => once(&mut report.memory, part(value)?)?,
                "disk" => once(&mut report.disk, part(value)?)?,
                "reviews" => once(&mut report.paused, (value == "paused").then_some(())?)?,
                "build-folders" => {
                    let found = folder(value)?;
                    if let Some(slot) = report.folders.iter_mut().find(|f| f.is_none()) {
                        *slot = Some(found);
                    }
                }
                "sessions" => {
                    report.sessions = Some(rest);
                    let mut count = 0;
                    for line in rest.split_terminator('\n') {
                        entry(line)?;
                        count += 1;
                    }
                    let whole = rest.is_empty() || rest.ends_with('\n');
                    return (whole && value.parse() == Ok(count)).then_some(report);
                }
                _ => {}
            }
        }
        Some(report)
    }

    /// The size in MiB and the name of each build folder.
    pub(super) fn folders(&self) -> impl Iterator<Item = (u64, &'a str)> + '_ {
        self.folders.iter().flatten().copied()
    }

    /// Each session's name and state.
    pub(super) fn sessions(&self) -> Option<impl Iterator<Item = (&'a str, &'a str)>> {
        Some(self.sessions?.lines().filter_map(entry))
    }

    /// Whether it lists any session.
    pub(super) fn lists(&self) -> bool {
        self.sessions.is_some_and(|s| !s.is_empty())
    }

    /// Whether both list the same sessions of one account, of which there
    /// are some.
    pub(super) fn repeats(&self, other: &Self) -> bool {
        self.lists()
            && (self.host, self.account, self.sessions)
                == (other.host, other.account, other.sessions)
    }
}

/// No word comes twice.
fn once<T>(slot: &mut Option<T>, value: T) -> Option<()> {
    let first = slot.is_none();
    first.then(|| *slot = Some(value))
}

fn load(value: &str) -> Option<(&str, u64)> {
    let (load, cores) = value.split_once(' ')?;
    let (whole, part) = load.split_once('.')?;
    let digits = |s: &str| (1..=9).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    (digits(whole) && digits(part)).then_some((load, cores.parse().ok()?))
}

/// What is free of something, and the whole of it.
fn part(value: &str) -> Option<(u64, u64)> {
    let (free, all) = value.split_once(' ')?;
    let (free, all) = (free.parse().ok()?, all.parse().ok()?);
    (free <= all).then_some((free, all))
}

/// What a branch's build folders take, and its name, which the machine says
/// and Git's rules or none may have shaped.
fn folder(value: &str) -> Option<(u64, &str)> {
    let (mib, name) = value.split_once(' ')?;
    let whole =
        (1..=FOLDER_NAME).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_graphic());
    whole.then_some((mib.parse().ok()?, name))
}

fn entry(line: &str) -> Option<(&str, &str)> {
    let (name, state) = line.strip_prefix("session ")?.split_once(' ')?;
    (session(name) && matches!(state, "attached" | "detached" | "unavailable"))
        .then_some((name, state))
}

/// Adds what `write` writes, if that is whole and the forge would take it.
fn add(
    out: &mut io::Cursor<&mut [u8]>,
    write: impl FnOnce(&mut io::Cursor<&mut [u8]>) -> io::Result<()>,
) {
    let start = out.position();
    let wrote = write(out).is_ok();
    let part = out.get_ref().get(start as usize..out.position() as usize);
    let part = part.and_then(|part| std::str::from_utf8(part).ok());
    if !wrote || part.and_then(Report::parse).is_none() {
        out.set_position(start);
    }
}

/// Writes the report of this machine and of the account that runs this, with
/// the disk that `dir` is on, the build `folders` and whether its reviewer is
/// `paused`. What cannot be told is left out, and what a program had not said
/// when all this is `over`.
fn gather<'a>(
    name: Option<&str>,
    dir: &Path,
    folders: &ready::Largest,
    paused: bool,
    over: impl Fn() -> bool,
    buf: &'a mut [u8; LIMIT],
) -> Result<&'a str, Failure> {
    let mut out = io::Cursor::new(buf.as_mut_slice());
    if let Some(name) = name {
        add(&mut out, |out| writeln!(out, "machine {name}"));
    }
    let mut text = [0; 256];
    let host = File::open("/proc/sys/kernel/hostname")
        .and_then(|file| Ok(crate::memory::read_text(file, &mut text)?.trim_end()));
    if let Ok(host) = host {
        add(&mut out, |out| writeln!(out, "host {host}"));
    }
    let mut text = [0; 256];
    let account = said(Command::new("id").arg("-un"), &over, &mut text).map(str::trim_end);
    if let Some(account) = account {
        add(&mut out, |out| writeln!(out, "account {account}"));
    }
    if let Some(commit) = restart::running().commit() {
        add(&mut out, |out| writeln!(out, "system {commit}"));
    }
    let mut text = [0; 256];
    let average = File::open("/proc/loadavg")
        .and_then(|file| Ok(crate::memory::read_text(file, &mut text)?.split_once(' ')));
    if let (Ok(Some((average, _))), Ok(cores)) = (average, std::thread::available_parallelism()) {
        add(&mut out, |out| writeln!(out, "load {average} {cores}"));
    }
    if let Ok((free, all)) = crate::memory::free_memory_mib() {
        add(&mut out, |out| writeln!(out, "memory {free} {all}"));
    }
    if let Ok((free, all)) = ready::disk(dir) {
        let (free, all) = (free >> 30, all >> 30);
        add(&mut out, |out| writeln!(out, "disk {free} {all}"));
    }
    if paused {
        add(&mut out, |out| writeln!(out, "reviews paused"));
    }
    for folder in folders.iter().flatten() {
        let (mib, name) = (folder.mib, folder.name.as_str());
        add(&mut out, |out| writeln!(out, "build-folders {mib} {name}"));
    }
    let mut text = [0; LIMIT];
    if let Some(list) = said(Command::new("td-mux").arg("list"), &over, &mut text) {
        add(&mut out, |out| sessions(list, out));
    }
    let used = out.position() as usize;
    if used == 0 {
        return Err(io::Error::other("this machine tells nothing of itself").into());
    }
    let text = buf.get(..used).ok_or_else(invalid)?;
    Ok(std::str::from_utf8(text).map_err(|_| invalid())?)
}

/// The lines of `td-mux list`, each a name, a tab and a state.
fn sessions(list: &str, out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "sessions {}", list.lines().count())?;
    for line in list.lines() {
        let (name, state) = line.split_once('\t').ok_or_else(invalid)?;
        writeln!(out, "session {name} {state}")?;
    }
    Ok(())
}

/// What a program says that succeeds in time and before all this is `over`.
/// More than a pipe holds would keep it from its end, and `buf` is smaller
/// than that.
fn said<'a>(program: &mut Command, over: impl Fn() -> bool, buf: &'a mut [u8]) -> Option<&'a str> {
    let mut child = program
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if !ended(&mut child, LIST, over) {
        return None;
    }
    crate::memory::read_text(child.stdout.take()?, buf).ok()
}

/// Whether `child` succeeds within `limit` and before `given_up`. It has
/// ended in any case.
pub(super) fn ended(child: &mut Child, limit: Duration, given_up: impl Fn() -> bool) -> bool {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < limit && !given_up() => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Whether the forge took `text`, which `child` sends it from its standard
/// input. A pipe holds the whole of it.
pub(super) fn sent(mut child: Child, text: &str, over: impl Fn() -> bool) -> bool {
    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut input| input.write_all(text.as_bytes()).is_ok());
    ended(&mut child, SEND, over) && wrote
}

/// Reports once a minute until `over`. A forge from before these reports
/// refuses them, which is said once: the work goes on all the same, and an
/// updated forge takes the next.
pub(super) fn keep_telling(
    name: Option<&str>,
    dir: &Path,
    paused: impl Fn() -> bool,
    tell: impl Fn(&str) -> bool,
    over: impl Fn() -> bool,
) {
    let mut taken = true;
    let mut told = true;
    while !over() {
        let mut buf = [0; LIMIT];
        let text = gather(name, dir, &ready::largest(), paused(), &over, &mut buf);
        // It may lack what there was no time for.
        if over() {
            break;
        }
        // Without one the forge was not asked.
        if text.is_err() && std::mem::take(&mut told) {
            let _ = writeln!(
                io::stderr().lock(),
                "td-forge: this machine cannot tell its state; its work goes on"
            );
        }
        let now = text.map_or(taken, &tell);
        if now != taken && !over() {
            taken = now;
            let word = if now { "takes" } else { "does not take" };
            let _ = writeln!(
                io::stderr().lock(),
                "td-forge: the forge {word} the report of this machine; its work goes on"
            );
        }
        let sent = Instant::now();
        while sent.elapsed() < EVERY && !over() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// The name after `--machine`.
pub(super) fn named(word: Option<OsString>) -> Result<String, Failure> {
    let name = word.and_then(|word| word.into_string().ok());
    name.filter(|name| valid(name)).ok_or(Failure::Review(
        "--machine takes the name you reach this machine by with ssh: up to 64 letters, \
         digits, '.', '_' and '-', the first a letter or a digit",
    ))
}

/// `machine report [--machine NAME] [DIR]` writes the report, for an agent's
/// key to send.
pub(crate) fn run(
    op: &str,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut first = args.next();
    let mut name = None;
    if first.as_deref().is_some_and(|word| word == "--machine") {
        name = Some(named(args.next())?);
        first = args.next();
    }
    if op != "report" || args.next().is_some() {
        return Err(Failure::Usage);
    }
    let dir = first.unwrap_or_else(|| ".".into());
    let mut buf = [0; LIMIT];
    // Only a worker looks for build folders.
    let folders = Default::default();
    let text = gather(
        name.as_deref(),
        Path::new(&dir),
        &folders,
        false,
        || false,
        &mut buf,
    )?;
    out.write_all(text.as_bytes())?;
    Ok(out.flush()?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_report_says_only_what_its_words_can() {
        let text = format!(
            "machine box-2\nhost td-server\naccount alex\nsystem {COMMIT}\nload 12.05 32\n\
             memory 900 64000\ndisk 90 900\nlater a b\nbuild-folders 5000 work/<b>\n\
             build-folders 0 a..\nsessions 2\nsession main attached\n\
             session a.b_c-1 detached\n"
        );
        let report = Report::parse(&text).unwrap();
        assert_eq!(report.name, Some("box-2"));
        assert_eq!(
            (report.host, report.account),
            (Some("td-server"), Some("alex"))
        );
        assert_eq!(report.system, restart::commit(COMMIT));
        assert_eq!(report.load, Some(("12.05", 32)));
        assert_eq!(
            (report.memory, report.disk),
            (Some((900, 64000)), Some((90, 900)))
        );
        let folders: Vec<_> = report.folders().collect();
        assert_eq!(folders, [(5000, "work/<b>"), (0, "a..")]);
        let mut sessions = report.sessions().unwrap();
        assert_eq!(sessions.next(), Some(("main", "attached")));
        assert_eq!(sessions.next(), Some(("a.b_c-1", "detached")));
        assert_eq!(sessions.next(), None);
        assert_eq!(Report::parse(""), None);
        // td-mux that could not be asked is not one without sessions.
        assert!(Report::parse("host a\n").unwrap().sessions().is_none());
        assert!(Report::parse("sessions 0\n").unwrap().sessions().is_some());
        let long = "x".repeat(65);
        for bad in [
            "host a",
            "host\n",
            "host \n",
            "host a b\n",
            "host -a\n",
            "host a/b\n",
            "host <b>\n",
            &format!("machine {long}\n"),
            "host a\nhost b\n",
            "account a;b\n",
            "system 01234\n",
            "load 1 2\n",
            "load 1.x 2\n",
            "load 1.0\n",
            "memory 3 2\n",
            "memory 3\n",
            "disk 1 2 3\n",
            "build-folders 1\n",
            "build-folders a b\n",
            "build-folders 1 \n",
            "build-folders 1 a b\n",
            "build-folders 1 a\x1b[1m\n",
            "build-folders 1 \u{e9}\n",
            &format!("build-folders 1 {}\n", "x".repeat(FOLDER_NAME + 1)),
            "sessions 1\n",
            "sessions 0\nsession a attached\n",
            "sessions 1\nsession a attached",
            "sessions 1\nsession a busy\n",
            "sessions 1\nsession a\x1b[1m attached\n",
            "sessions 1\nsession ../a attached\n",
            "sessions 1\nhost a\n",
            &format!("sessions 1\nsession {} attached\n", "x".repeat(33)),
        ] {
            assert_eq!(Report::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_most_that_td_mux_lists_fits() {
        let mut list = String::new();
        for n in 0..256 {
            list += &format!("{n:032}\tunavailable\n");
        }
        let name = "x".repeat(64);
        let mut buf = [0; LIMIT];
        let mut out = io::Cursor::new(buf.as_mut_slice());
        writeln!(out, "machine {name}\nhost {name}\naccount {name}").unwrap();
        writeln!(out, "system {COMMIT}{}", "0".repeat(24)).unwrap();
        writeln!(out, "load 123456789.00 {}", u64::MAX).unwrap();
        writeln!(out, "memory 1 {0}\ndisk 1 {0}", u64::MAX).unwrap();
        // One more than are kept.
        let folder = "x".repeat(FOLDER_NAME);
        for _ in 0..=FOLDERS {
            writeln!(out, "build-folders {} {folder}", u64::MAX).unwrap();
        }
        sessions(&list, &mut out).unwrap();
        let used = out.position() as usize;
        let text = std::str::from_utf8(buf.get(..used).unwrap()).unwrap();
        let report = Report::parse(text).unwrap();
        assert_eq!(report.sessions().unwrap().count(), 256);
        assert_eq!(report.folders().count(), FOLDERS);
        assert!(sessions("a detached\n", &mut io::sink()).is_err());
    }

    #[test]
    fn what_the_forge_would_refuse_is_left_out_alone() {
        let mut buf = [0; 64];
        let mut out = io::Cursor::new(buf.as_mut_slice());
        let long = "x".repeat(64);
        for line in [
            "host a b",
            "memory 3 2",
            "disk 1 2",
            "load 1",
            &long,
            "account a",
        ] {
            add(&mut out, |out| writeln!(out, "{line}"));
        }
        // Another td-mux, or one with more than fits.
        for list in [
            "work detached\n",
            "work\tbusy\n",
            &format!("{long}\tdetached\n"),
        ] {
            add(&mut out, |out| sessions(list, out));
        }
        add(&mut out, |out| sessions("work\tdetached\n", out));
        let used = out.position() as usize;
        assert_eq!(
            std::str::from_utf8(buf.get(..used).unwrap()).unwrap(),
            "disk 1 2\naccount a\nsessions 1\nsession work detached\n"
        );
    }

    #[test]
    fn a_program_that_fails_or_stays_says_nothing() {
        let mut buf = [0; 16];
        let mut sh = |line: &str| {
            let mut sh = Command::new("/bin/sh");
            said(sh.args(["-c", line]), || false, &mut buf).map(str::len)
        };
        assert_eq!(sh("echo abc"), Some(4));
        assert_eq!(sh("echo abc; exit 1"), None);
        assert_eq!(sh("echo 0123456789abcdef"), None);
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        assert!(!ended(&mut child, Duration::from_millis(100), || false));
        assert!(child.try_wait().unwrap().is_some());
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        assert!(!ended(&mut child, LIST, || true));
        let started = Instant::now();
        let mut sleep = Command::new("/bin/sleep");
        assert_eq!(said(sleep.arg("60"), || true, &mut buf), None);
        assert!(started.elapsed() < LIST);
    }

    /// A stop that comes while a report is made waits for none of it.
    #[test]
    fn what_is_over_reports_no_more() {
        let (asked, told) = (std::cell::Cell::new(0), std::cell::Cell::new(false));
        let tell = |_: &str| {
            told.set(true);
            true
        };
        let over = || asked.replace(asked.get() + 1) > 0;
        keep_telling(Some("box"), Path::new("."), || false, tell, over);
        assert!(!told.get() && asked.get() > 1);
    }

    #[test]
    fn this_machine_can_report() {
        let mut buf = [0; LIMIT];
        let folder = |mib, name| {
            let name = td_alloc::SmallText::copy(name).unwrap();
            Some(ready::Folder {
                mib,
                name,
                clone: 0,
            })
        };
        let mut folders: ready::Largest = Default::default();
        for (slot, folder) in folders
            .iter_mut()
            .zip([folder(900, "work/big"), folder(7, "small")])
        {
            *slot = folder;
        }
        let text = gather(
            Some("box"),
            Path::new("."),
            &folders,
            true,
            || false,
            &mut buf,
        )
        .ok()
        .unwrap();
        let report = Report::parse(text).unwrap();
        assert_eq!(report.name, Some("box"));
        assert_eq!(report.paused, Some(()));
        assert!(Report::parse("reviews paused\nreviews paused\n").is_none());
        assert!(Report::parse("reviews other\n").is_none());
        let folders: Vec<_> = report.folders().collect();
        assert_eq!(folders, [(900, "work/big"), (7, "small")]);
        assert!(report.load.is_some() && report.memory.is_some() && report.disk.is_some());
    }
}
