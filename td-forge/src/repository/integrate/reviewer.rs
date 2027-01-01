//! The program that serves the reviews the forge asks for, on a machine
//! where an agent's CLI is signed in (DESIGN.md, "The reviewer").
use super::*;
use jobs::Inquiry;
use opinion::wanted::RUNS;
use std::fs::{self, TryLockError};
use std::path::{Component, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use td_alloc::SmallText;
mod sandbox;
mod several;
mod switch;
pub(crate) use sandbox::child;
use several::{Called, Who};

/// Where user-installed tools put theirs, below the home. A service's
/// `PATH` has the system's alone.
const LOCAL_BIN: &str = ".local/bin";
const CONF: &str = "reviewer.conf";
/// What `reviewer status` shows, one text each, and the longest of them.
const REVIEWED_LAST: &str = "last-review";
const FAILED_LAST: &str = "last-failure";
const UNASKED: &str = "unasked";
/// The commits of the first push that the CLI failed on since it last gave a
/// verdict.
const FAILING: &str = "failing";
/// There while no work is taken until a person acts, and says why.
const PAUSED: &str = "paused";
/// Room for a push's commits, some 1500. More are compared with none.
const COMMITS: usize = 64 << 10;
const NOTE: usize = 10 << 10;
/// What the forge lets a request for work wait, below its limit.
const WAIT: &str = "40";
const CONFIG: usize = 8 << 10;
const PROMPT: usize = 16 << 10;
/// The longest run of the command, within the time the forge allows.
const LONGEST: u64 = 1800;
/// A run that failed is asked for once more. Not at once, since what
/// ended it may end the next as well.
const REST: Duration = Duration::from_secs(30);
/// Between two questions whether a review that runs is still wanted.
const ASK: Duration = Duration::from_secs(30);
/// Before a review is handed in again that the forge had no room or time
/// for: it asked its store for 20 s itself.
const LATER: Duration = Duration::from_secs(10);

/// A problem whose words the operator reads.
fn wrong(why: &'static str) -> Failure {
    Failure::Review(why)
}

/// `reviewer.conf`: a key and its value on each line.
struct Config<'a> {
    /// The forge as `ssh` names it, and its project.
    forge: &'a str,
    project: &'a str,
    /// The SSH key of the role `reviewer NAME`.
    key: &'a str,
    /// The `td-builder` whose sandbox the command runs in.
    builder: &'a str,
    /// The CLI and its arguments, `{model}`, `{effort}` and `{prompt}`
    /// standing for theirs.
    command: &'a str,
    model: &'a str,
    effort: &'a str,
    timeout: u64,
    /// How many reviews run at once.
    parallel: usize,
    text: &'a str,
}

fn lines(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.split_once(' ').map_or((l, ""), |(k, v)| (k, v.trim())))
}

/// A word for `ssh` and for the shell Git gives it to.
fn plain(s: &str) -> bool {
    (1..=255).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@+/-".contains(&b))
}

/// A directory of the account's home, by its path within it.
fn state(s: &str) -> bool {
    let path = Path::new(s);
    !s.is_empty()
        && path.components().all(|c| matches!(c, Component::Normal(_)))
        && !path.starts_with(".ssh")
}

impl<'a> Config<'a> {
    fn parse(text: &'a str) -> Result<Self, Failure> {
        let mut config = Self {
            forge: "",
            project: "",
            key: "",
            builder: "",
            command: "",
            model: "",
            effort: "",
            timeout: 0,
            parallel: 0,
            text,
        };
        for (key, value) in lines(text) {
            let whole = |s: &str| plain(s) && s.starts_with('/');
            let (slot, good) = match key {
                "forge" => (&mut config.forge, plain(value) && !value.contains('/')),
                "project" => (&mut config.project, plain(value) && !value.contains('/')),
                "key" => (&mut config.key, whole(value)),
                "builder" => (&mut config.builder, whole(value)),
                "command" => (
                    &mut config.command,
                    value.split_ascii_whitespace().any(|w| w == "{prompt}")
                        && !value.starts_with('{')
                        && !value.contains(char::is_control),
                ),
                "model" => (&mut config.model, opinion::valid_model(value)),
                "effort" => (&mut config.effort, opinion::valid_effort(value)),
                "timeout" => {
                    let seconds = revision_number(value).ok().filter(|n| *n <= LONGEST);
                    let (0, Some(seconds)) = (config.timeout, seconds) else {
                        return Err(wrong(
                            "reviewer.conf: `timeout` is one number of seconds, at most 1800",
                        ));
                    };
                    config.timeout = seconds;
                    continue;
                }
                "parallel" => {
                    let runs = value.parse().ok().filter(|n| (1..=RUNS).contains(n));
                    let (0, Some(runs)) = (config.parallel, runs) else {
                        return Err(wrong(
                            "reviewer.conf: `parallel` is one number of reviews, at most 4",
                        ));
                    };
                    config.parallel = runs;
                    continue;
                }
                "state" if state(value) => continue,
                "state" => {
                    return Err(wrong(
                        "reviewer.conf: `state` is a path within the home, and never .ssh",
                    ))
                }
                _ => return Err(wrong("reviewer.conf: a line starts with no known key")),
            };
            if !good || !slot.is_empty() {
                return Err(wrong("reviewer.conf: a value is malformed or given twice"));
            }
            *slot = value;
        }
        let needed = [
            config.forge,
            config.project,
            config.key,
            config.builder,
            config.command,
            config.model,
            config.effort,
        ];
        if needed.contains(&"") {
            return Err(wrong(
                "reviewer.conf: forge, project, key, builder, command, model and effort are all needed",
            ));
        }
        if config.timeout == 0 {
            config.timeout = LONGEST;
        }
        config.parallel = config.parallel.max(1);
        Ok(config)
    }

    /// What the command keeps between runs, its login included.
    fn states(&self) -> impl Iterator<Item = &'a str> {
        lines(self.text)
            .filter(|(k, _)| *k == "state")
            .map(|(_, v)| v)
    }

    fn program(&self, home: &Path) -> Result<(&'a str, PathBuf), Failure> {
        const MISSING: &str = "reviewer.conf: `command` names no program that can run";
        let word = self
            .command
            .split_ascii_whitespace()
            .next()
            .ok_or(wrong(MISSING))?;
        let path = if word.contains('/') {
            Some(PathBuf::from(word))
        } else {
            let mut buf = [0; 4096];
            let local = ready::child_path(home, LOCAL_BIN, &mut buf)?;
            td_fs::executable_on_path(word)
                .or_else(|| td_fs::executable_in(Some(local.as_os_str()), word))
        };
        let path = path
            .and_then(|p| p.canonicalize().ok())
            .ok_or(wrong(MISSING))?;
        managed::executable(&path).map_err(|_| wrong(MISSING))?;
        let name = Path::new(word).file_name().and_then(|n| n.to_str());
        Ok((name.ok_or(wrong(MISSING))?, path))
    }
}

struct Reviewer<'a> {
    config: Config<'a>,
    /// The program's own directory: the configuration, a copy of main and
    /// the checkouts under review.
    dir: &'a Path,
    home: &'a Path,
    /// Held to bring the copy of main up to date.
    base: Mutex<()>,
    /// Held to count a failure of the CLI.
    failures: Mutex<()>,
}

fn home() -> Result<PathBuf, Failure> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(wrong("HOME is not set"))
}

/// Give a program nothing of this one's environment but these.
fn bare(cmd: &mut Command) -> &mut Command {
    cmd.env_clear();
    for name in ["PATH", "HOME"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd
}

fn finished(mut child: Child) -> Result<Option<i32>, Failure> {
    drop(child.stdin.take());
    Ok(child.wait()?.code())
}

fn format_of(id: Id) -> Format {
    match id {
        Id::Sha1(_) => Format::Sha1,
        Id::Sha256(_) => Format::Sha256,
    }
}

/// A review to give, as the forge named it.
struct Offer {
    topic: String,
    tip: Id,
    main: Id,
    /// The push's commits on that main, as they would land.
    result: Id,
    prompt: String,
}

impl Offer {
    /// Read the reply to a request for work.
    fn read(admission: &impl Reservations, mut input: impl Read) -> Result<Option<Self>, Failure> {
        let mut buf = [0; 512];
        let mut used = 0;
        loop {
            let byte = buf.get_mut(used).ok_or_else(invalid)?;
            input.read_exact(std::slice::from_mut(byte))?;
            if *byte == b'\n' {
                break;
            }
            used += 1;
        }
        let line =
            std::str::from_utf8(buf.get(..used).ok_or_else(invalid)?).map_err(|_| invalid())?;
        if line == "none" {
            crate::require_eof(input)?;
            return Ok(None);
        }
        let mut words = line.split(' ');
        let mut word = || words.next().ok_or_else(invalid);
        if word()? != "wanted" {
            return Err(invalid().into());
        }
        let topic = word()?;
        let id = |s: &str| {
            Id::from_hex(Format::Sha1, s)
                .or_else(|| Id::from_hex(Format::Sha256, s))
                .ok_or_else(invalid)
        };
        let (tip, main, result) = (id(word()?)?, id(word()?)?, id(word()?)?);
        let size = word()?.parse::<usize>().map_err(|_| invalid())?;
        if words.next().is_some()
            || !submittable(topic)
            || format_of(tip) != format_of(main)
            || format_of(result) != format_of(main)
            || !(1..=PROMPT).contains(&size)
        {
            return Err(invalid().into());
        }
        let topic = td_alloc::string_in(admission, topic).map_err(|_| refs::Error::Allocation)?;
        let mut text =
            td_alloc::filled_vec(admission, size, 0u8).map_err(|_| refs::Error::Allocation)?;
        input.read_exact(&mut text)?;
        crate::require_eof(input)?;
        let prompt = String::from_utf8(text).map_err(|_| invalid())?;
        if prompt.contains('\0') {
            return Err(invalid().into());
        }
        Ok(Some(Self {
            topic,
            tip,
            main,
            result,
            prompt,
        }))
    }
}

const VERDICTS: &[&str] = &["approve", "comment", "wait"];

/// The text of a review and its verdict: the reply's last line, and
/// exactly that.
fn verdict(reply: &[u8]) -> Option<(&str, &'static str)> {
    let reply = std::str::from_utf8(reply).ok()?.trim_end();
    let (text, last) = reply.rsplit_once('\n').unwrap_or(("", reply));
    let text = text.trim();
    let word = last.strip_prefix("VERDICT ")?;
    let verdict = VERDICTS.iter().copied().find(|v| *v == word)?;
    let says = !text.is_empty() && !text.contains('\0') && text.len() <= opinion::MAX_TEXT;
    says.then_some((text, verdict))
}

/// A review that runs, as the forge is told of it.
struct Run<'scope> {
    topic: SmallText<211>,
    tip: Id,
    thread: std::thread::ScopedJoinHandle<'scope, ()>,
}

/// The most memory a review's command was seen to hold, in KiB, and how what
/// it said ended if it failed.
struct Spent {
    peak: u64,
    /// It gave no verdict, and nobody stopped it.
    failed: bool,
    end: [u8; 1 << 10],
    used: usize,
}

impl Default for Spent {
    fn default() -> Self {
        Self {
            peak: 0,
            failed: false,
            end: [0; 1 << 10],
            used: 0,
        }
    }
}

impl Spent {
    fn failed(&mut self, text: &[u8]) {
        self.failed = true;
        let text = text.trim_ascii();
        let last = text.get(text.len().saturating_sub(self.end.len())..);
        let last = last.unwrap_or_default();
        self.used = last.len();
        for (to, from) in self.end.iter_mut().zip(last) {
            *to = *from;
        }
    }

    fn said(&self) -> &[u8] {
        self.end.get(..self.used).unwrap_or_default()
    }
}

/// The words of `e` that fit, for a note.
fn told<'b>(e: &Failure, buf: &'b mut [u8]) -> &'b str {
    let mut out = io::Cursor::new(&mut *buf);
    let _ = crate::report(e, &mut out);
    let used = out.position() as usize;
    let text = buf.get(..used).unwrap_or_default();
    std::str::from_utf8(text).unwrap_or_default().trim_end()
}

/// A thread for the next review. The forge counts a review once it offers
/// it, so what may fail to start is there before.
struct Idle<'scope> {
    hand: std::sync::mpsc::SyncSender<Offer>,
    thread: std::thread::ScopedJoinHandle<'scope, ()>,
}

impl<'scope> Idle<'scope> {
    fn give(self, offer: Offer) -> Result<Run<'scope>, Failure> {
        let topic = SmallText::copy(&offer.topic).ok_or_else(invalid)?;
        let tip = offer.tip;
        self.hand.send(offer).map_err(|_| invalid())?;
        Ok(Run {
            topic,
            tip,
            thread: self.thread,
        })
    }
}

impl Reviewer<'_> {
    fn path<'b>(&self, name: &str, buf: &'b mut [u8; 4096]) -> io::Result<&'b Path> {
        ready::child_path(self.dir, name, buf)
    }

    fn ssh(&self, request: std::fmt::Arguments<'_>) -> Result<Command, Failure> {
        // Room for a question that names every run.
        let mut buf = [0; 2048];
        let request = format_into(&mut buf, request).map_err(|_| invalid())?;
        let mut cmd = Command::new("ssh");
        bare(&mut cmd)
            .args(["-T", "-i", self.config.key])
            .args(OPTIONS.iter().flat_map(|o| ["-o", o]))
            .args([self.config.forge, request]);
        Ok(cmd)
    }

    /// Ask for work and name the reviews that `runs` holds: the forge ends
    /// every other. It answers at once with `test`, taking nothing.
    fn next(
        &self,
        admission: &impl Reservations,
        wait: &str,
        runs: &[Option<Run<'_>>],
    ) -> Result<Option<Offer>, Failure> {
        let mut names = [0; 1536];
        let mut out = io::Cursor::new(names.as_mut_slice());
        for run in runs.iter().flatten() {
            write!(out, " {} {}", run.topic.as_str(), run.tip)?;
        }
        let used = out.position() as usize;
        let names = names.get(..used).and_then(|n| std::str::from_utf8(n).ok());
        let names = names.ok_or_else(invalid)?;
        let mut child = self
            .ssh(format_args!(
                "review-next {} {wait}{names}",
                self.config.project
            ))?
            // Held open: its end tells the forge that nobody waits.
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdout.take().ok_or_else(invalid)?;
        let offer = Offer::read(admission, input);
        if finished(child)? != Some(0) {
            return Err(wrong("the forge did not answer a request for work"));
        }
        offer
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Result<(), Failure> {
        self.git_into(dir, args, Stdio::null())
    }

    fn git_into(&self, dir: &Path, args: &[&str], out: Stdio) -> Result<(), Failure> {
        let mut ssh = [0; 1024];
        let mut words = io::Cursor::new(ssh.as_mut_slice());
        write!(words, "ssh -i {}", self.config.key)?;
        for option in OPTIONS {
            write!(words, " -o {option}")?;
        }
        let used = words.position() as usize;
        let ssh =
            std::str::from_utf8(ssh.get(..used).ok_or_else(invalid)?).map_err(|_| invalid())?;
        let done = bare(&mut Command::new("git"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_SSH_COMMAND", ssh)
            .arg("-C")
            .arg(dir)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(out)
            .status()?;
        if !done.success() {
            return Err(wrong("Git could not make the checkout"));
        }
        Ok(())
    }

    fn fetch(&self, dir: &Path, spec: std::fmt::Arguments<'_>) -> Result<(), Failure> {
        let (mut from, mut buf) = ([0; 1024], [0; 1024]);
        let from = format_into(
            &mut from,
            format_args!("{}:{}", self.config.forge, self.config.project),
        )
        .map_err(|_| invalid())?;
        let spec = format_into(&mut buf, spec).map_err(|_| invalid())?;
        self.git(
            dir,
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
                from,
                spec,
            ],
        )
    }

    /// Get the offered commits as they would land, as a bundle on main.
    fn download(&self, bundle: &Path, offer: &Offer) -> Result<(), Failure> {
        let request = format_args!(
            "review-bundle {} {} {} {}",
            self.config.project, offer.topic, offer.tip, offer.main
        );
        let mut child = self
            .ssh(request)?
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdout.take().ok_or_else(invalid)?;
        let most = td_git::pack::MAX_PACK as u64 + 512;
        let mut file = File::create_new(bundle)?;
        let copied = io::copy(&mut input.take(most + 1), &mut file);
        // What it still sends finds nobody, so it ends.
        let done = finished(child)?;
        if copied? > most || done != Some(0) {
            return Err(wrong(
                "the forge did not give the commits: the branch or main moved on",
            ));
        }
        Ok(())
    }

    /// Check the offered commits out below `job`. It has main, the review
    /// and no remote; main's objects stay in the program's own copy.
    fn check_out(&self, work: &Path, job: &Path, offer: &Offer) -> Result<(), Failure> {
        let mut buf = [0; 48];
        let format = format_into(
            &mut buf,
            format_args!("--object-format={}", format_of(offer.tip).name()),
        )
        .map_err(|_| invalid())?;
        let mut buf = [0; 4096];
        let base = self.path("base.git", &mut buf)?;
        {
            let _turn = self.base.lock().unwrap_or_else(PoisonError::into_inner);
            if !base.try_exists()? {
                self.git(
                    self.dir,
                    &["init", "-q", "--template=", format, "--bare", "base.git"],
                )?;
            }
            self.fetch(base, format_args!("+{MAIN}:{MAIN}"))?;
        }
        self.git(
            job,
            &["init", "-q", "--template=", format, "-b", "main", "repo"],
        )?;
        let mut buf = [0; 4096];
        let repo = ready::child_path(job, "repo", &mut buf)?;
        let (mut from, mut to) = ([0; 4096], [0; 4096]);
        let mut objects = File::create_new(ready::child_path(
            repo,
            ".git/objects/info/alternates",
            &mut to,
        )?)?;
        let from = self.path("base.git/objects", &mut from)?;
        writeln!(objects, "{}", from.to_str().ok_or_else(invalid)?)?;
        let (mut result, mut main) = ([0; 64], [0; 64]);
        let result = schedule::hex(&mut result, offer.result)?;
        let main = schedule::hex(&mut main, offer.main)?;
        self.git(repo, &["update-ref", MAIN, main])?;
        let mut buf = [0; 4096];
        let bundle = ready::child_path(work, "commits.bundle", &mut buf)?;
        self.download(bundle, offer)?;
        let bundle = bundle.to_str().ok_or_else(invalid)?;
        let mut buf = [0; 128];
        let spec = format_args!("+refs/heads/candidate:{REVIEWED}");
        let spec = format_into(&mut buf, spec).map_err(|_| invalid())?;
        self.git(
            repo,
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--no-write-fetch-head",
                bundle,
                spec,
            ],
        )?;
        // Only what was offered is reviewed.
        self.git(repo, &["update-ref", REVIEWED, result, result])
            .map_err(|_| wrong("the forge gave other commits than it offered"))?;
        self.git(repo, &["checkout", "-q", "--detach", result])
    }

    /// Ask whether the forge still takes a review of the offered push.
    fn ask(&self, offer: &Offer, answer: Stdio) -> Result<Child, Failure> {
        Ok(self
            .ssh(format_args!(
                "review-stands {} {} {}",
                self.config.project, offer.topic, offer.tip
            ))?
            .stdin(Stdio::null())
            .stdout(answer)
            .stderr(Stdio::null())
            .spawn()?)
    }

    /// Hand the review in: whether the forge took it, or false if it needs
    /// none of this push any more. What passes by itself is waited for.
    fn post(&self, offer: &Offer, text: &str, verdict: &str) -> Result<bool, Failure> {
        let config = &self.config;
        let mut wanted = Inquiry::new(ASK, |answer| self.ask(offer, answer));
        let (mut left, mut said) = (2u8, false);
        loop {
            let mut child = self
                .ssh(format_args!(
                    "review {} {} {} {} {verdict} {} {}",
                    config.project, offer.topic, offer.tip, offer.main, config.model, config.effort
                ))?
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?;
            let sent = child
                .stdin
                .take()
                .ok_or_else(invalid)?
                .write_all(text.as_bytes());
            match finished(child)? {
                Some(0) if sent.is_ok() => return Ok(true),
                // `ssh` itself failed, not the forge.
                Some(255) | None if left > 0 => {
                    left -= 1;
                    std::thread::sleep(Duration::from_secs(5));
                }
                Some(status) if status == i32::from(crate::LATER) => {
                    left = 2;
                    if !std::mem::replace(&mut said, true) {
                        eprintln!(
                            "{Who}: {}: the forge has no room or time for the review, \
                             it is kept and handed in again",
                            offer.topic.escape_debug()
                        );
                    }
                    let begun = Instant::now();
                    while begun.elapsed() < LATER {
                        if wanted.ended() {
                            return Ok(false);
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
                _ => return Err(wrong("the forge did not take the review")),
            }
        }
    }

    /// Keep a line for `reviewer status`, with its time. Without it the work
    /// goes on as ever.
    fn note(&self, name: &str, text: std::fmt::Arguments<'_>) {
        if let Err(e) = note(self.dir, name, text) {
            report(None, e);
        }
    }

    /// Whether the forge answers: said when that changes, and kept meanwhile.
    fn asked(&self, answered: Result<(), &Failure>) {
        let mut why = [0; 512];
        match answered {
            Err(e) => self.note(UNASKED, format_args!("{}", told(e, &mut why))),
            Ok(()) => {
                let _ = forget(self.dir, UNASKED);
            }
        }
    }

    /// Give the offered review. The log has a line for its start, and one
    /// for its end with how long it ran and the memory it took.
    fn review(&self, admission: &impl Reservations, offer: &Offer) -> Result<(), Failure> {
        let (topic, tip) = (offer.topic.escape_debug(), offer.tip);
        eprintln!("{Who}: begins {topic} {tip}");
        let started = Instant::now();
        let mut spent = Spent::default();
        let result = self.attempt(admission, offer, &mut spent);
        let (word, why) = match &result {
            Ok(Some(verdict)) => (*verdict, ""),
            Ok(None) => ("stopped", ": this push needs no review any more"),
            Err(_) => ("failed", ""),
        };
        let (seconds, peak) = (started.elapsed().as_secs(), spent.peak >> 10);
        let took = format_args!("after {seconds} s, {peak} MiB at its peak");
        eprintln!("{Who}: {word} {topic} {tip} {took}{why}");
        match &result {
            Ok(Some(_)) => self.note(REVIEWED_LAST, format_args!("{word} {topic} {tip} {took}")),
            Ok(None) => {}
            Err(e) => {
                let mut why = [0; 512];
                let why = told(e, &mut why);
                let text = format_args!("{topic}: {why}");
                match spent.said() {
                    [] => self.note(FAILED_LAST, text),
                    said => {
                        let said = said.escape_ascii();
                        self.note(FAILED_LAST, format_args!("{text}; the CLI's end: {said}"))
                    }
                }
            }
        }
        result.map(drop)
    }

    fn attempt(
        &self,
        admission: &impl Reservations,
        offer: &Offer,
        spent: &mut Spent,
    ) -> Result<Option<&'static str>, Failure> {
        let mut buf = [0; 4096];
        let work = td_fs::TempDir::new_in(self.path("work", &mut buf)?, "review")?;
        let mut buf = [0; 4096];
        let job = ready::child_path(work.path(), "job", &mut buf)?;
        fs::create_dir(job)?;
        self.check_out(work.path(), job, offer)?;
        // Before the CLI can write there.
        let mut buf = [0; 4096];
        let own = ready::child_path(work.path(), "commits", &mut buf)?;
        self.commits(job, File::create_new(own)?)?;
        let result = self.judge(admission, work.path(), offer, spent);
        if spent.failed {
            if let Err(e) = self.failed(admission, own, offer) {
                report(Some(&offer.topic), e);
            }
        }
        // It is given, whatever stays of it here.
        if let (Ok(_), Err(e)) = (&result, work.cleanup()) {
            report(Some(&offer.topic), e.into());
        }
        result
    }

    /// The verdict posted on the checkout in `work`, or none if the push
    /// needs no review any more.
    fn judge(
        &self,
        admission: &impl Reservations,
        work: &Path,
        offer: &Offer,
        spent: &mut Spent,
    ) -> Result<Option<&'static str>, Failure> {
        let mut reply = td_alloc::filled_vec(admission, sandbox::REPLY + 1, 0u8)
            .map_err(|_| refs::Error::Allocation)?;
        let mut wanted = Inquiry::new(ASK, |answer| self.ask(offer, answer));
        let used = self.run(admission, work, offer, &mut reply, spent, &mut || {
            wanted.ended()
        })?;
        let Some(used) = used else {
            return Ok(None);
        };
        let reply = reply.get(..used).ok_or_else(invalid)?;
        let Some((text, verdict)) = verdict(reply) else {
            let end = reply.get(used.saturating_sub(512)..).unwrap_or(reply);
            spent.failed(end);
            eprintln!(
                "{Who}: {}: it ended: {}",
                offer.topic.escape_debug(),
                end.escape_ascii()
            );
            return Err(wrong(
                "the reply has no text and last line `VERDICT approve|comment|wait`",
            ));
        };
        if let Err(e) = self.works() {
            report(Some(&offer.topic), e);
        }
        Ok(self.post(offer, text, verdict)?.then_some(verdict))
    }

    /// The commits under review into `out`, a line for each that stays the
    /// same when the commit is amended, rebased or merged by the forge.
    fn commits(&self, job: &Path, out: File) -> Result<(), Failure> {
        let mut buf = [0; 4096];
        let repo = ready::child_path(job, "repo", &mut buf)?;
        let range = "refs/heads/main..refs/heads/review";
        self.git_into(repo, &["log", "--format=%at %ae", range], out.into())
    }

    /// The CLI gave a verdict, so it works.
    fn works(&self) -> Result<(), Failure> {
        let _turn = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        forget(self.dir, FAILING)?;
        Ok(forget(self.dir, PAUSED)?)
    }

    /// Pause if the CLI failed on another push before, and gave no verdict
    /// since. One that shares a commit is no other: it was pushed again or is
    /// stacked on it, and the fault may be in that commit.
    fn failed(
        &self,
        admission: &impl Reservations,
        commits: &Path,
        offer: &Offer,
    ) -> Result<(), Failure> {
        let _turn = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        if self.paused() {
            return Ok(());
        }
        let room =
            || td_alloc::filled_vec(admission, COMMITS, 0u8).map_err(|_| refs::Error::Allocation);
        let (mut now, mut buf) = (room()?, [0; 4096]);
        let now = match crate::memory::read_text(File::open(commits)?, &mut now) {
            // Too many, or an author that is no text.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(()),
            now => now?,
        };
        if now.is_empty() {
            return Ok(());
        }
        let mut before = room()?;
        let before = match File::open(self.path(FAILING, &mut buf)?) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => "",
            // One that lost its text with the machine's power counts as none.
            first => crate::memory::read_text(first?, &mut before).unwrap_or_default(),
        };
        if before.is_empty() {
            let dir = directory(self.dir)?;
            return Ok(td_fs::replace_cache(
                &dir,
                FAILING.as_ref(),
                now.as_bytes(),
            )?);
        }
        let shared = before.lines().any(|line| now.lines().any(|l| l == line));
        if shared {
            return Ok(());
        }
        self.note(
            PAUSED,
            format_args!(
                "its CLI gave no verdict on two different pushes in a row, last on {}",
                offer.topic.escape_debug()
            ),
        );
        // The count starts anew once a person ends the pause.
        Ok(forget(self.dir, FAILING)?)
    }

    fn paused(&self) -> bool {
        let mut buf = [0; 4096];
        let there = self.path(PAUSED, &mut buf).and_then(|p| p.try_exists());
        there.unwrap_or(false)
    }

    /// Where a `state` directory really is: in the home, and not all of it
    /// or its SSH keys, whatever links lead there.
    fn state(&self, name: &str) -> Result<PathBuf, Failure> {
        let mut buf = [0; 4096];
        let path = ready::child_path(self.home, name, &mut buf)?;
        path.canonicalize()
            .ok()
            .filter(|p| {
                p.is_dir()
                    && p.strip_prefix(self.home)
                        .is_ok_and(|rest| rest != Path::new("") && !rest.starts_with(".ssh"))
            })
            .ok_or(wrong("`state` names no directory of this account's home"))
    }

    /// Refuse a setup that would show the command more than it needs, or
    /// that cannot work.
    fn inspect(&self) -> Result<(), Failure> {
        use std::os::unix::fs::PermissionsExt;
        let key = Path::new(self.config.key).canonicalize()?;
        let meta = key.metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
            return Err(wrong("`key` must be a file only this account can read"));
        }
        managed::executable(Path::new(self.config.builder))
            .map_err(|_| wrong("`builder` names no program that can run"))?;
        self.config.program(self.home)?;
        for state in self.config.states() {
            let path = self.state(state)?;
            if key.starts_with(&path) || self.dir.starts_with(&path) {
                return Err(wrong("`state` holds the key or this program's directory"));
            }
        }
        Ok(())
    }

    fn check(&self, admission: &impl Reservations) -> Result<(), Failure> {
        self.inspect()?;
        println!("configuration: ok");
        self.probe()?;
        println!("sandbox: ok");
        self.next(admission, "test", &[])?;
        println!("forge: ok");
        println!("Not tried: the command itself, which would use the model.");
        Ok(())
    }

    fn serve(
        &self,
        admission: &(impl Reservations + Sync),
        once: bool,
        machine: Option<&str>,
    ) -> Result<(), Failure> {
        self.inspect()?;
        let mut buf = [0; 4096];
        let work = self.path("work", &mut buf)?;
        // What a run left that was killed. The caller's lock says that
        // none runs now.
        if work.try_exists()? {
            td_fs::remove_owned_tree(work)?;
        }
        fs::create_dir(work)?;
        if once {
            return match self.next(admission, "0", &[])? {
                Some(offer) => self.review(admission, &offer),
                None => Ok(()),
            };
        }
        let mut buf = [0; 4096];
        let conf = self.path(CONF, &mut buf)?;
        // Leaving it waits for the reviews that run.
        let ended = AtomicBool::new(false);
        std::thread::scope(|scope| {
            // Without it the reviews go on as ever.
            let _ = std::thread::Builder::new()
                .name("machine".into())
                .spawn_scoped(scope, || self.describe(conf, machine, &ended));
            let served = self.serve_in(admission, conf, scope);
            ended.store(true, Relaxed);
            served
        })
    }

    /// Tells the forge once a minute how this machine is, until the
    /// configuration is gone or the serving has `ended` otherwise.
    fn describe(&self, conf: &Path, machine: Option<&str>, ended: &AtomicBool) {
        let over = || ended.load(Relaxed) || !conf.try_exists().unwrap_or(true);
        let tell = |text: &str| {
            self.ssh(format_args!("machine-report {}", self.config.project))
                .and_then(|mut ssh| {
                    let ssh = ssh.stdin(Stdio::piped()).stdout(Stdio::null());
                    Ok(ssh.stderr(Stdio::null()).spawn()?)
                })
                .is_ok_and(|child| machine::sent(child, text, over))
        };
        machine::keep_telling(machine, self.dir, || self.paused(), tell, over);
    }

    fn serve_in<'scope>(
        &'scope self,
        admission: &'scope (impl Reservations + Sync),
        conf: &'scope Path,
        scope: &'scope std::thread::Scope<'scope, '_>,
    ) -> Result<(), Failure> {
        let mut runs = [const { None::<Run<'_>> }; RUNS];
        let mut idle = None::<Idle<'_>>;
        let mut pause = Duration::ZERO;
        let mut resting = None::<Resting>;
        // What an earlier run could not ask says nothing of this one.
        self.asked(Ok(()));
        loop {
            // Taking the configuration away ends it, after its reviews.
            if !conf.try_exists()? {
                return Ok(());
            }
            for slot in &mut runs {
                slot.take_if(|run| run.thread.is_finished());
            }
            if self.paused() {
                let resting = resting.get_or_insert_with(Resting::begin);
                let answers = resting.tell(&runs, || self.next(admission, "rest", &runs).map(drop));
                if answers && !pause.is_zero() {
                    self.asked(Ok(()));
                    pause = Duration::ZERO;
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            if resting.take().is_some() {
                eprintln!("{Who}: takes work again");
            }
            if runs.iter().flatten().count() >= self.config.parallel {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            let started = Instant::now();
            let ready = match idle.take() {
                Some(ready) => Ok(ready),
                None => self.stand_by(admission, conf, scope),
            };
            let asked = ready.and_then(|ready| Ok((self.next(admission, WAIT, &runs)?, ready)));
            if asked.is_ok() && !pause.is_zero() {
                self.asked(Ok(()));
            }
            let wait = match asked {
                Ok((None, ready)) => {
                    idle = Some(ready);
                    pause = Duration::ZERO;
                    // The forge waited, unless something is wrong.
                    Duration::from_secs(1).saturating_sub(started.elapsed())
                }
                Ok((Some(offer), ready)) => {
                    pause = Duration::ZERO;
                    let slot = runs.iter_mut().find(|run| run.is_none());
                    let slot = slot.ok_or_else(invalid)?;
                    match ready.give(offer) {
                        Ok(run) => {
                            *slot = Some(run);
                            Duration::ZERO
                        }
                        // Not named, it ends with the next question.
                        Err(e) => {
                            report(None, e);
                            REST
                        }
                    }
                }
                Err(e) => {
                    if pause.is_zero() {
                        self.asked(Err(&e));
                        report(None, e);
                    }
                    pause = later(pause);
                    pause
                }
            };
            rest(conf, wait);
        }
    }

    /// A thread that gives the review it is handed, beside the others. One
    /// that failed keeps its place, and so its push, for `REST` more.
    fn stand_by<'scope>(
        &'scope self,
        admission: &'scope (impl Reservations + Sync),
        conf: &'scope Path,
        scope: &'scope std::thread::Scope<'scope, '_>,
    ) -> Result<Idle<'scope>, Failure> {
        let (hand, offers) = std::sync::mpsc::sync_channel::<Offer>(1);
        let thread = std::thread::Builder::new()
            .name("review".into())
            .spawn_scoped(scope, move || {
                let Ok(offer) = offers.recv() else {
                    return;
                };
                if let Err(e) = self.review(admission, &offer) {
                    report(Some(&offer.topic), e);
                    if !self.paused() {
                        rest(conf, REST);
                    }
                }
            })?;
        Ok(Idle { hand, thread })
    }
}

/// The time in which no work is taken. The forge is told which reviews still
/// run, so that it shows no other push as under review.
struct Resting {
    /// How many ran when it was last told.
    told: Option<usize>,
    /// Not before this it is tried again, after so long.
    next: Instant,
    wait: Duration,
}

impl Resting {
    fn begin() -> Self {
        eprintln!(
            "{Who}: takes no work and needs you: its CLI gave no verdict on two \
             different pushes in a row. Mend that, then run `td-forge reviewer enable{Called}` or delete \
             the file `{PAUSED}` of its directory"
        );
        Self {
            told: None,
            next: Instant::now(),
            wait: Duration::ZERO,
        }
    }

    /// `tell` the forge once for each time a review ended. It takes the
    /// names of all but one. Whether it was told now.
    fn tell(
        &mut self,
        runs: &[Option<Run<'_>>],
        tell: impl FnOnce() -> Result<(), Failure>,
    ) -> bool {
        let count = runs.iter().flatten().count();
        if count >= RUNS || self.told == Some(count) || Instant::now() < self.next {
            return false;
        }
        match tell() {
            Ok(()) => {
                self.told = Some(count);
                self.wait = Duration::ZERO;
                true
            }
            Err(e) => {
                if self.wait.is_zero() {
                    report(None, e);
                }
                self.wait = later(self.wait);
                self.next = Instant::now() + self.wait;
                false
            }
        }
    }
}

/// The next wait for a forge that did not answer after `wait`.
fn later(wait: Duration) -> Duration {
    (wait * 2).clamp(Duration::from_secs(5), Duration::from_secs(60))
}

/// Keep a line for `reviewer status` in `dir`, with its time.
fn note(dir: &Path, name: &str, text: std::fmt::Arguments<'_>) -> Result<(), Failure> {
    let now = overrides::Utc(checks::timestamp_ms());
    let mut line = [0; NOTE - 1];
    let line = format_into(&mut line, format_args!("{now} {text}\n")).map_err(|_| invalid())?;
    Ok(td_fs::replace_cache(
        &directory(dir)?,
        name.as_ref(),
        line.as_bytes(),
    )?)
}

fn forget(dir: &Path, name: &str) -> io::Result<()> {
    match fs::remove_file(ready::child_path(dir, name, &mut [0; 4096])?) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Wait, but not once the configuration is gone.
fn rest(conf: &Path, time: Duration) {
    let until = Instant::now() + time;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || !conf.try_exists().unwrap_or(true) {
            return;
        }
        std::thread::sleep(left.min(Duration::from_secs(5)));
    }
}

fn report(topic: Option<&str>, e: Failure) {
    let mut err = io::stderr().lock();
    let _ = write!(err, "{Who}: ");
    if let Some(topic) = topic {
        let _ = write!(err, "{}: ", topic.escape_debug());
    }
    let _ = crate::report(&e, &mut err);
}

/// The branch under review, in its checkout.
const REVIEWED: &str = "refs/heads/review";
const OPTIONS: &[&str] = &[
    "BatchMode=yes",
    "IdentitiesOnly=yes",
    "ConnectTimeout=10",
    "ServerAliveInterval=15",
    // The person's configuration may give this host a command for logins.
    "RemoteCommand=none",
];

/// What `serve` and `check` are given.
#[derive(Default)]
struct Words {
    dir: Option<OsString>,
    once: Option<OsString>,
    name: Option<OsString>,
    known: Option<OsString>,
    held: bool,
    machine: Option<String>,
}

impl Words {
    fn read(op: &str, mut args: impl Iterator<Item = OsString>) -> Result<Self, Failure> {
        let mut words = Self::default();
        while let Some(word) = args.next() {
            let (slot, value) = match word.to_str().filter(|_| op == "serve") {
                Some("--machine") if words.machine.is_none() => {
                    words.machine = Some(machine::named(args.next())?);
                    continue;
                }
                Some("--held") if !words.held => {
                    words.held = true;
                    continue;
                }
                Some("--name") => (&mut words.name, args.next()),
                Some("--as") => (&mut words.known, args.next()),
                _ if words.dir.is_none() => (&mut words.dir, Some(word)),
                _ => (&mut words.once, Some(word)),
            };
            if value.is_none() || std::mem::replace(slot, value).is_some() {
                return Err(Failure::Usage);
            }
        }
        // One of this account by its name, or any other by its directory.
        let named = words.name.is_some();
        if (words.dir.is_some() && named) || (!named && (words.known.is_some() || words.held)) {
            return Err(Failure::Usage);
        }
        Ok(words)
    }
}

/// The `reviewer` commands. `reviewer serve` without DIR is a service: it has
/// nothing to do where nobody turned one on, and waits while someone serves
/// from the directory by hand. It runs `serve --name NAME` for each reviewer,
/// which serves that one alone; `--as` is what its log calls it, where that
/// is another name, and with `--held` it ends once its input does.
pub(crate) fn run(
    admission: &(impl Reservations + Sync),
    op: &str,
    args: impl Iterator<Item = OsString>,
) -> Result<(), Failure> {
    if matches!(op, "enable" | "disable" | "status") {
        return switch::run(admission, op, &home()?.canonicalize()?, args);
    }
    let words = Words::read(op, args)?;
    let service = words.dir.is_none();
    let once = match (op, words.once.as_deref().map(arg).transpose()?) {
        ("serve", None) => false,
        ("check", None) if !service => false,
        ("serve", Some("once")) => true,
        _ => return Err(Failure::Usage),
    };
    let machine = words.machine.as_deref();
    let home = home()?.canonicalize()?;
    let dir = match (&words.dir, &words.name) {
        (Some(dir), _) => PathBuf::from(dir),
        (None, None) => return several::serve(admission, &home, machine),
        (None, Some(name)) => {
            let name = several::name(arg(name)?)?;
            let known = words.known.as_deref().map(arg).transpose()?;
            several::speak_as(known.unwrap_or(name.as_str()))?;
            PathBuf::from(several::place(&home, name.as_str(), &mut [0; 4096])?)
        }
    };
    match td_fs::check_private_dir(&dir) {
        Err(e) if service && e.kind() == io::ErrorKind::NotFound => return Ok(()),
        found => found?,
    }
    if service {
        switch::enter(&dir, machine, words.held)?;
        if words.held {
            several::end_with_input()?;
        }
    }
    let dir = dir.canonicalize()?;
    let lock = directory(&dir)?;
    if op == "serve" {
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) if service => {
                eprintln!("{Who}: waiting for the one that serves by hand");
                lock.lock()?;
            }
            Err(TryLockError::WouldBlock) => {
                return Err(wrong("another reviewer serves from this directory"));
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    // Read after the wait, so that what changed meanwhile counts.
    if service && !ready::child_path(&dir, CONF, &mut [0; 4096])?.try_exists()? {
        return Ok(());
    }
    with_setup(&home, &dir, CONF, |reviewer| match op {
        "check" => reviewer.check(admission),
        _ => reviewer.serve(admission, once, machine),
    })
}

/// `act` with the setup that the file `name` of `dir` describes.
fn with_setup(
    home: &Path,
    dir: &Path,
    name: &str,
    act: impl FnOnce(&Reviewer<'_>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    if !dir.to_str().is_some_and(plain) {
        return Err(wrong(
            "the reviewer's directory has a character other than letters, digits and ._@+-",
        ));
    }
    let mut buf = [0; 4096];
    let file = crate::open_input(ready::child_path(dir, name, &mut buf)?)?;
    let mut text = [0; CONFIG + 1];
    let mut rest = text.as_mut_slice();
    let used = io::copy(&mut file.take(CONFIG as u64 + 1), &mut rest)? as usize;
    let text = text
        .get(..used)
        .filter(|t| t.len() <= CONFIG)
        .and_then(|t| std::str::from_utf8(t).ok())
        .ok_or(wrong("reviewer.conf is no text of at most 8 KiB"))?;
    act(&Reviewer {
        config: Config::parse(text)?,
        dir,
        home,
        base: Mutex::new(()),
        failures: Mutex::new(()),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const GOOD: &str = "# The review machine\nforge git@forge.test\nproject td.git\n\
        key /home/u/.ssh/forge-review\nbuilder /home/u/td/target/release/td-builder\n\
        command agy --model {model} --effort {effort} -p {prompt}\n\
        state .gemini\nstate .config/agy\nmodel neon-1\neffort high\n";

    #[test]
    fn a_configuration_is_whole_and_plain() {
        let config = Config::parse(GOOD).ok().unwrap();
        assert_eq!(config.timeout, LONGEST);
        assert_eq!(config.parallel, 1);
        assert!(config.states().eq([".gemini", ".config/agy"]));
        let slow = GOOD.to_owned() + "timeout 60\n";
        assert_eq!(Config::parse(&slow).ok().unwrap().timeout, 60);
        let two = GOOD.to_owned() + "parallel 4\n";
        assert_eq!(Config::parse(&two).ok().unwrap().parallel, 4);
        for (from, to) in [
            ("effort high", "effort high\nparallel 0"),
            ("effort high", "effort high\nparallel 5"),
            ("effort high", "effort high\nparallel 1\nparallel 2"),
            ("forge git@forge.test\n", ""),
            ("forge git@forge.test", "forge -oProxyCommand=x"),
            ("forge git@forge.test", "forge a b"),
            ("project td.git", "project a/b.git"),
            ("/home/u/.ssh/forge-review", "~/.ssh/forge-review"),
            ("/home/u/.ssh/forge-review", "/home/u/$(x)"),
            ("-p {prompt}", "-p"),
            ("state .gemini", "state .ssh"),
            ("state .gemini", "state .ssh/x"),
            ("state .gemini", "state ../other"),
            ("state .gemini", "state /etc"),
            ("state .gemini", "state"),
            ("model neon-1", "model a;b"),
            ("effort high", "effort high\neffort low"),
            ("effort high", "effort high\ntimeout 0"),
            ("effort high", "effort high\ntimeout 1801"),
            ("effort high", "effort high\nlogin x"),
        ] {
            let bad = GOOD.replacen(from, to, 1);
            assert_ne!(bad, GOOD, "{from}");
            assert!(Config::parse(&bad).is_err(), "{to}");
        }
    }

    #[test]
    fn only_an_exact_last_line_is_a_verdict() {
        let good = verdict(b"One finding.\nVERDICT wait\n\n");
        assert_eq!(good, Some(("One finding.", "wait")));
        assert!(verdict(b"Fine.\n\nVERDICT approve").is_some());
        let long = "x".repeat(opinion::MAX_TEXT + 1) + "\nVERDICT approve";
        for bad in [
            &b"Fine."[..],
            b"",
            b"VERDICT approve",
            b"Fine.\nVERDICT approve\nOr not.",
            b"Fine.\n**VERDICT approve**",
            b"Fine.\nVERDICT  approve",
            b"Fine.\nVERDICT approved",
            b"Fine.\nverdict approve",
            b"Fine. VERDICT approve",
            b"\xff\nVERDICT approve",
            b"a\0b\nVERDICT approve",
            long.as_bytes(),
        ] {
            assert_eq!(verdict(bad), None);
        }
    }

    #[test]
    fn an_offer_is_read_whole_or_not_at_all() {
        let alloc = td_alloc::Alloc::UNLIMITED;
        let (tip, main, result) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let head = format!("wanted refs/heads/work/x {tip} {main} {result} 4\n");
        let read = |text: &str| Offer::read(&alloc, text.as_bytes());
        let offer = read(&(head.clone() + "Read")).ok().unwrap().unwrap();
        assert_eq!(
            (&*offer.topic, &*offer.prompt),
            ("refs/heads/work/x", "Read")
        );
        assert!(matches!(read("none\n"), Ok(None)));
        for bad in [
            "",
            "none",
            "none\nmore",
            "some\n",
            &head,
            &(head.clone() + "Rea"),
            &(head.clone() + "Ready"),
            &(head.clone() + "a\0bc"),
            &head.replace(" 4", " 0"),
            &(head.replace("work/x", "main") + "Read"),
            &(head.replace("refs/heads/work/x", "--upload-pack=x") + "Read"),
            &(head.replace(&main, &"b".repeat(64)) + "Read"),
            &(head.replace(&tip, "HEAD") + "Read"),
            &(head.replace(&result, &"c".repeat(64)) + "Read"),
            &(head.replace(&format!(" {result}"), "") + "Read"),
        ] {
            assert!(read(bad).is_err(), "{bad:?}");
        }
    }
}
