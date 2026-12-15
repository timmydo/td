#![forbid(unsafe_code)]

mod transport;
mod viewer;

use std::env;
use std::process::ExitCode;
use td_remote::Host;

static PROCESS_RESERVATIONS: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

fn diagnostic(why: impl std::fmt::Display) -> String {
    td_alloc::format_in(&PROCESS_RESERVATIONS, format_args!("{why}")).unwrap_or_default()
}

fn run() -> Result<(), String> {
    let mut words = env::args_os().skip(1);
    const USAGE: &str = "usage: td-desktop [--fit] [user@]host";
    let arg = words.next();
    let second = words.next();
    if words.next().is_some() {
        return Err(diagnostic(USAGE));
    }
    match (
        arg.as_deref().and_then(std::ffi::OsStr::to_str),
        second.as_deref(),
    ) {
        (Some("--help"), None) => {
            println!("{USAGE}\nThe desktop matches the window when the host supports resizing. --fit keeps the remote layout and scales the whole desktop.\nF7 asks td-agent about the remote screen on supported hosts. On td, Super+Shift+A records a voice prompt for a version 4 host. F8 opens remote apps and workspaces. F9 copies text from the desktop. F10 sends local clipboard text.");
            Ok(())
        }
        // Previously installed viewport viewers invoke the second spelling.
        (Some("--serve" | "--serve-viewport"), None) => transport::serve(),
        (Some("--fit"), Some(host)) => viewer::run(
            Host::parse(host.to_str().ok_or_else(|| diagnostic(USAGE))?)?,
            false,
        ),
        (Some(host), None) if !host.starts_with('-') => viewer::run(Host::parse(host)?, true),
        _ => Err(diagnostic(USAGE)),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("td-desktop: {why}");
            ExitCode::FAILURE
        }
    }
}
