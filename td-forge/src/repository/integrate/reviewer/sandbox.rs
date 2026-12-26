//! One run of the CLI on a checkout, in td-builder's sandbox. The author
//! chose what it reads, so it sees the checkout, itself and its own state.
use super::*;
use std::os::unix::process::CommandExt;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

/// The longest reply: a review's text, and room for the last line.
pub(super) const REPLY: usize = opinion::MAX_TEXT + 256;
/// How much of its errors is kept for the log.
const ERRORS: usize = 2 << 10;
const TOOLS: &str = "/tools";
const HOME: &str = "/job/home";
const PROBE: &str = "--probe";
/// Between two looks at the memory of a run. Each reads the status of every
/// process of the machine.
const LOOK: Duration = Duration::from_secs(2);

/// What a program needs of the host beside its system directories, most
/// of it to name and trust servers.
const HOST: &[&str] = &[
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/pki",
    "/etc/resolv.conf",
    "/etc/ssl",
    // Where the library links of a td devbox lead (DEVBOXES.md, "Foreign
    // glibc programs").
    "/run/native-glibc",
];

/// Read `input` to its end or until `buf` is full, which says that it is
/// too long.
fn fill(mut input: impl Read, buf: &mut [u8], full: &AtomicBool) -> io::Result<usize> {
    let mut used = 0;
    loop {
        let rest = buf.get_mut(used..).ok_or_else(invalid)?;
        if rest.is_empty() {
            full.store(true, Ordering::Relaxed);
            return Ok(used);
        }
        match input.read(rest) {
            Ok(0) => return Ok(used),
            Ok(n) => used += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Read `input` to its end and keep the last of it.
fn tail(mut input: impl Read, kept: &mut [u8; ERRORS]) -> io::Result<usize> {
    let mut used = 0;
    let mut part = [0; 512];
    loop {
        let n = match input.read(&mut part) {
            Ok(0) => return Ok(used),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let excess = (used + n).saturating_sub(ERRORS);
        kept.copy_within(excess..used, 0);
        used -= excess;
        kept.get_mut(used..used + n)
            .ok_or_else(invalid)?
            .copy_from_slice(part.get(..n).ok_or_else(invalid)?);
        used += n;
    }
}

/// A process: its ID, its parent's, what it holds in KiB, and whether it
/// belongs to the run.
type Process = (u32, u32, u64, bool);

/// The parent and resident memory that `/proc/PID/status` names.
fn process(status: &[u8]) -> Option<(u32, u64)> {
    let field = |name: &[u8]| {
        let line = status
            .split(|b| *b == b'\n')
            .find_map(|line| line.strip_prefix(name))?;
        std::str::from_utf8(line)
            .ok()?
            .split_ascii_whitespace()
            .next()?
            .parse()
            .ok()
    };
    let parent = u32::try_from(field(b"PPid:")?).ok()?;
    // One that has ended holds none.
    Some((parent, field(b"VmRSS:").unwrap_or(0)))
}

/// What `root` and all that descends from it hold.
fn family(all: &mut [Process], root: u32) -> u64 {
    all.sort_unstable_by_key(|p| p.0);
    loop {
        let mut grew = false;
        for at in 0..all.len() {
            let Some(&(id, parent, _, false)) = all.get(at) else {
                continue;
            };
            let of = all.binary_search_by_key(&parent, |p| p.0).ok();
            if id == root || of.and_then(|of| all.get(of)).is_some_and(|p| p.3) {
                if let Some(process) = all.get_mut(at) {
                    process.3 = true;
                    grew = true;
                }
            }
        }
        if !grew {
            return all.iter().filter(|p| p.3).map(|p| p.2).sum();
        }
    }
}

/// The memory of `root` and all that descends from it now, in KiB. What two
/// of them share counts twice.
fn memory(admission: &impl Reservations, all: &mut Vec<Process>, root: u32) -> io::Result<u64> {
    all.clear();
    let mut path = [0; 32];
    let mut status = [0; 4096];
    for entry in fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(id) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let path =
            format_into(&mut path, format_args!("/proc/{id}/status")).map_err(|_| invalid())?;
        // It may have ended since.
        let read = File::open(path).and_then(|mut file| file.read(&mut status));
        let found = read.ok().and_then(|n| process(status.get(..n)?));
        if let Some((parent, held)) = found {
            td_alloc::push_in(admission, all, (id, parent, held, false))
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        }
    }
    Ok(family(all, root))
}

impl Reviewer<'_> {
    /// The sandbox around `work/job`, up to the words of the command.
    fn sandbox(&self, work: &Path) -> Result<Command, Failure> {
        use std::os::unix::fs::MetadataExt;
        let mut buf = [0; 4096];
        let job = ready::child_path(work, "job", &mut buf)?;
        let mut buf = [0; 4096];
        // Programs that look their account up find the home they may use.
        let passwd = ready::child_path(work, "passwd", &mut buf)?;
        let meta = work.metadata()?;
        writeln!(
            File::create_new(passwd)?,
            "reviewer:x:{}:{}:reviewer:{HOME}:/bin/sh",
            meta.uid(),
            meta.gid()
        )?;
        let (name, program) = self.config.program(&self.home)?;
        let mut cmd = Command::new(self.config.builder);
        cmd.current_dir(job)
            .env_clear()
            .args(["host-sandbox", "--job-cwd", "--share-network"]);
        crate::job_runtime::configure(&mut cmd)?;
        let mut show = |from: &Path, to: &Path| {
            cmd.arg("--store-item-at").arg(from).arg(to);
        };
        for path in HOST {
            if Path::new(path).try_exists()? {
                show(Path::new(path), Path::new(path));
            }
        }
        show(passwd, Path::new("/etc/passwd"));
        show(&std::env::current_exe()?, Path::new("/tools/td-forge"));
        let mut buf = [0; 4096];
        show(
            &program,
            ready::child_path(Path::new("/tools/cli"), name, &mut buf)?,
        );
        let mut buf = [0; 4096];
        let objects = self.path("base.git/objects", &mut buf)?;
        if objects.try_exists()? {
            show(objects, objects);
        }
        for state in self.config.states() {
            let mut to = [0; 4096];
            cmd.arg("--bind-at")
                .arg(self.state(state)?)
                .arg(ready::child_path(Path::new(HOME), state, &mut to)?);
        }
        cmd.args(["--", "/tools/td-forge", "reviewer-child"]);
        Ok(cmd)
    }

    /// Run the command on the checkout in `work/job`. Its reply's length, or
    /// none if `ended` stopped it. `peak` is the most memory it was seen to
    /// hold, in KiB.
    pub(super) fn run(
        &self,
        admission: &impl Reservations,
        work: &Path,
        offer: &Offer,
        reply: &mut [u8],
        peak: &mut u64,
        ended: &mut dyn FnMut() -> bool,
    ) -> Result<Option<usize>, Failure> {
        let (name, _) = self.config.program(&self.home)?;
        let mut cmd = self.sandbox(work)?;
        cmd.arg(name);
        for word in self.config.command.split_ascii_whitespace().skip(1) {
            cmd.arg(match word {
                "{prompt}" => offer.prompt.as_str(),
                "{model}" => self.config.model,
                "{effort}" => self.config.effort,
                word => word,
            });
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (output, errors) = (child.stdout.take(), child.stderr.take());
        let (output, errors) = (output.ok_or_else(invalid)?, errors.ok_or_else(invalid)?);
        let end = Instant::now() + Duration::from_secs(self.config.timeout);
        let full = AtomicBool::new(false);
        let mut kept = [0; ERRORS];
        let mut said = Err(io::Error::other("no reader ran"));
        let mut noted = Ok(0);
        let mut why = None;
        let mut stopped = false;
        let (mut processes, mut looked) = (Vec::new(), None::<Instant>);
        let status = std::thread::scope(|scope| {
            let start = |name: &str| std::thread::Builder::new().name(name.into());
            let readers = [
                start("reply").spawn_scoped(scope, || said = fill(output, reply, &full)),
                start("errors").spawn_scoped(scope, || noted = tail(errors, &mut kept)),
            ];
            if readers.iter().any(Result::is_err) {
                why = Some("no thread could read the command's output");
            }
            loop {
                if full.load(Ordering::Relaxed) {
                    why = Some("the reply is longer than a review's text may be");
                } else if Instant::now() >= end {
                    why = Some("the command did not end in time");
                }
                if why.is_some() {
                    // The sandbox's processes end with it.
                    let _ = child.kill();
                    return child.wait();
                }
                match child.try_wait() {
                    Ok(None) if ended() => {
                        stopped = true;
                        // As above.
                        let _ = child.kill();
                        return child.wait();
                    }
                    Ok(None) => {
                        if looked.is_none_or(|at| at.elapsed() >= LOOK) {
                            let held = memory(admission, &mut processes, child.id());
                            *peak = (*peak).max(held.unwrap_or(0));
                            looked = Some(Instant::now());
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Ok(Some(status)) => return Ok(status),
                    Err(e) => return Err(e),
                }
            }
        })?;
        if stopped {
            return Ok(None);
        }
        if full.load(Ordering::Relaxed) {
            why = Some("the reply is longer than a review's text may be");
        }
        if why.is_none() && !status.success() {
            why = Some("the command failed");
        }
        if let Some(why) = why {
            let note = kept.get(..noted?).ok_or_else(invalid)?;
            eprintln!(
                "td-forge reviewer: {}: its errors ended: {}",
                offer.topic.escape_debug(),
                note.escape_ascii()
            );
            return Err(wrong(why));
        }
        Ok(Some(said?))
    }

    /// Have the CLI say its version in the sandbox, which uses no model, to
    /// see that both start.
    pub(super) fn probe(&self) -> Result<(), Failure> {
        let work = td_fs::TempDir::new_in(self.dir, "probe")?;
        let mut buf = [0; 4096];
        let job = ready::child_path(work.path(), "job", &mut buf)?;
        fs::create_dir(job)?;
        fs::create_dir(ready::child_path(job, "repo", &mut [0; 4096])?)?;
        let done = self
            .sandbox(work.path())?
            .arg(PROBE)
            .arg(self.config.program(&self.home)?.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()?;
        if !done.success() {
            return Err(wrong(
                "the CLI did not start in the sandbox: `builder` needs `host-sandbox --share-network`, and the CLI `--version`",
            ));
        }
        Ok(work.cleanup()?)
    }
}

/// Inside: enter the checkout and become the command.
pub(crate) fn child(mut args: impl Iterator<Item = OsString>) -> Result<ExitCode, Failure> {
    if std::env::var("TD_HOST_SANDBOX").as_deref() != Ok("1")
        || std::env::var("HOME").as_deref() != Ok(HOME)
        || std::env::current_dir()? != Path::new("/job")
    {
        return Err(Failure::Usage);
    }
    let mut name = args.next().ok_or(Failure::Usage)?;
    let probe = name == PROBE;
    if probe {
        name = args.next().ok_or(Failure::Usage)?;
    }
    fs::create_dir_all(HOME)?;
    std::env::set_current_dir("repo")?;
    let mut buf = [0; 4096];
    let cli = ready::child_path(Path::new(TOOLS), "cli", &mut buf)?;
    let mut buf = [0; 4096];
    let program = ready::child_path(cli, arg(&name)?, &mut buf)?;
    let mut cmd = Command::new(program);
    if probe {
        cmd.arg("--version");
    }
    Err(cmd.args(args).exec().into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_is_whole_or_too_long() {
        for (len, over) in [(0, false), (7, false), (8, true), (9, true)] {
            let full = AtomicBool::new(false);
            let used = fill(&[1; 9][..len], &mut [0; 8], &full).unwrap();
            assert_eq!((used, full.into_inner()), (len.min(8), over), "{len}");
        }
    }

    #[test]
    fn a_run_holds_what_its_descendants_do() {
        let status = b"Name:\tagy\nPid:\t9\nPPid:\t7\nVmHWM:\t 90 kB\nVmRSS:\t 80 kB\n";
        assert_eq!(process(status), Some((7, 80)));
        assert_eq!(process(b"PPid:\t2\n"), Some((2, 0)));
        assert_eq!(process(b"Name:\tx\n"), None);
        // A child may have a lower ID than its parent, and 5 is no part.
        let mut all = [(9, 7, 10, false), (3, 9, 100, false), (7, 1, 1, false)];
        assert_eq!(family(&mut all, 7), 111);
        let mut all = [(5, 1, 1000, false), (7, 1, 1, false), (8, 5, 9, false)];
        assert_eq!(family(&mut all, 7), 1);
        let own = std::process::id();
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let mut processes = Vec::new();
        let mut held = |root| memory(&td_alloc::Alloc::UNLIMITED, &mut processes, root).unwrap();
        let (all, one) = (held(own), held(child.id()));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(one > 0 && all > one, "{all} {one}");
    }

    #[test]
    fn the_end_of_its_errors_is_kept() {
        for len in [0, 5, 512, ERRORS - 1, ERRORS, ERRORS + 1, 3 * ERRORS + 77] {
            let all: Vec<_> = (0..len).map(|n| (n % 251) as u8).collect();
            let mut kept = [0; ERRORS];
            let used = tail(all.as_slice(), &mut kept).unwrap();
            assert_eq!(&kept[..used], &all[len.saturating_sub(ERRORS)..], "{len}");
        }
    }
}
