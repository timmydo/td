//! Linux shell, sockets and PTY boundary of td-mux.
#![forbid(unsafe_code)]

mod client;
mod connect;
mod runtime;
mod server;
mod wire;

use std::{
    env, fmt,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};
use td_alloc::{Alloc, Reservations};

const USAGE:&str = "usage: td-mux connect HOST [TASK] | connect td-mux://HOST[/TASK] | open TASK | open TASK SANDBOX | open TASK --here | new TASK SANDBOX | new TASK --here | attach TASK | list | detach TASK | stop TASK | console
  connect enters TASK on HOST, a name in ~/.ssh/config, or logs in there without one.
  open enters TASK, taking it from any other terminal. With SANDBOX or --here it starts one if there is none.
  console serves one binary list or attachment request as an SSH forced command.
  --here starts /bin/sh -i here with your current authority. Supply isolation first.
  Ctrl-] then d detaches, u/n page back/forward, r redraws, Ctrl-] sends Ctrl-].";

/// The variable that names a session to what runs in it.
const INSIDE: &str = "TD_MUX";

#[derive(Debug)]
enum Error {
    Message(&'static str),
    System(io::Error),
    Terminal(String),
    Refusal([u8; wire::REASON]),
}

impl From<&'static str> for Error {
    fn from(value: &'static str) -> Self {
        Self::Message(value)
    }
}
impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::System(value)
    }
}
impl From<String> for Error {
    fn from(value: String) -> Self {
        Self::Terminal(value)
    }
}
impl From<td_alloc::Error> for Error {
    fn from(_: td_alloc::Error) -> Self {
        Self::Message("buffer allocation refused")
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(s) => f.write_str(s),
            Self::System(e) => e.fmt(f),
            Self::Terminal(s) => f.write_str(s),
            Self::Refusal(bytes) => f.write_str(
                std::str::from_utf8(bytes)
                    .unwrap_or("launch refused")
                    .trim_end(),
            ),
        }
    }
}
type Result<T> = std::result::Result<T, Error>;

fn sandbox_name(target: &str) -> bool {
    target.len() <= 64
        && target
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_lowercase)
        && target
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

fn current_sandbox() -> Option<String> {
    env::var("TD_SANDBOX")
        .ok()
        .filter(|name| sandbox_name(name))
}

fn run(admission: &impl Reservations) -> Result<()> {
    let mut args = env::args_os().skip(1);
    let command = args.next().ok_or(USAGE)?;
    let name = args.next();
    let workspace = args.next();
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let command = command.to_str().ok_or(USAGE)?;
    if name.is_none() {
        return match command {
            "help" | "--help" => {
                writeln!(io::stdout(), "{USAGE}")?;
                Ok(())
            }
            "selftest" => selftest(admission),
            "list" => runtime::Directory::open("x")?.list(),
            "console" => client::console(),
            _ => Err(USAGE.into()),
        };
    }
    let name = name.as_deref().and_then(|s|s.to_str()).filter(|s|td_mux_core::task(s)).ok_or("expected a task name of up to 32 ASCII letters, digits, -_. starting with a letter or digit")?;
    if let Some(target) = workspace {
        let target = target.to_str().ok_or(USAGE)?;
        if target != "--here" && !sandbox_name(target) {
            return Err("expected a td-sandbox name or --here".into());
        }
        return match command {
            "open" => client::open(name, target),
            "new" => client::start(name, target),
            "--serve" => server::start(admission, name, target),
            _ => Err(USAGE.into()),
        };
    }
    let dial = || runtime::Directory::open(name)?.dial(name);
    match command {
        "attach" => client::attach(name, dial()?),
        "open" => client::enter(name),
        "stop" => wire::control(dial()?, b'S'),
        "detach" => wire::control(dial()?, b'D'),
        _ => Err(USAGE.into()),
    }
}

fn selftest(admission: &impl Reservations) -> Result<()> {
    use td_vt::vt::Terminal;
    let mut model = Terminal::new_in(admission, 3, 20).map_err(|_| "grid refused")?;
    model.feed(b"ready\x1b]52;c;YQ==\x07");
    let mut frame = server::Frame::new();
    let mut shadow = [td_mux_core::BLANK; 60];
    frame.paint(admission, &model, &mut shadow, true, 0)?;
    if !frame.text().contains("ready")
        || frame.text().contains("\x1b]")
        || td_mux_core::task("../x")
    {
        return Err("redraw selftest failed".into());
    }
    let shell = server::command(admission, "work")?;
    if shell.program != Path::new("/bin/td-sandbox")
        || !shell.leads_session
        || shell.arguments != ["shell", "work"]
    {
        return Err("shell selftest failed".into());
    }
    Ok(())
}

/// How `open TASK` alone fails, apart from the 1 of a td-mux that has no such
/// form, so that `connect` can tell a person which it was.
const NOT_ENTERED: u8 = 2;

fn main() -> ExitCode {
    let admission = Alloc::UNLIMITED;
    let mut words = env::args_os().skip(1);
    let command = words.next();
    if command.as_ref().is_some_and(|word| word == "connect") {
        return connect::main(&admission, words);
    }
    match run(&admission) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "td-mux: {error}");
            if command.is_some_and(|word| word == "open") && words.count() == 1 {
                ExitCode::from(NOT_ENTERED)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
