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
    /// none if `ended` stopped it.
    pub(super) fn run(
        &self,
        work: &Path,
        prompt: &str,
        reply: &mut [u8],
        ended: &mut dyn FnMut() -> bool,
    ) -> Result<Option<usize>, Failure> {
        let (name, _) = self.config.program(&self.home)?;
        let mut cmd = self.sandbox(work)?;
        cmd.arg(name);
        for word in self.config.command.split_ascii_whitespace().skip(1) {
            cmd.arg(match word {
                "{prompt}" => prompt,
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
                    Ok(None) => std::thread::sleep(Duration::from_millis(100)),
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
                "td-forge reviewer: its errors ended: {}",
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
    fn the_end_of_its_errors_is_kept() {
        for len in [0, 5, 512, ERRORS - 1, ERRORS, ERRORS + 1, 3 * ERRORS + 77] {
            let all: Vec<_> = (0..len).map(|n| (n % 251) as u8).collect();
            let mut kept = [0; ERRORS];
            let used = tail(all.as_slice(), &mut kept).unwrap();
            assert_eq!(&kept[..used], &all[len.saturating_sub(ERRORS)..], "{len}");
        }
    }
}
