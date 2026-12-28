//! `td-mux connect`: this terminal into a session on another machine, by ssh
//! (DESIGN.md, "A link to a session"). The names may come from any web page,
//! so nothing but `link`'s two plain names reaches ssh, and only for a machine
//! that the person's own ssh configuration names.

use crate::{Error, Result};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    os::unix::process::ExitStatusExt,
    process::{Command, ExitCode},
    time::{Duration, Instant},
};
use td_alloc::Reservations;
use td_mux_core::link::{Target, SCHEME};
use td_remote::aliases::{aliases, Config, Unread};

const USAGE: &str = "usage: td-mux connect HOST [SESSION] | connect td-mux://HOST[/SESSION]
  HOST is a name from your ~/.ssh/config, of up to 64 letters, digits and -_.
  SESSION is a td-mux session there, of up to 32. Both start with a letter or
  digit. Without SESSION this is a plain login.";
const HOLD: &str = "--hold";
/// Linux opens no longer path.
const PATH_BYTES: usize = 4096;
/// Ctrl-C at a prompt or while reconnecting: the person ended it.
const INTERRUPTED: u8 = 130;
/// A failed login shell's word for a program that is not there.
const NOT_FOUND: u8 = 127;
/// Enter typed before the message was on screen closes nothing.
const TO_READ: Duration = Duration::from_millis(500);

/// Runs it to its end. The status is ssh's, or 1 if none was started.
pub fn main(admission: &impl Reservations, words: impl Iterator<Item = OsString>) -> ExitCode {
    let mut words = words.peekable();
    let hold = words.next_if(|word| word == HOLD).is_some();
    let status = match connect(admission, words) {
        Ok(Some(status @ (0 | INTERRUPTED))) => return ExitCode::from(status),
        Ok(Some(status)) => {
            if hold {
                say(format_args!("ssh ended with status {status}."));
            }
            status
        }
        Ok(None) => 1,
        Err(error) => {
            say(format_args!("{error}"));
            1
        }
    };
    if hold {
        let _ = write!(io::stderr(), "Press Enter to close this window. ");
        read_enter(Instant::now());
    }
    ExitCode::from(status)
}

fn say(what: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr(), "td-mux: {what}");
}

fn read_enter(asked: Instant) {
    let mut byte = [0];
    while matches!(io::stdin().read(&mut byte), Ok(1)) {
        // An ssh that a signal ended can leave the terminal raw, where Enter is CR.
        if matches!(byte, [b'\n' | b'\r']) && asked.elapsed() >= TO_READ {
            break;
        }
    }
}

/// ssh's status, or None once the person was told why there was no ssh.
fn connect(
    admission: &impl Reservations,
    mut words: impl Iterator<Item = OsString>,
) -> Result<Option<u8>> {
    let first = words.next().ok_or(USAGE)?;
    let second = words.next();
    if words.next().is_some() {
        return Err(USAGE.into());
    }
    let first = first.to_str().ok_or(USAGE)?;
    let target = match &second {
        None if first.starts_with(SCHEME) => Target::parse(first),
        None => Target::new(first, None),
        Some(session) => session
            .to_str()
            .and_then(|session| Target::new(first, Some(session))),
    }
    .ok_or(USAGE)?;
    if !known(admission, target.host)? {
        unknown(target.host);
        return Ok(None);
    }
    let mut option = [0; 64];
    let ended = command(&target, &mut option)?.status().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Error::Message("ssh is not on the PATH")
        } else {
            error.into()
        }
    })?;
    let status = ended
        .code()
        .or_else(|| Some(ended.signal()?.saturating_add(128)))
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(u8::MAX);
    if target.session.is_some() {
        match status {
            NOT_FOUND => say(format_args!(
                "{} has no td-mux on the PATH of an ssh command.",
                target.host
            )),
            // `open SESSION` never ends so, and one from before it does.
            1 => say(format_args!(
                "The td-mux on {} is too old for this: update td on {0}.",
                target.host
            )),
            _ => {}
        }
    }
    Ok(Some(status))
}

/// ssh and exactly what it is given. The session goes as `RemoteCommand`, which
/// stands before the one the person's configuration may have, where a command
/// after the host would be refused beside that, and which their `Reconnect` serves.
fn command(target: &Target<'_>, option: &mut [u8]) -> Result<Command> {
    let mut ssh = Command::new("ssh");
    if let Some(session) = target.session {
        let option =
            td_alloc::format_into(option, format_args!("RemoteCommand=td-mux open {session}"))
                .map_err(|_| "the session's name is too long")?;
        ssh.args(["-t", "-o", option]);
    }
    ssh.args(["--", target.host]);
    Ok(ssh)
}

/// Whether the person's own ssh configuration writes `host` out.
fn known(admission: &impl Reservations, host: &str) -> Result<bool> {
    let home = env::var_os("HOME").ok_or("HOME is unset")?;
    let home = home.to_str().ok_or("HOME is not UTF-8")?;
    // From any other, ssh would read a file elsewhere.
    if !home.starts_with('/') {
        return Err("HOME is not an absolute path".into());
    }
    let mut path = [0; PATH_BYTES];
    let path = td_alloc::format_into(&mut path, format_args!("{home}/.ssh/config"))
        .map_err(|_| "HOME is too long")?;
    // A link there is the person's own, and ssh follows it.
    let path = match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        path => path?,
    };
    let unread = |why| match why {
        Unread::Missing => "~/.ssh/config went away while it was read",
        Unread::Unsafe => {
            "~/.ssh/config is not yours, or others can write to it, so ssh refuses it: \
             see `ls -l ~/.ssh/config`"
        }
        Unread::TooLong => "~/.ssh/config is longer than the 1 MiB that td-ssh reads",
        Unread::Unreadable => "~/.ssh/config cannot be read as text",
    };
    let config = Config::open(&path).map_err(unread)?;
    let mut bytes = td_alloc::filled_vec(admission, config.size(), 0)?;
    let text = config.read(&mut bytes).map_err(unread)?;
    // As ssh compares them.
    let known = aliases(text).any(|alias| alias.eq_ignore_ascii_case(host));
    Ok(known)
}

fn unknown(host: &str) {
    say(format_args!(
        "{host} is not in your SSH settings, so nothing was connected.
If you know this machine, add it to ~/.ssh/config, with its real address:

    Host {host}
        HostName ADDRESS

Only a name written out on a Host line there counts, not a pattern or an Include."
    ));
}
