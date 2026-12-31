//! A `web` launcher entry's page in td-web (td-term/DESIGN.md, "Own launcher
//! entries"). Everything here is what the person can do from a shell: ask the
//! compositor to start or raise td-web, and the desktop portal to hand it
//! the link.

use crate::entries::{said, MEMORY, UNLIMITED};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const WEB: &str = "web";
/// What `td-ctl launch web` sends.
const LAUNCH: &[u8] = b"launch web\n";
/// td-open's status when the browser it names is not running
/// (`portal_open::ABSENT`).
const NOT_RUNNING: i32 = 3;
/// The registry's bound where root reads it (td-authd/src/software.rs).
const REGISTRY_BYTES: u64 = 1024 * 1024;
/// What a message can hold of an answer or of a program's last words.
const SAID: usize = 512;

pub struct Desktop {
    /// The compositor's control socket, if this session has one.
    pub control: Option<OsString>,
    /// Which package of the image each application is.
    pub registry: OsString,
    /// How long one answer of the compositor may take: past the five seconds
    /// it gives a conversation itself, as td-software waits.
    pub answer: Duration,
    /// How long the compositor may answer that it cannot start td-web yet.
    /// It asks root within a second, and a queue ahead of it moves as fast.
    pub settled: Duration,
    /// How long td-web has to start: what the image's own boot gives its
    /// first window (`APPLICATION_READY_TIMEOUT_SECS`).
    pub started: Duration,
    /// A person does not notice this much on top of a program's start.
    pub again: Duration,
}

impl Desktop {
    /// This session's.
    pub fn here() -> Self {
        Self {
            control: std::env::var_os("TD_CONTROL_SOCKET"),
            registry: "/etc/td-applications.tsv".into(),
            answer: Duration::from_secs(7),
            settled: Duration::from_secs(10),
            started: Duration::from_secs(120),
            again: Duration::from_millis(250),
        }
    }
}

/// The session bus of `uid`, which the environment of a terminal of td's does
/// not name.
pub fn bus(uid: u32) -> String {
    said(format_args!("unix:path=/run/td-bus/{uid}/bus"))
}

/// Opens `link` in td-web, started first if it is not running, or says why
/// it did not open. Nothing else is asked to open it instead. Only what
/// passes is waited for: a compositor that says "not yet", and then a td-web
/// that is on its way.
pub fn open(
    desktop: &Desktop,
    link: &str,
    program: impl Fn(&str) -> Result<Command, String>,
) -> Result<(), String> {
    let opener = opener(Path::new(&desktop.registry))?;
    let control = desktop
        .control
        .as_deref()
        .ok_or("td-web was not started: this is no td session")?;
    let begun = Instant::now();
    // Asked for once: after it td-web is on its way, and closing it then is
    // the person's word.
    while let Err((passes, why)) = launch(Path::new(control), desktop.answer) {
        if !passes || begun.elapsed() >= desktop.settled {
            return Err(said(format_args!("td-web was not started: {why}")));
        }
        std::thread::sleep(desktop.again);
    }
    let begun = Instant::now();
    loop {
        let mut command = program(&opener)?;
        command.args(["--with", WEB, link]);
        let mut storage = [0; SAID];
        let (ended, last) = run(command, &mut storage)
            .map_err(|error| said(format_args!("{opener} could not be run: {error}")))?;
        if ended.success() {
            return Ok(());
        }
        if ended.code() != Some(NOT_RUNNING) || begun.elapsed() >= desktop.started {
            return Err(match last.trim() {
                "" => said(format_args!(
                    "td-web did not open the page: td-open ended with {ended}"
                )),
                last => said(format_args!("td-web did not open the page: {last}")),
            });
        }
        std::thread::sleep(desktop.again);
    }
}

/// Has the compositor raise td-web, or have root start it, or answers whether
/// what kept it from that passes, and what it was.
fn launch(control: &Path, within: Duration) -> Result<(), (bool, String)> {
    let failed = |error: io::Error| {
        let why = match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                said(format_args!("the compositor did not answer in time"))
            }
            _ => said(format_args!("the compositor cannot be asked: {error}")),
        };
        (false, why)
    };
    let mut stream = UnixStream::connect(control).map_err(failed)?;
    stream
        .set_write_timeout(Some(within))
        .and_then(|()| stream.set_read_timeout(Some(within)))
        .and_then(|()| stream.write_all(LAUNCH))
        .map_err(failed)?;
    let mut storage = [0; SAID];
    let answer = read(&mut stream, &mut storage).map_err(failed)?;
    let answer = answer.lines().next().unwrap_or_default();
    if answer == "ok" {
        return Ok(());
    }
    let (passes, why) = match answer.split_once(' ') {
        Some(("unavailable", why)) => (true, why),
        Some(("error", why)) => (false, why),
        _ => (false, "the compositor's answer is not one"),
    };
    Err((passes, said(format_args!("{why}"))))
}

/// td-web's own td-open, in the package the image ships.
fn opener(registry: &Path) -> Result<String, String> {
    let table = td_fs::read_bounded(registry, REGISTRY_BYTES)
        .map_err(|error| said(format_args!("the list of applications: {error}")))?;
    let package = std::str::from_utf8(&table)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find_map(|(name, package)| (name == WEB).then_some(package))
        .ok_or("this td has no td-web")?;
    td_alloc::format_in(&UNLIMITED, format_args!("{package}/files/bin/td-open"))
        .map_err(|_| MEMORY.into())
}

/// How a program ended, and what it said of a failure.
fn run(mut command: Command, storage: &mut [u8]) -> io::Result<(ExitStatus, &str)> {
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut words = "";
    if let Some(mut errors) = child.stderr.take() {
        words = read(&mut errors, storage).unwrap_or_default();
        let _ = io::copy(&mut errors, &mut io::sink());
    }
    Ok((child.wait()?, words))
}

/// The text `source` says, cut to `storage`.
fn read<'a>(source: &mut impl Read, storage: &'a mut [u8]) -> io::Result<&'a str> {
    let mut used = 0usize;
    while let Some(room @ [_, ..]) = storage.get_mut(used..) {
        match source.read(room) {
            Ok(0) => break,
            Ok(count) => used = used.saturating_add(count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let text = storage.get(..used).unwrap_or_default();
    let whole = match std::str::from_utf8(text) {
        Ok(_) => used,
        Err(cut) => cut.valid_up_to(),
    };
    let text = text.get(..whole).unwrap_or_default();
    Ok(std::str::from_utf8(text).unwrap_or_default())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use td_fs::TempDir;

    const LINK: &str = "https://e.example/a?b=c&d='$(id)'#e";
    const HAND: &str = "open --with web https://e.example/a?b=c&d='$(id)'#e";
    const LONG: Duration = Duration::from_secs(60);

    /// Makes `script` the program at `path`. A shell writes it: a descriptor
    /// that this process has open for writing is copied into each child that
    /// another test's thread is starting, and until that child runs its own
    /// program Linux refuses to run this one (ETXTBSY).
    pub fn program(path: &Path, script: &str) {
        let written = Command::new("/bin/sh")
            .args(["-c", "printf %s \"$2\" > \"$1\"", "sh"])
            .arg(path)
            .arg(script)
            .status()
            .unwrap();
        assert!(written.success(), "{written}: {}", path.display());
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(path, mode).unwrap();
    }

    /// A compositor that gives `answers` in turn, and a td-open that does as
    /// `opener` says, `$n` counting its calls from 1. Both write what they
    /// were asked into `log`.
    pub fn desktop(answers: &'static [&'static str], opener: &str) -> (TempDir, Desktop) {
        let home = TempDir::new("td-term-web").unwrap();
        let at = home.path().to_path_buf();
        let bin = at.join("web/files/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "#!/bin/sh\necho x >> '{at}/calls'\n\
             n=0; while read -r _; do n=$((n+1)); done < '{at}/calls'\n\
             echo \"open $*\" >> '{at}/log'\n{opener}\n",
            at = at.display()
        );
        program(&bin.join("td-open"), &script);
        let table = format!("mail\t/nowhere\nweb\t{}/web\nwebs\t/x\n", at.display());
        std::fs::write(at.join("registry"), table).unwrap();
        let listener = UnixListener::bind(at.join("control")).unwrap();
        let log = at.join("log");
        std::thread::spawn(move || {
            for answer in answers {
                let mut stream = listener.accept().unwrap().0;
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let mut log = std::fs::File::options()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .unwrap();
                log.write_all(line.as_bytes()).unwrap();
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        let desktop = Desktop {
            control: Some(at.join("control").into()),
            registry: at.join("registry").into(),
            answer: LONG,
            settled: LONG,
            started: LONG,
            again: Duration::from_millis(1),
        };
        (home, desktop)
    }

    fn opened(desktop: &Desktop) -> Result<(), String> {
        open(desktop, LINK, |program| Ok(Command::new(program)))
    }

    fn log(home: &TempDir) -> Vec<String> {
        let log = std::fs::read_to_string(home.path().join("log")).unwrap_or_default();
        log.lines().map(str::to_string).collect()
    }

    #[test]
    fn a_running_td_web_is_raised_and_takes_the_link_as_one_word() {
        let (home, desktop) = desktop(&["ok\n"], "[ $# = 3 ] || exit 9");
        assert_eq!(opened(&desktop), Ok(()));
        assert_eq!(log(&home), ["launch web", HAND]);
    }

    /// Asked for once, then waited for until it takes the link.
    #[test]
    fn a_td_web_that_is_not_running_is_started_and_waited_for() {
        let (home, desktop) = desktop(&["unavailable later\n", "ok\n"], "[ $n -ge 3 ] || exit 3");
        assert_eq!(opened(&desktop), Ok(()));
        assert_eq!(log(&home), ["launch web", "launch web", HAND, HAND, HAND]);
    }

    /// Each is told at the first try, however long td-web may take.
    #[test]
    fn a_failure_that_does_not_pass_is_told_at_once() {
        for (answer, why) in [
            (&["error the session is locked\n"], "the session is locked"),
            (&["huh\n"], "the compositor's answer is not one"),
            (&[""], "the compositor's answer is not one"),
        ] {
            let (home, desktop) = desktop(answer, "");
            assert_eq!(
                opened(&desktop),
                Err(format!("td-web was not started: {why}"))
            );
            assert_eq!(log(&home), ["launch web"]);
        }
        for (ends, why) in [
            ("echo td-open: no >&2; exit 1", "td-open: no"),
            ("exit 1", "td-open ended with exit status: 1"),
            ("kill -KILL $$", "td-open ended with signal: 9"),
        ] {
            let (home, desktop) = desktop(&["ok\n"], ends);
            let told = opened(&desktop).unwrap_err();
            let why = format!("td-web did not open the page: {why}");
            assert!(told.starts_with(&why), "{told}");
            assert_eq!(log(&home), ["launch web", HAND]);
        }
    }

    #[test]
    fn what_should_pass_and_does_not_is_told_in_the_end() {
        let (_home, mut never) = desktop(&["ok\n"], "echo td-open: no td-web >&2; exit 3");
        never.started = Duration::from_millis(50);
        assert_eq!(
            opened(&never),
            Err("td-web did not open the page: td-open: no td-web".into())
        );
        let (_home, mut never) = desktop(&["unavailable ask again shortly\n"; 9], "");
        never.settled = Duration::ZERO;
        assert_eq!(
            opened(&never),
            Err("td-web was not started: ask again shortly".into())
        );
        // A compositor that takes the request and says nothing.
        let (home, mut never) = desktop(&[], "");
        let silent = home.path().join("silent");
        let _listens = UnixListener::bind(&silent).unwrap();
        never.control = Some(silent.into());
        never.answer = Duration::from_millis(50);
        assert_eq!(
            opened(&never),
            Err("td-web was not started: the compositor did not answer in time".into())
        );
        assert!(log(&home).is_empty());
    }

    #[test]
    fn a_session_without_a_compositor_or_td_web_says_so() {
        let (home, mut desktop) = desktop(&[], "");
        desktop.control = Some(home.path().join("none").into());
        let why = opened(&desktop).unwrap_err();
        assert!(
            why.contains("the compositor cannot be asked: No such file"),
            "{why}"
        );
        desktop.control = None;
        let why = opened(&desktop).unwrap_err();
        assert!(why.ends_with("this is no td session"), "{why}");
        // None by a name that only begins so.
        std::fs::write(home.path().join("registry"), "webs\t/x\n").unwrap();
        assert_eq!(opened(&desktop), Err("this td has no td-web".into()));
    }

    #[test]
    fn a_flood_of_last_words_is_cut_and_does_not_hang() {
        let words = "\u{fc}".repeat(32);
        let flood =
            format!("i=0; while [ $i -lt 3000 ]; do echo {words}; i=$((i+1)); done >&2; exit 1");
        let (_home, desktop) = desktop(&["ok\n"], &flood);
        let why = opened(&desktop).unwrap_err();
        assert!(why.len() < 2 * SAID && why.contains(&words), "{why}");
    }
}
