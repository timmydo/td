//! td-web, td's own document browser (td-web/DESIGN.md): HTML, text,
//! PNG, JPEG, GIF, WebP and AVIF over `http` and `https`, fetched through td's fetch
//! service and shown in a td-ui window. Use --no-script to disable JavaScript.
#![forbid(unsafe_code)]

mod app;
mod blocking;
mod bookmarks;
// The bus address and authentication line, and the codec every td bus
// client shares, for the link intake (`links.rs`).
#[path = "../../td-busd/src/bus_client.rs"]
// Its own tests, compiled here too, keep their unwraps and panics.
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared bus client is broader than the link intake"
)]
mod bus_client;
mod cookies;
mod document;
mod fetch;
mod files;
mod fonts;
#[cfg(test)]
#[path = "tests/forgotten.rs"]
mod forgotten;
mod forms;
mod history;
mod left_out;
// The one grammar of a td-mux:// link, td-mux's.
#[path = "../../td-mux-core/src/link.rs"]
mod link;
mod links;
#[cfg(test)]
mod made;
mod memory;
#[path = "../../td-busd/src/message.rs"]
// Its own tests, compiled here too, keep their unwraps and panics.
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod message;
#[path = "../../td-busd/src/name.rs"]
// Its own tests, compiled here too, keep their unwraps and panics.
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod name;
mod origins;
mod pages;
mod pick;
mod picture;
mod pictures;
// The portal intake an application's intake runs over (`links.rs`).
#[path = "../../td-busd/src/portal_intake.rs"]
mod portal_intake;
// The portal's OpenURI, which takes a link to a session (`session_link.rs`).
#[path = "../../td-busd/src/portal_open.rs"]
// Its own tests, compiled here too, keep their unwraps and panics.
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(dead_code, reason = "td-web hands over links, not files")]
mod portal_open;
mod profile;
mod reader;
mod realms;
mod save;
mod session_link;
mod shown;
mod sites;
mod submit;
mod subresource;
mod suggest;
mod tabs;
#[path = "../../td-busd/src/wire.rs"]
// Its own tests, compiled here too, keep their unwraps and panics.
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod wire;
mod worker;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: td-web [--private] [--no-script] [--control-socket PATH] [URL]
       td-web --help actions
       td-web --font-license

td's document browser: HTML, text, PNG, JPEG, GIF, WebP and AVIF over http and https,
fetched through td's fetch service. JavaScript runs by default in isolated site processes.
Ctrl+Shift+J toggles JavaScript for the current site and reloads.
--no-script turns it off for all sites, including in private mode.
The site toggle cannot override --no-script.
An address without a scheme is taken as https. --control-socket serves
td-ui's driven seam on a private socket at PATH, an absolute path in a
directory of mode 0700. --private starts a private window, which reads
and keeps nothing of the profile. --help actions lists its actions.
";

/// What the command line asks.
enum Command {
    Run {
        start: Option<String>,
        control: Option<PathBuf>,
        private: bool,
        script: bool,
    },
    Help,
    Actions,
    FontLicense,
    Version,
}

fn parse(args: Vec<OsString>) -> Option<Command> {
    match args.as_slice() {
        [flag] if flag == "--help" || flag == "-h" => return Some(Command::Help),
        [flag, what] if flag == "--help" && what == "actions" => return Some(Command::Actions),
        [flag] if flag == "--font-license" => return Some(Command::FontLicense),
        [flag] if flag == "--version" => return Some(Command::Version),
        _ => {}
    }
    let mut start = None;
    let mut control = None;
    let mut private = false;
    let mut script = true;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--private" && !private {
            private = true;
        } else if arg == "--no-script" && script {
            script = false;
        } else if arg == "--control-socket" && control.is_none() {
            control = Some(PathBuf::from(args.next()?));
        } else if start.is_none() && !arg.to_str()?.starts_with('-') {
            start = Some(arg.into_string().ok()?);
        } else {
            return None;
        }
    }
    Some(Command::Run {
        start,
        control,
        private,
        script,
    })
}

const KEY_WORKER: &str = "--website-key-worker";

fn main() -> ExitCode {
    realms::enter();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let [verb, index, inode, rdev] = args.as_slice() {
        if verb == KEY_WORKER {
            if let (Some(i), Some(n), Some(r)) = (index.to_str(), inode.to_str(), rdev.to_str()) {
                if std::env::vars_os().next().is_none()
                    && td_fido::fido_device::browser_worker(i, n, r).is_ok()
                {
                    return ExitCode::SUCCESS;
                }
            }
            return ExitCode::FAILURE;
        }
    }
    let (start, control, private, script) = match parse(args) {
        Some(Command::Run {
            start,
            control,
            private,
            script,
        }) => (start, control, private, script),
        Some(Command::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some(Command::Actions) => {
            print!("{}", td_ui::driven::help(app::control::BINDINGS));
            return ExitCode::SUCCESS;
        }
        Some(Command::FontLicense) => {
            use td_ui::notices::{FONT_COPYING, FONT_LICENSE, FONT_PROVENANCE, OUTLINE_FACE};
            print!(
                "{FONT_PROVENANCE}\n{}\n{FONT_COPYING}\n{FONT_LICENSE}\n{OUTLINE_FACE}",
                include_str!("../data/README.md")
            );
            return ExitCode::SUCCESS;
        }
        Some(Command::Version) => {
            println!("td-web {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        None => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match app::run(start, control, private, script) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("td-web: {why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn run(list: &[&str]) -> Option<(Option<String>, Option<PathBuf>)> {
        match parse(args(list))? {
            Command::Run {
                start,
                control,
                private: false,
                script: true,
            } => Some((start, control)),
            _ => panic!("not a run: {list:?}"),
        }
    }

    #[test]
    fn the_command_line_takes_an_address_and_a_socket_in_either_order() {
        assert_eq!(run(&[]), Some((None, None)));
        assert_eq!(
            run(&["example.org"]),
            Some((Some("example.org".into()), None))
        );
        let both = Some((Some("example.org".into()), Some(PathBuf::from("/run/s"))));
        assert_eq!(run(&["--control-socket", "/run/s", "example.org"]), both);
        assert_eq!(run(&["example.org", "--control-socket", "/run/s"]), both);
        assert!(matches!(parse(args(&["--help"])), Some(Command::Help)));
        assert!(matches!(parse(args(&["-h"])), Some(Command::Help)));
        assert!(matches!(
            parse(args(&["--help", "actions"])),
            Some(Command::Actions)
        ));
        assert!(matches!(
            parse(args(&["--version"])),
            Some(Command::Version)
        ));
    }

    #[test]
    fn scripts_default_on_and_can_be_disabled_for_the_run() {
        for list in [
            &["--private", "--no-script", "example.org"][..],
            &["example.org", "--no-script"],
            &["--no-script"],
            &["--control-socket", "/run/s", "--no-script", "--private"],
        ] {
            assert!(matches!(
                parse(args(list)),
                Some(Command::Run { script: false, .. })
            ));
        }
        assert!(matches!(
            parse(args(&["--private"])),
            Some(Command::Run { script: true, .. })
        ));
        assert!(parse(args(&["--no-script", "--no-script"])).is_none());
        assert!(parse(args(&["--script"])).is_none());
        assert!(matches!(
            parse(args(&["--font-license"])),
            Some(Command::FontLicense)
        ));
    }

    /// `--private` asks a private window, once, anywhere on the line.
    #[test]
    fn the_command_line_asks_a_private_window() {
        for list in [
            &["--private"][..],
            &["--private", "example.org"],
            &["example.org", "--private", "--control-socket", "/run/s"],
        ] {
            assert!(
                matches!(parse(args(list)), Some(Command::Run { private: true, .. })),
                "{list:?}"
            );
        }
        assert!(parse(args(&["--private", "--private"])).is_none());
    }

    #[test]
    fn a_command_line_past_its_grammar_is_refused() {
        for list in [
            &["--control-socket"][..],
            &["--control-socket", "/a", "--control-socket", "/b"],
            &["a", "b"],
            &["-x"],
            &["--help", "keys"],
            &["a", "--help"],
        ] {
            assert!(parse(args(list)).is_none(), "{list:?}");
        }
        // A socket's path is the OS's bytes; an address must be UTF-8.
        let raw = OsString::from_vec(vec![b'/', 0xff]);
        let parsed = parse(vec![OsString::from("--control-socket"), raw.clone()]);
        assert!(
            matches!(parsed, Some(Command::Run { control: Some(path), .. }) if path.as_os_str() == raw)
        );
        assert!(parse(vec![OsString::from_vec(vec![0xff])]).is_none());
    }
}
