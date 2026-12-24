//! td-mixer: the sound panel (applications/audio.md#the-daemon-and-its-account). It takes no
//! argument but these.
#![forbid(unsafe_code)]

mod recorder;
mod window;

use std::io::Write;
use std::process::ExitCode;

const USAGE: &str = "td-mixer
  Open the sound panel: the playing output's level, every output, and
  each application's level, from td-audio's socket
  /run/td-audio/native. Up/Down move, Left/Right step a level by 5%,
  m mutes it, Return makes an output the one that plays.
td-mixer --recorder
  Record private voice memos in ~/Recordings, play them back or test speakers.
td-mixer --preview WIDTHxHEIGHT
  Write the window's first frame as a PPM to standard output, without
  asking the daemon anything.
td-mixer --font-license
  Print the embedded font notices.

In the sound panel, F1 or a click on the status row lists the keys.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "td-mixer: {message}");
            ExitCode::FAILURE
        }
    }
}

enum Error {
    Usage,
    Window(String),
    Write(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage => f.write_str(USAGE),
            Self::Window(message) if message.is_empty() => f.write_str("out of memory"),
            Self::Window(message) => f.write_str(message),
            Self::Write(error) => std::fmt::Display::fmt(error, f),
        }
    }
}

fn run() -> Result<(), Error> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    match first.as_ref().and_then(|arg| arg.to_str()) {
        Some("--help" | "-h") => {
            let _ = writeln!(std::io::stdout().lock(), "{USAGE}");
            Ok(())
        }
        Some("--font-license") => {
            let _ = write!(
                std::io::stdout().lock(),
                "{}\n{}\n{}\n{}",
                td_ui::notices::FONT_PROVENANCE,
                td_ui::notices::FONT_COPYING,
                td_ui::notices::FONT_LICENSE,
                td_ui::notices::OUTLINE_FACE
            );
            Ok(())
        }
        Some("--recorder") if args.next().is_none() => recorder::run().map_err(Error::Window),
        Some("--preview") => {
            let size = args
                .next()
                .and_then(|arg| arg.into_string().ok())
                .ok_or(Error::Usage)?;
            let (width, height) = size
                .split_once('x')
                .and_then(|(w, h)| Some((w.parse::<usize>().ok()?, h.parse::<usize>().ok()?)))
                .ok_or(Error::Usage)?;
            if args.next().is_some() {
                return Err(Error::Usage);
            }
            let ppm = window::preview(width, height).map_err(Error::Window)?;
            std::io::stdout()
                .lock()
                .write_all(&ppm)
                .map_err(Error::Write)
        }
        Some(_) => Err(Error::Usage),
        None => window::run().map_err(Error::Window),
    }
}
