//! Turning the reviewer that td-svc keeps on and off, and how it is
//! (DESIGN.md, "The reviewer as a service").
use super::*;
use several::DEFAULT;
use std::os::unix::process::CommandExt;

const UNIT: &str = "forge-reviewer";

/// A part of the setup that the service looks for: renamed, it is off.
struct Part {
    on: &'static str,
    off: &'static str,
}

const SETUP: Part = Part {
    on: CONF,
    off: "reviewer.conf.off",
};
/// Names the td-sandbox that the reviewer runs in. Its `reviewer.conf` is in
/// that sandbox's home.
const BOX: Part = Part {
    on: "sandbox",
    off: "sandbox.off",
};
const NAME: usize = 64;
/// Says that the process of a reviewer that is on ended by itself.
pub(super) const ENDED: &str = "ended";

#[derive(Clone, Copy, PartialEq)]
enum Stands {
    On,
    Off,
    Missing,
}

impl Part {
    fn stands(&self, dir: &Path) -> io::Result<Stands> {
        for (name, stands) in [(self.on, Stands::On), (self.off, Stands::Off)] {
            if ready::child_path(dir, name, &mut [0; 4096])?.try_exists()? {
                return Ok(stands);
            }
        }
        Ok(Stands::Missing)
    }

    /// Where it is, on or off.
    fn file(&self, dir: &Path) -> io::Result<&'static str> {
        Ok(match self.stands(dir)? {
            Stands::On => self.on,
            _ => self.off,
        })
    }

    fn turn(&self, dir: &Path, on: bool) -> io::Result<()> {
        let (from, to) = if on {
            (self.off, self.on)
        } else {
            (self.on, self.off)
        };
        let (mut a, mut b) = ([0; 4096], [0; 4096]);
        fs::rename(
            ready::child_path(dir, from, &mut a)?,
            ready::child_path(dir, to, &mut b)?,
        )
    }
}

/// td-sandbox judges the name; here it is one word and no option.
fn named(name: &str) -> Result<SmallText<NAME>, Failure> {
    let word = plain(name) && !name.contains('/');
    word.then(|| SmallText::copy(name))
        .flatten()
        .ok_or(wrong("the sandbox has no name that td-sandbox takes"))
}

fn boxed(dir: &Path) -> Result<SmallText<NAME>, Failure> {
    let mut path = [0; 4096];
    let file = crate::open_input(ready::child_path(dir, BOX.file(dir)?, &mut path)?)?;
    let mut text = [0; NAME + 2];
    named(crate::memory::read_text(file, &mut text)?.trim_end())
}

/// This program's `reviewer`, run in the sandbox as its account.
fn inside(name: &str) -> Command {
    let mut cmd = Command::new("td-sandbox");
    cmd.args(["run", name, "--", "/bin/td-forge", "reviewer"]);
    // A terminal would be taken over.
    cmd.stdin(Stdio::null());
    cmd
}

/// Become the reviewer of the sandbox that `dir` names, if one is on there.
/// That sandbox has one reviewer, whose log speaks by this one's name.
pub(super) fn enter(dir: &Path, machine: Option<&str>, held: bool) -> Result<(), Failure> {
    if BOX.stands(dir)? != Stands::On {
        return Ok(());
    }
    let mut cmd = inside(boxed(dir)?.as_str());
    cmd.args(["serve", "--name", DEFAULT]);
    if held {
        cmd.arg("--held").stdin(Stdio::inherit());
    }
    if let Some(name) = several::known() {
        cmd.args(["--as", name]);
    }
    if let Some(machine) = machine {
        cmd.args(["--machine", machine]);
    }
    Err(cmd.exec().into())
}

pub(super) fn is_on(dir: &Path) -> io::Result<bool> {
    Ok(BOX.stands(dir)? == Stands::On || SETUP.stands(dir)? == Stands::On)
}

/// Refuse what two reviewers of this account cannot share: a sandbox, which
/// has one reviewer, or a key, since the forge ends what a reviewer runs and
/// does not name.
fn alone(
    admission: &impl Reservations,
    home: &Path,
    dir: &Path,
    sandbox: Option<&str>,
) -> Result<(), Failure> {
    let key = |dir: &Path| {
        let mut key = None;
        with_setup(home, dir, SETUP.file(dir)?, |reviewer| {
            key = Some(Path::new(reviewer.config.key).canonicalize()?);
            Ok(())
        })?;
        Ok::<_, Failure>(key)
    };
    let own = match sandbox {
        Some(_) => None,
        None => key(dir)?,
    };
    for name in several::all(admission, home)? {
        let mut buf = [0; 4096];
        let other = several::place(home, name.as_str(), &mut buf)?;
        if other.canonicalize().is_ok_and(|other| other == dir) {
            continue;
        }
        // One that cannot be read shares nothing that could be known.
        if sandbox.is_some() && boxed(other).is_ok_and(|b| Some(b.as_str()) == sandbox) {
            return Err(wrong(
                "another reviewer here has that sandbox, and each needs its own: `td-forge reviewer status` shows them",
            ));
        }
        let on = SETUP.stands(other).is_ok_and(|s| s == Stands::On);
        if own.is_some() && on && key(other).is_ok_and(|key| key == own) {
            return Err(wrong(
                "another reviewer here is on with the same `key`, and each needs its own name and key at the forge",
            ));
        }
    }
    Ok(())
}

/// Where the reviewer that counts is set up. One in a sandbox comes first
/// while it is on, as in `enter`, and else one that is on here.
fn in_sandbox(dir: &Path) -> io::Result<bool> {
    Ok(match (BOX.stands(dir)?, SETUP.stands(dir)?) {
        (Stands::On, _) => true,
        (_, Stands::On) => false,
        (stands, _) => stands == Stands::Off,
    })
}

/// Run `op` in the sandbox `name`: whether it worked there. What went wrong
/// is on standard error.
fn asks(name: &str, op: &str) -> io::Result<bool> {
    let status = inside(name).arg(op).stdout(Stdio::null()).status()?;
    Ok(status.success())
}

/// Whatever fails, a setup that was on stays so, and the same command can be
/// given again.
fn enable(
    admission: &impl Reservations,
    home: &Path,
    dir: &Path,
    name: Option<&str>,
) -> Result<(), Failure> {
    let saved = match BOX.stands(dir)? {
        Stands::Missing => None,
        _ => Some(boxed(dir)?),
    };
    let name = match name {
        Some(name) => Some(named(name)?),
        None if in_sandbox(dir)? => saved,
        None => None,
    };
    match &name {
        Some(name) => {
            alone(admission, home, dir, Some(name.as_str()))?;
            let other = saved.as_ref().filter(|s| s.as_str() != name.as_str());
            let on = BOX.stands(dir)? == Stands::On;
            if (on && other.is_some()) || SETUP.stands(dir)? == Stands::On {
                return Err(wrong(
                    "the reviewer is on with another setup: disable it first",
                ));
            }
            // One that was off here may still run there.
            if let Some(other) = other {
                if !asks(other.as_str(), "disable")? {
                    return Err(wrong(
                        "the sandbox it had before did not answer, so what runs there may go on: if that sandbox is gone, delete the file `sandbox.off` of this reviewer's directory",
                    ));
                }
            }
            if !asks(name.as_str(), "enable")? {
                return Err(wrong("the reviewer was not turned on in its sandbox"));
            }
            // Only one that works is kept.
            if !on {
                let mut path = [0; 4096];
                let path = ready::child_path(dir, BOX.on, &mut path)?;
                let mut line = [0; NAME + 1];
                let line = format_into(&mut line, format_args!("{}\n", name.as_str()));
                td_fs::replace(path, line.map_err(|_| invalid())?.as_bytes(), 0o600)?;
                forget(dir, BOX.off)?;
            }
        }
        None => {
            check_setup(home, dir)?;
            alone(admission, home, dir, None)?;
            // The person has seen to it. One that runs goes on by itself.
            forget(dir, FAILING)?;
            forget(dir, PAUSED)?;
            if SETUP.stands(dir)? != Stands::On {
                SETUP.turn(dir, true)?;
            }
        }
    }
    // The service starts it at once, whatever it waits for.
    forget(dir, ENDED)?;
    match managed::wake(home, home, UNIT) {
        Ok(true) => println!("on: it runs now and after each start of this machine"),
        Ok(false) => println!("on, but td-svc does not run it here: `reviewer serve` does"),
        Err(e) => {
            report(None, e.into());
            return Err(wrong(
                "it is on, but td-svc did not start it now: it starts with this machine, or enable it again",
            ));
        }
    }
    Ok(())
}

fn check_setup(home: &Path, dir: &Path) -> Result<(), Failure> {
    let stands = SETUP.stands(dir)?;
    if stands == Stands::Missing {
        return Err(wrong(
            "there is no reviewer.conf: td-forge/OPERATOR.md, \"Serve reviews\", says how to write one",
        ));
    }
    if stands == Stands::Off && managed::active(&directory(dir)?)? {
        return Err(wrong(
            "it still gives the reviews it had when it was turned off: wait until `reviewer status` says off",
        ));
    }
    with_setup(home, dir, SETUP.file(dir)?, |reviewer| reviewer.inspect())
}

/// Turn off what is on here, then always ask the sandbox: one that did not
/// answer before may still take work.
fn disable(dir: &Path) -> Result<(), Failure> {
    for part in [&BOX, &SETUP] {
        if part.stands(dir)? == Stands::On {
            part.turn(dir, false)?;
        }
    }
    if BOX.stands(dir)? != Stands::Missing && !asks(boxed(dir)?.as_str(), "disable")? {
        return Err(wrong(
            "it does not start again, but its sandbox did not answer, so what runs there may go on and take work: disable it again, or end it with `td-sandbox stop`",
        ));
    }
    println!("off: it ends after the reviews it gives now");
    Ok(())
}

/// What the program last wrote of itself, each under its own words.
const NOTES: &[(&str, &str)] = &[
    ("paused", PAUSED),
    ("last review", REVIEWED_LAST),
    ("last failure", FAILED_LAST),
    ("cannot ask for work since", UNASKED),
];

fn tell(dir: &Path, what: &str, name: &str) -> Result<(), Failure> {
    let (mut path, mut text) = ([0; 4096], [0; NOTE]);
    let file = File::open(ready::child_path(dir, name, &mut path)?);
    match file.and_then(|file| crate::memory::read_text(file, &mut text)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // The machine may have lost its power before it was whole.
        Err(_) | Ok("") => println!("{what}: the note cannot be read"),
        Ok(text) => println!("{what}: {}", text.trim_end()),
    }
    Ok(())
}

fn status(dir: &Path) -> Result<(), Failure> {
    td_fs::check_private_dir(dir)?;
    const AGAIN: &str = "last ended by itself";
    if in_sandbox(dir)? {
        let on = BOX.stands(dir)? == Stands::On;
        let name = boxed(dir)?;
        println!(
            "sandbox {}: {}",
            name.as_str(),
            if on { "on" } else { "off" }
        );
        tell(dir, AGAIN, ENDED)?;
        let mut cmd = inside(name.as_str());
        return match cmd.args(["status", DEFAULT]).status()?.success() {
            true => Ok(()),
            false => Err(wrong("its sandbox did not answer")),
        };
    }
    let runs = managed::active(&directory(dir)?)?;
    let paused = ready::child_path(dir, PAUSED, &mut [0; 4096])?.try_exists()?;
    println!(
        "reviewer: {}",
        match (SETUP.stands(dir)?, runs) {
            (Stands::On, _) if paused => "on, but it needs you: mend its CLI, then enable it again",
            (Stands::On, true) => "on, running",
            (Stands::On, false) => "on, not running",
            (_, true) => "off, ending its last reviews",
            (Stands::Off, false) => "off",
            (Stands::Missing, false) => "not set up",
        }
    );
    tell(dir, AGAIN, ENDED)?;
    for (what, name) in NOTES {
        tell(dir, what, name)?;
    }
    Ok(())
}

/// How every reviewer is, each below its name once one has a name. One that
/// cannot be asked hides none of the others.
fn overview(admission: &impl Reservations, home: &Path) -> Result<(), Failure> {
    let all = several::all(admission, home)?;
    let mut bad = Ok(());
    match all.as_slice() {
        [] => println!("reviewer: not set up"),
        [one] if one.as_str() == DEFAULT => {
            bad = status(several::place(home, DEFAULT, &mut [0; 4096])?)
        }
        all => {
            for name in all {
                println!("{}:", name.as_str());
                let asked = several::place(home, name.as_str(), &mut [0; 4096]).and_then(status);
                if let Err(e) = asked {
                    report(Some(name.as_str()), e);
                    bad = Err(wrong("not every reviewer could be asked"));
                }
            }
        }
    }
    managed::say(home, home, UNIT);
    bad
}

/// `enable [NAME] [--sandbox BOX]`, `disable [NAME]` or `status [NAME]`. Only
/// `status` without a name is for all.
pub(super) fn run(
    admission: &impl Reservations,
    op: &str,
    home: &Path,
    args: impl Iterator<Item = OsString>,
) -> Result<(), Failure> {
    let mut args = args.peekable();
    let given = args.next_if(|word| !word.as_encoded_bytes().starts_with(b"--"));
    let sandbox = match (args.next(), args.next(), args.next()) {
        (None, ..) => None,
        (Some(word), Some(name), None) if op == "enable" && word == "--sandbox" => Some(name),
        _ => return Err(Failure::Usage),
    };
    if op == "status" && given.is_none() {
        return overview(admission, home);
    }
    let name = several::name(given.as_deref().map_or(Ok(DEFAULT), arg)?)?;
    let mut buf = [0; 4096];
    let dir = several::place(home, name.as_str(), &mut buf)?;
    let named = name.as_str() != DEFAULT;
    // A name that is mistyped leaves nothing.
    let new = !dir.try_exists()?;
    if op == "enable" && (!named || sandbox.is_some()) {
        td_fs::private_dir(dir)?;
    }
    match td_fs::check_private_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if named {
                return Err(wrong(
                    "no reviewer here has that name: `td-forge reviewer status` shows them, and td-forge/OPERATOR.md, \"Several reviewers on one machine\", says how to add one",
                ));
            }
            println!("reviewer: not set up");
            return Ok(());
        }
        found => found?,
    }
    // As `serve` names it.
    let dir = &dir.canonicalize()?;
    match op {
        "enable" => {
            let sandbox = sandbox.as_deref().map(arg).transpose()?;
            let done = enable(admission, home, dir, sandbox);
            if done.is_err() && named && new {
                // It is empty unless more was done than could be undone.
                let _ = fs::remove_dir(dir);
            }
            done
        }
        "disable" => disable(dir),
        _ => status(dir),
    }
}
