//! The reviewers of this account, each with a directory of its own, and the
//! service that keeps a process for each that is on (DESIGN.md, "The reviewer
//! as a service").
use super::*;
use std::sync::OnceLock;

/// Where `serve` looks for the reviewer that has no name of its own, below
/// the home, and where for each that has one.
const OWN: &str = ".config/td-reviewer";
const NAMED: &str = ".config/td-reviewers";
/// What the one without a name is called where one has to be named.
pub(super) const DEFAULT: &str = "default";
/// Between two looks at what is on and what still runs.
const LOOK: Duration = Duration::from_secs(1);
/// One that served for longer than this had not just failed.
const SERVED: Duration = Duration::from_secs(60);
pub(super) type Name = SmallText<64>;

/// What the log calls this one, if the account has given it a name.
static KNOWN: OnceLock<Name> = OnceLock::new();

/// How a line of the log begins.
pub(super) struct Who;
/// What follows `reviewer enable` for this one.
pub(super) struct Called;

impl std::fmt::Display for Who {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "td-forge reviewer{Called}")
    }
}

impl std::fmt::Display for Called {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        KNOWN.get().map_or(Ok(()), |n| write!(f, " {}", n.as_str()))
    }
}

pub(super) fn name(word: &str) -> Result<Name, Failure> {
    let good = machine::valid(word).then(|| SmallText::copy(word));
    good.flatten().ok_or(wrong(
        "a reviewer's name has up to 64 letters, digits, '.', '_' and '-', the first a letter or a digit",
    ))
}

/// Have this process speak as `known`.
pub(super) fn speak_as(known: &str) -> Result<(), Failure> {
    if known != DEFAULT {
        let _ = KNOWN.set(name(known)?);
    }
    Ok(())
}

/// The name that the log has for this one.
pub(super) fn known() -> Option<&'static str> {
    KNOWN.get().map(SmallText::as_str)
}

pub(super) fn place<'a>(
    home: &Path,
    name: &str,
    buf: &'a mut [u8; 4096],
) -> Result<&'a Path, Failure> {
    let mut all = [0; 4096];
    Ok(match name {
        DEFAULT => ready::child_path(home, OWN, buf)?,
        name => ready::child_path(ready::child_path(home, NAMED, &mut all)?, name, buf)?,
    })
}

/// Every reviewer that has a directory, the one without a name first and the
/// others by name.
pub(super) fn all(admission: &impl Reservations, home: &Path) -> Result<Vec<Name>, Failure> {
    let mut names = Vec::new();
    let mut add =
        |new| td_alloc::push_in(admission, &mut names, new).map_err(|_| refs::Error::Allocation);
    if place(home, DEFAULT, &mut [0; 4096])?.try_exists()? {
        add(name(DEFAULT)?)?;
    }
    match fs::read_dir(ready::child_path(home, NAMED, &mut [0; 4096])?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        entries => {
            for entry in entries? {
                let entry = entry?.file_name();
                // What no command could name is no reviewer.
                if let Some(Ok(new)) = entry.to_str().filter(|n| *n != DEFAULT).map(name) {
                    add(new)?;
                }
            }
        }
    }
    names.sort_unstable_by(|a: &Name, b: &Name| {
        let key = |n: &Name| n.as_str() != DEFAULT;
        (key(a), a.as_str()).cmp(&(key(b), b.as_str()))
    });
    Ok(names)
}

/// One that is on, or still ends its last reviews.
struct Kept {
    name: Name,
    child: Option<Child>,
    started: Instant,
    /// Not before this it starts again: `wait` after it failed.
    next: Instant,
    wait: Duration,
    /// A note says that it failed. `enable` takes that away.
    noted: bool,
}

impl Kept {
    fn new(name: Name) -> Self {
        Self {
            name,
            child: None,
            started: Instant::now(),
            next: Instant::now(),
            wait: Duration::ZERO,
            noted: false,
        }
    }

    fn start(&mut self, machine: Option<&str>) -> io::Result<()> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args(["reviewer", "serve", "--held", "--name", self.name.as_str()]);
        if let Some(machine) = machine {
            cmd.args(["--machine", machine]);
        }
        // The end of this pipe, with this process, ends it too.
        self.child = Some(cmd.stdin(Stdio::piped()).spawn()?);
        Ok(())
    }

    /// It ended or did not start: say so, and when it starts again. The
    /// others know nothing of it.
    fn ended(&mut self, home: &Path, how: io::Result<std::process::ExitStatus>) {
        self.child = None;
        self.noted = false;
        let clean = matches!(&how, Ok(status) if status.success());
        // It may have been turned off since the last look.
        if !is_on(home, self.name.as_str()) {
            if !clean {
                let mut why = [0; 256];
                self.say(format_args!("ended by itself ({})", reason(&how, &mut why)));
            }
            (self.wait, self.next) = (Duration::ZERO, self.started + LOOK);
            return;
        }
        if self.started.elapsed() > SERVED {
            self.wait = Duration::ZERO;
        }
        let first = self.wait.is_zero();
        self.wait = later(self.wait);
        self.next = Instant::now() + self.wait;
        let mut why = [0; 256];
        let why = reason(&how, &mut why);
        let (wait, name) = (self.wait.as_secs(), self.name.as_str());
        // One that is on here and ends as one that is off has its own setup
        // off or gone, which only its sandbox can have.
        if !clean {
            self.say(format_args!(
                "ended by itself ({why}) and starts again in {wait} s"
            ));
        } else if first {
            self.say(format_args!("is on here, but off or not set up in its sandbox, so it ends at once; it is tried again, at most a minute apart: `td-forge reviewer enable {name}` turns it on there too"));
        }
        self.noted = place(home, name, &mut [0; 4096])
            .and_then(|dir| {
                // The process may have refused it for what it is.
                td_fs::check_private_dir(dir)?;
                match clean {
                    true => note(
                        dir,
                        switch::ENDED,
                        format_args!("off or not set up in its sandbox: enable it again"),
                    ),
                    false => note(
                        dir,
                        switch::ENDED,
                        format_args!("{why}, as the log explains"),
                    ),
                }
            })
            .is_ok();
    }

    fn say(&self, what: std::fmt::Arguments<'_>) {
        let name = self.name.as_str();
        let _ = writeln!(io::stderr().lock(), "td-forge reviewer: {name} {what}");
    }

    /// A person gave `enable` since it failed.
    fn mended(&self, home: &Path) -> Result<bool, Failure> {
        let mut buf = [0; 4096];
        let dir = place(home, self.name.as_str(), &mut buf)?;
        let note = ready::child_path(dir, switch::ENDED, &mut [0; 4096])?.try_exists()?;
        Ok(self.noted && !note)
    }

    fn look(&mut self, home: &Path, machine: Option<&str>, on: bool) {
        match self.child.as_mut().map(Child::try_wait) {
            Some(Ok(None)) => return,
            Some(Ok(Some(status))) => self.ended(home, Ok(status)),
            // If it still runs, the next one waits for it.
            Some(Err(e)) => self.ended(home, Err(e)),
            None => {}
        }
        if on && (Instant::now() >= self.next || self.mended(home).unwrap_or(false)) {
            self.started = Instant::now();
            if let Err(e) = self.start(machine) {
                self.ended(home, Err(e));
            }
        }
    }
}

/// Why a process ended or did not start.
fn reason<'a>(how: &io::Result<std::process::ExitStatus>, buf: &'a mut [u8; 256]) -> &'a str {
    match how {
        Ok(status) => format_into(buf, format_args!("{status}")),
        Err(e) => format_into(buf, format_args!("{e}")),
    }
    .unwrap_or("no reason given")
}

/// Whether it is on. One whose directory cannot be looked at is: its own
/// process says what is wrong.
fn is_on(home: &Path, name: &str) -> bool {
    place(home, name, &mut [0; 4096])
        .and_then(|dir| Ok(switch::is_on(dir)?))
        .unwrap_or(true)
}

/// Those that are on. No other waits for one that cannot be looked at.
fn on(admission: &impl Reservations, home: &Path) -> Result<Vec<Name>, Failure> {
    let mut names = all(admission, home)?;
    names.retain(|name| is_on(home, name.as_str()));
    Ok(names)
}

/// Keep a process for every reviewer that is on, until none is and the last
/// one has ended. One that is turned on meanwhile is found here.
pub(super) fn serve(
    admission: &impl Reservations,
    home: &Path,
    machine: Option<&str>,
) -> Result<(), Failure> {
    let mut kept = Vec::<Kept>::new();
    let mut told = false;
    loop {
        match on(admission, home) {
            Ok(names) => {
                told = false;
                kept.retain_mut(|one| {
                    let on = names.iter().any(|n| n.as_str() == one.name.as_str());
                    one.look(home, machine, on);
                    on || one.child.is_some()
                });
                for new in names {
                    if !kept.iter().any(|k| k.name.as_str() == new.as_str()) {
                        td_alloc::push_in(admission, &mut kept, Kept::new(new))
                            .map_err(|_| refs::Error::Allocation)?;
                        if let Some(new) = kept.last_mut() {
                            new.look(home, machine, true);
                        }
                    }
                }
                if kept.is_empty() {
                    return Ok(());
                }
            }
            Err(e) if kept.is_empty() => return Err(e),
            // Those that run go on.
            Err(e) => {
                if !std::mem::replace(&mut told, true) {
                    report(None, e);
                }
            }
        }
        std::thread::sleep(LOOK);
    }
}

/// End this process once its input ends, with the service that holds it open.
/// Left alone it would take work beside the one that the next service starts.
pub(super) fn end_with_input() -> Result<(), Failure> {
    std::thread::Builder::new().name("held".into()).spawn(|| {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        std::process::exit(1)
    })?;
    Ok(())
}
