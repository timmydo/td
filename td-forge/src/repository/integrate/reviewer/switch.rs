//! Turning the reviewer that td-svc keeps on and off, and how it is
//! (DESIGN.md, "The reviewer as a service").
use super::*;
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
pub(super) fn enter(dir: &Path, machine: Option<&str>) -> Result<(), Failure> {
    if BOX.stands(dir)? != Stands::On {
        return Ok(());
    }
    let mut cmd = inside(boxed(dir)?.as_str());
    cmd.arg("serve");
    if let Some(machine) = machine {
        cmd.args(["--machine", machine]);
    }
    Err(cmd.exec().into())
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
fn enable(home: &Path, dir: &Path, name: Option<&str>) -> Result<(), Failure> {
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
                        "the sandbox it had before did not answer, so what runs there may go on: if that sandbox is gone, delete ~/.config/td-reviewer/sandbox.off",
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
            // The person has seen to it. One that runs goes on by itself.
            forget(dir, FAILING)?;
            forget(dir, PAUSED)?;
            if SETUP.stands(dir)? != Stands::On {
                SETUP.turn(dir, true)?;
            }
        }
    }
    match managed::wake(home, dir, UNIT) {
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

fn status(home: &Path, dir: &Path) -> Result<(), Failure> {
    if in_sandbox(dir)? {
        let on = BOX.stands(dir)? == Stands::On;
        let name = boxed(dir)?;
        println!(
            "sandbox {}: {}",
            name.as_str(),
            if on { "on" } else { "off" }
        );
        managed::say(home, dir, UNIT);
        return match inside(name.as_str()).arg("status").status()?.success() {
            true => Ok(()),
            false => Err(wrong("its sandbox did not answer")),
        };
    }
    let runs = managed::active(&directory(dir)?)?;
    let paused = ready::child_path(dir, PAUSED, &mut [0; 4096])?.try_exists()?;
    println!(
        "reviewer: {}",
        match (SETUP.stands(dir)?, runs) {
            (Stands::On, _) if paused =>
                "on, but it needs you: mend its CLI, then `td-forge reviewer enable`",
            (Stands::On, true) => "on, running",
            (Stands::On, false) => "on, not running",
            (_, true) => "off, ending its last reviews",
            (Stands::Off, false) => "off",
            (Stands::Missing, false) => "not set up",
        }
    );
    managed::say(home, dir, UNIT);
    for (what, name) in NOTES {
        let (mut path, mut text) = ([0; 4096], [0; NOTE]);
        let file = File::open(ready::child_path(dir, name, &mut path)?);
        match file.and_then(|file| crate::memory::read_text(file, &mut text)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            // The machine may have lost its power before it was whole.
            Err(_) | Ok("") => println!("{what}: the note cannot be read"),
            Ok(text) => println!("{what}: {}", text.trim_end()),
        }
    }
    Ok(())
}

pub(super) fn run(
    op: &str,
    home: &Path,
    dir: &Path,
    mut args: impl Iterator<Item = OsString>,
) -> Result<(), Failure> {
    let name = match (args.next(), args.next(), args.next()) {
        (None, ..) => None,
        (Some(word), Some(name), None) if op == "enable" && word == "--sandbox" => Some(name),
        _ => return Err(Failure::Usage),
    };
    if op == "enable" {
        td_fs::private_dir(dir)?;
    }
    match td_fs::check_private_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            println!("reviewer: not set up");
            return Ok(());
        }
        found => found?,
    }
    // As `serve` names it.
    let dir = &dir.canonicalize()?;
    match op {
        "enable" => enable(home, dir, name.as_deref().map(arg).transpose()?),
        "disable" => disable(dir),
        _ => status(home, dir),
    }
}
