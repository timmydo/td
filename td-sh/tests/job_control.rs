#![forbid(unsafe_code)]

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};
use td_pty as pty;

#[path = "job_control/matrix.rs"]
mod matrix;

/// Ctrl-Z, the line discipline's default VSUSP character.
const SUSPEND: &[u8] = &[0x1a];
/// Ctrl-C, its default VINTR character.
const INTERRUPT: &[u8] = &[0x03];
/// Ctrl-\, its default VQUIT character.
const QUIT: &[u8] = &[0x1c];

/// How long anything may take. Only what never happens takes that long.
const PATIENCE: Duration = Duration::from_secs(60);

/// A shell that leads a session, and every program started in it.
struct Session {
    /// Collected after all the others: its PID is the session's until then, and names
    /// no other.
    leader: Child,
    /// `end` has been called, which is not to be tried again where it failed.
    ended: bool,
}

impl Session {
    fn id(&self) -> String {
        self.leader.id().to_string()
    }

    /// Whether the shell has ended.
    fn is_over(&self) -> std::io::Result<bool> {
        is_over(&self.id())
    }

    /// Wait until the shell has ended by itself.
    fn leaves(&self) -> std::io::Result<()> {
        let deadline = Instant::now() + PATIENCE;
        while !self.is_over()? {
            assert!(Instant::now() < deadline, "the shell did not leave");
            std::thread::yield_now();
        }
        Ok(())
    }

    /// End the shell and all that it left, and answer how the shell ended.
    fn end(&mut self) -> Result<ExitStatus, Box<dyn std::error::Error>> {
        self.ended = true;
        self.leader.kill()?;
        let deadline = Instant::now() + PATIENCE;
        let mut clear = 0;
        // One look can miss a program that starts meanwhile.
        while clear < 2 {
            // Asked first: what it had started by then is seen.
            let over = self.is_over()?;
            let left = living(&self.id())?;
            clear = if over && left.is_empty() {
                clear + 1
            } else {
                0
            };
            if Instant::now() > deadline {
                return Err(format!("left behind: {left:?}, shell over: {over}").into());
            }
            if !left.is_empty() {
                std::process::Command::new("kill")
                    .arg("-9")
                    .args(left.iter().map(|(pid, ..)| pid))
                    .stderr(std::process::Stdio::null())
                    .status()?;
            }
        }
        Ok(self.leader.wait()?)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.ended {
            let ended = self.end();
            assert!(ended.is_ok() || std::thread::panicking(), "{ended:?}");
        }
    }
}

/// The processes of `session` but the shell that leads it: each one's PID, state and
/// group.
fn programs(session: &str) -> std::io::Result<Vec<(String, String, String)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let stat = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
        let fields = stat.rsplit(") ").next().unwrap_or_default();
        let mut fields = fields.split(' ').map(str::to_owned);
        let (state, group) = (fields.next(), fields.nth(1));
        let pid = entry.file_name().to_string_lossy().into_owned();
        if fields.next().as_deref() == Some(session) && pid != session {
            found.push((pid, state.unwrap_or_default(), group.unwrap_or_default()));
        }
    }
    Ok(found)
}

/// Whether `pid` has ended and is yet to be collected. The first thread of a shell can
/// be a `Z` before the others are gone, which start programs.
fn is_over(pid: &str) -> std::io::Result<bool> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let state = stat.rsplit(") ").next().unwrap_or_default();
    Ok(state.starts_with('Z') && std::fs::read_dir(format!("/proc/{pid}/task"))?.count() == 1)
}

/// Those that have not ended. Whoever is to collect the others may take its time.
fn living(session: &str) -> std::io::Result<Vec<(String, String, String)>> {
    let mut found = programs(session)?;
    found.retain(|(pid, ..)| !is_over(pid).unwrap_or(true));
    Ok(found)
}

/// Whether every one of `threads` that is in `session` sleeps or is stopped. Each is
/// the PID of its process and its `stat`.
fn rests(session: &str, threads: &[(String, String)]) -> bool {
    // What the kernel calls PF_FORKNOEXEC. Any but a first thread has it for good.
    const YET_TO_EXEC: u64 = 0x40;
    let (mut waiting, mut held) = (Vec::new(), Vec::new());
    for (pid, stat) in threads {
        // After the name: the state, the parent, the group, the session, the terminal,
        // its group and the flags.
        let fields = stat.rsplit(") ").next().unwrap_or_default();
        let fields: Vec<&str> = fields.split(' ').collect();
        let [state, parent, _, of, _, _, flags, ..] = fields.as_slice() else {
            continue;
        };
        if *of != session {
            continue;
        }
        let first = stat.split(' ').next() == Some(pid);
        match *state {
            "S" | "Z" => {}
            "T" if first && flags.parse().is_ok_and(|it: u64| it & YET_TO_EXEC != 0) => {
                held.push(*parent);
            }
            "T" => {}
            "D" => waiting.push(pid.as_str()),
            _ => return false,
        }
    }
    // A thread starts a program in that state, and stays in it where the program is
    // stopped before its `exec`. Any other waits for a disk, and goes on.
    waiting.iter().all(|pid| {
        let at = held.iter().position(|parent| parent == pid);
        at.map(|at| held.swap_remove(at)).is_some()
    })
}

/// A shell that waits for a disk is not at rest because a job of it is stopped.
#[test]
fn a_shell_that_waits_for_a_disk_is_busy() {
    let shell = |state: &str| {
        let first = (
            "10".to_owned(),
            "10 (sh) S 3 10 10 34816 10 4194304 1".into(),
        );
        let own = format!("22 (sh) {state} 3 10 10 34816 10 4194368 1");
        [first, ("10".to_owned(), own)]
    };
    let program = |exec: bool| {
        let flags = if exec { 0x40_0000 } else { 0x40_0040 };
        let first = format!("31 (a) b) T 10 31 10 34816 10 {flags} 1");
        let other = "38 (a) b) T 10 31 10 34816 10 4194368 1";
        [first, other.into()].map(|stat| ("31".to_owned(), stat))
    };
    for (state, programs, rest) in [
        ("S", vec![], true),
        ("R", vec![], false),
        ("D", vec![], false),
        ("S", vec![program(true)], true),
        ("D", vec![program(true)], false),
        // It has yet to run what it is started for.
        ("D", vec![program(false)], true),
        ("R", vec![program(false)], false),
    ] {
        let threads = [shell(state).to_vec(), programs.concat()].concat();
        assert_eq!(rests("10", &threads), rest, "{state} {programs:?}");
        assert!(rests("11", &threads), "another session");
    }
}

struct Transcript {
    output: Receiver<pty::Output>,
    pending: Vec<u8>,
}

impl Transcript {
    fn until(&mut self, marker: &[u8]) {
        self.through(marker);
    }

    /// What has been shown, waiting for some for up to `quiet`.
    fn within(&mut self, quiet: Duration) -> Vec<u8> {
        let mut shown = std::mem::take(&mut self.pending);
        while let Ok(pty::Output::Bytes(bytes)) = self.output.recv_timeout(if shown.is_empty() {
            quiet
        } else {
            Duration::ZERO
        }) {
            shown.extend(bytes);
        }
        shown
    }

    /// The output up to and including `marker`.
    fn through(&mut self, marker: &[u8]) -> Vec<u8> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(at) = self
                .pending
                .windows(marker.len())
                .position(|bytes| bytes == marker)
            {
                return self.pending.drain(..at + marker.len()).collect();
            }
            match self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(pty::Output::Bytes(bytes)) => self.pending.extend(bytes),
                other => panic!(
                    "waiting for {:?}: {other:?}, read {:?}",
                    String::from_utf8_lossy(marker),
                    String::from_utf8_lossy(&self.pending)
                ),
            }
        }
    }
}

/// An interactive shell on its own terminal, in a directory where `child` is
/// another td-sh.
struct Fixture {
    transcript: Transcript,
    terminal: pty::Pty,
    session: Session,
    directory: td_fs::TempDir,
}

#[test]
fn terminal_context_stays_out_of_redirected_streams() -> Result<(), Box<dyn std::error::Error>> {
    let terminal = pty::Pty::open()?;
    let slave = terminal.peer()?;
    terminal.master().write_all(b"echo piped\nexit 0\n")?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_td-sh"))
        .env_clear()
        .env("HISTFILE", "")
        .env("TERM", "td-term")
        .stdin(slave)
        .output()?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"piped\n");
    assert!(!output.stderr.contains(&0x1b), "{:?}", output.stderr);
    Ok(())
}

#[test]
fn terminal_context_uses_the_profile_and_each_childs_own_terminal(
) -> Result<(), Box<dyn std::error::Error>> {
    const MARK: &[u8] = b"\x1b]133;A\x07";
    const COLOR: &str = "\x1b[1;36m";
    let mut shell = interactive(":")?;
    let profile = shell.directory.join(".profile");
    // Leave the choice to this shell even if the test host has an /etc/profile.
    let defaults = "unset PS1 NO_COLOR\nexport TERM=td-term\n";
    std::fs::write(&profile, format!("{defaults}NO_COLOR=1\nTD_SSH=1\n"))?;
    shell.say("HOME=$PWD ./child -l")?;
    shell.transcript.until(MARK);
    shell.say("exit 0")?;
    let plain = String::from_utf8(shell.transcript.through(PASTE_MARKS_OFF))?;
    assert!(
        plain.contains('@') && plain.contains("[ssh]") && !plain.contains(COLOR),
        "{plain:?}"
    );
    shell.transcript.until(b"PROMPT ");

    std::fs::write(&profile, format!("{defaults}PS1='from profile '\n"))?;
    shell.say("HOME=$PWD ./child -l")?;
    shell.transcript.until(MARK);
    shell.transcript.until(b"from profile ");
    shell.say("exit 0")?;
    shell.transcript.until(b"PROMPT ");

    std::fs::write(&profile, defaults)?;
    shell.say("HOME=$PWD ./child -l")?;
    shell.transcript.until(MARK);
    for (start, color) in [
        ("NO_COLOR=1 ./child", false),
        ("NO_COLOR= ./child", true),
        ("TERM=dumb ./child", false),
    ] {
        shell.say(start)?;
        let parent = String::from_utf8(shell.transcript.through(PASTE_MARKS_OFF))?;
        assert!(parent.contains(COLOR), "{parent:?}");
        shell.transcript.until(PASTE_MARKS_ON);
        shell.say("exit 0")?;
        let child = String::from_utf8(shell.transcript.through(PASTE_MARKS_OFF))?;
        assert_eq!(child.contains(COLOR), color, "{start}: {child:?}");
        shell.transcript.until(MARK);
    }
    shell.say("./child -i >out 2>err")?;
    shell.transcript.until(PASTE_MARKS_OFF);
    shell.say("exit 0")?;
    shell.transcript.until(MARK);
    for file in ["out", "err"] {
        let bytes = std::fs::read(shell.directory.join(file))?;
        assert!(!bytes.contains(&0x1b), "{file}: {bytes:?}");
    }
    Ok(())
}

#[test]
fn terminal_context_tracks_foreground_commands() -> Result<(), Box<dyn std::error::Error>> {
    let directory = td_fs::TempDir::new("td-sh-context")?;
    let terminal = pty::Pty::open()?;
    terminal.resize(24, 200)?;
    let leader = pty::spawn(
        &pty::ChildCommand {
            program: env!("CARGO_BIN_EXE_td-sh").into(),
            arguments: vec![],
            leads_session: true,
        },
        &[
            ("HOME", directory.path().to_str().ok_or("home")?),
            ("HISTFILE", ""),
            ("TERM", "td-term"),
            ("SSH_TTY", "/dev/pts/7"),
            ("TD_MUX", "build"),
            ("TD_SANDBOX", "tools"),
        ],
        directory.path(),
        terminal.peer()?,
    )?;
    let _session = Session {
        leader,
        ended: false,
    };
    let (send, output) = sync_channel(32);
    let _reader = pty::spawn_reader(terminal.master().try_clone()?, send, |o| o, || {})?;
    let mut transcript = Transcript {
        output,
        pending: vec![],
    };
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")?;
    let context = format!("{} [ssh] [mux build] [sandbox tools]", host.trim_end());
    let uid = std::fs::read_to_string("/proc/self/status")?;
    let root = uid
        .lines()
        .find_map(|l| l.strip_prefix("Uid:")?.split_whitespace().nth(1))
        == Some("0");
    let end = if root { b"# " } else { b"$ " };
    let initial = String::from_utf8(transcript.through(end))?;
    assert!(
        initial.contains(&format!("\x1b]2;{context} · sh · ~\x07")),
        "{initial:?}"
    );
    let (_, prompt) = initial
        .split_once("\x1b]133;A\x07")
        .ok_or("unmarked prompt")?;
    for label in [host.trim_end(), "[ssh]", "[mux build]", "[sandbox tools]"] {
        assert!(prompt.contains(label), "{prompt:?}");
    }
    terminal
        .master()
        .write_all(b"TOKEN=secret /bin/echo private; cd /\r")?;
    let shown = String::from_utf8(transcript.through(end))?;
    let titles: Vec<_> = shown
        .split("\x1b]2;")
        .skip(1)
        .filter_map(|s| s.split_once('\x07').map(|v| v.0))
        .collect();
    assert!(
        titles.contains(&format!("{context} · echo · ~").as_str()),
        "{shown:?}"
    );
    assert!(titles
        .iter()
        .all(|t| !t.contains("secret") && !t.contains("private")));
    assert_eq!(
        titles.last().copied(),
        Some(format!("{context} · sh · /").as_str())
    );
    terminal
        .master()
        .write_all(b"unset SSH_TTY; PS1='custom-''prompt '\r")?;
    let custom = String::from_utf8(transcript.through(b"custom-prompt "))?;
    assert!(
        custom.contains(&format!(
            "\x1b]2;{} [mux build] [sandbox tools] · sh · /\x07",
            host.trim_end()
        )),
        "{custom:?}"
    );
    assert!(
        custom.ends_with("\x1b]133;A\x07custom-prompt "),
        "{custom:?}"
    );
    terminal.master().write_all(b"/bin/true & wait\r")?;
    let background = String::from_utf8(transcript.through(b"custom-prompt "))?;
    assert!(!background.contains(" · true · "), "{background:?}");
    assert!(background.contains(" · wait · "), "{background:?}");
    terminal.master().write_all(b"echo 'one\r")?;
    let continuation = String::from_utf8(transcript.through(b"> "))?;
    assert!(!continuation.contains("\x1b]133;A"), "{continuation:?}");
    Ok(())
}

/// `setup` runs in a shell that then becomes the interactive one.
fn interactive(setup: &str) -> Result<Fixture, Box<dyn std::error::Error>> {
    started(setup, "exec ./child")
}

/// `start` is the line that starts the interactive shell.
fn started(setup: &str, start: &str) -> Result<Fixture, Box<dyn std::error::Error>> {
    let directory = td_fs::TempDir::new("td-sh-job-control")?;
    let shell = Path::new(env!("CARGO_BIN_EXE_td-sh"));
    std::os::unix::fs::symlink(shell, directory.path().join("child"))?;
    let terminal = pty::Pty::open()?;
    let leader = pty::spawn(
        &pty::ChildCommand {
            program: shell.into(),
            arguments: vec!["-c".into(), format!("{setup}; {start}").into()],
            leads_session: true,
        },
        &[("PS1", "PROMPT "), ("HISTFILE", "")],
        directory.path(),
        terminal.peer()?,
    )?;
    let session = Session {
        leader,
        ended: false,
    };
    let (send, output) = sync_channel(32);
    let _reader = pty::spawn_reader(terminal.master().try_clone()?, send, |o| o, || {})?;
    let mut transcript = Transcript {
        output,
        pending: vec![],
    };
    transcript.until(b"PROMPT ");
    let shell = Fixture {
        transcript,
        terminal,
        session,
        directory,
    };
    // The shells around it have started it, and wait.
    shell.at_rest()?;
    Ok(shell)
}

/// Whatever becomes of a test, its programs end with it, also those that no hangup
/// ends or that are stopped, and those of a shell that has left.
#[test]
fn a_test_leaves_no_program_behind() -> Result<(), Box<dyn std::error::Error>> {
    let id = std::sync::Mutex::new(String::new());
    let run = |leaves: bool, fails: bool| -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = interactive(":")?;
        shell.fifo("hold")?;
        shell.shown("trap '' HUP TERM")?;
        shell.shown("./child -c 'read x < hold' &")?;
        shell.shown("./child -c 'kill -STOP $$' &")?;
        let deadline = Instant::now() + PATIENCE;
        // The kernel can show it stopped before the shell is told.
        while !shell.shown("jobs")?.contains("Stopped") {
            assert!(Instant::now() < deadline, "nothing has stopped");
        }
        // `exit` straight after `jobs` leaves.
        shell.shown(":")?;
        if leaves {
            shell.shown("exit")?;
            shell.leaves()?;
        }
        // Last, so that a failure which is not the one below leaves none.
        *id.lock().map_err(|_| "poisoned")? = shell.session.id();
        assert!(!fails, "as it is to");
        Ok(())
    };
    for (leaves, fails) in [(false, false), (false, true), (true, false), (true, true)] {
        let run = std::panic::AssertUnwindSafe(|| run(leaves, fails).map_err(|e| e.to_string()));
        let ran = std::panic::catch_unwind(run);
        assert_eq!(ran.is_err(), fails, "{ran:?}");
        ran.unwrap_or(Ok(()))?;
        let session = std::mem::take(&mut *id.lock().map_err(|_| "poisoned")?);
        assert!(!session.is_empty());
        assert_eq!(living(&session)?, []);
    }
    Ok(())
}

#[test]
fn terminal_suspend_and_resume() -> Result<(), Box<dyn std::error::Error>> {
    suspend_and_resume(":")
}

/// The ignores a shell inherits are not its jobs' to keep: a job that ignores
/// SIGTTIN reads EIO in the background instead of stopping.
#[test]
fn jobs_stop_under_inherited_ignores() -> Result<(), Box<dyn std::error::Error>> {
    suspend_and_resume("trap '' TSTP TTIN TTOU")
}

/// A command owns the terminal from its first instruction, so a key typed at
/// its first output reaches it. Each asks the kernel at once: field 5 of its
/// stat is its process group and field 8 the terminal's foreground group.
#[test]
fn a_command_starts_in_the_foreground() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    std::fs::write(
        shell.directory.path().join("ask"),
        "read -r stat < /proc/self/stat\nset -- $stat\n\
         if [ $5 = $8 ]; then echo fore''ground; else echo back''ground; fi\n",
    )?;
    // Neither an ENOEXEC retry nor an interpreter gives the terminal up.
    for (name, start) in [("plain", ""), ("interpreted", "#!./child\n")] {
        let path = shell.directory.path().join(name);
        std::fs::write(&path, format!("{start}. ./ask\n"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    // Nor does a program its user may execute but not read.
    executable(&shell, "guarded", b"#!./unreadable\n. ./ask\n", 0o755)?;
    let child = std::fs::read(shell.directory.path().join("child"))?;
    executable(&shell, "unreadable", &child, 0o111)?;
    let mut input = shell.terminal.master();
    // The descriptors a launch borrows are not the ones a command is given.
    for command in [
        "./child ask",
        "./plain",
        "./interpreted",
        "./unreadable ask",
        "./guarded",
        "./child ask 3<ask 4<&- 5<ask 9<ask",
        "./child ask 3<ask 4<ask 5<ask 6<ask 7<ask 8<ask 9<ask",
        "./child ask < /dev/null",
    ]
    .into_iter()
    .cycle()
    .take(108)
    {
        writeln!(input, "{command}; echo ran=$?")?;
        shell.transcript.until(b"foreground\r\n");
        shell.transcript.until(b"ran=0\r\n");
    }
    Ok(())
}

/// Ctrl-C at a command's first output ends the command and not the shell.
#[test]
fn an_interrupt_reaches_a_command_that_just_started() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let mut input = shell.terminal.master();
    for _ in 0..20 {
        input.write_all(b"./child -c 'echo REA''DY; read line; echo missed'\n")?;
        shell.transcript.until(b"READY\r\n");
        input.write_all(INTERRUPT)?;
        shell.transcript.until(b"PROMPT ");
        input.write_all(b"echo status=$?\n")?;
        shell.transcript.until(b"status=130\r\n");
    }
    Ok(())
}

const PASTE_MARKS_ON: &[u8] = b"\x1b[?2004h";
const PASTE_MARKS_OFF: &[u8] = b"\x1b[?2004l";

fn position(bytes: &[u8], wanted: &[u8]) -> Option<usize> {
    bytes.windows(wanted.len()).position(|at| at == wanted)
}

/// A command that reads the terminal gets what is typed at it and not the lines
/// pasted after it. The keys that end or stop one drop the lines that have not
/// run. The terminal marks pastes at the prompt and not while a command runs.
#[test]
fn a_pasted_command_does_not_read_the_next_line() -> Result<(), Box<dyn std::error::Error>> {
    for (key, status) in [(INTERRUPT, 130), (SUSPEND, 148)] {
        let mut shell = interactive(":")?;
        let mut input = shell.terminal.master();
        input.write_all(b"echo wa''rm\n")?;
        shell.transcript.until(b"warm\r\n");
        let prompt = shell.transcript.through(b"PROMPT ");
        assert!(position(&prompt, PASTE_MARKS_ON).is_some());
        let ask = "./child -c 'echo REA''DY; read line; echo got=$line'";
        write!(
            input,
            "\x1b[200~{ask}\necho sec''ond\n{ask}\necho dro''pped\n\x1b[201~"
        )?;
        let first = shell.transcript.through(b"READY\r\n");
        assert!(position(&first, PASTE_MARKS_OFF).is_some());
        input.write_all(b"typed\n")?;
        let mut rest = shell.transcript.through(b"got=typed\r\n");
        rest.extend(shell.transcript.through(b"second\r\n"));
        rest.extend(shell.transcript.through(b"READY\r\n"));
        // A line that was waiting needs no key, so nothing asks for the marks.
        for output in [&first, &rest] {
            assert_eq!(position(output, PASTE_MARKS_ON), None);
        }
        input.write_all(key)?;
        let after = shell.transcript.through(PASTE_MARKS_ON);
        assert_eq!(position(&after, b"dropped"), None);
        input.write_all(b"echo status=$?\n")?;
        shell
            .transcript
            .until(format!("status={status}\r\n").as_bytes());
    }
    Ok(())
}

/// What would end a script ends a paste: the lines after it were written to
/// follow it. A command that merely fails does not, whatever its status.
#[test]
fn a_paste_ends_where_a_script_would() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let mut input = shell.terminal.master();
    for (line, status) in [
        ("if true; the''n; then ) fi", 2),
        ("echo ${unset_name:?gone}", 2),
    ] {
        write!(input, "\x1b[200~{line}\necho dro''pped\n\x1b[201~")?;
        // The marks went on for the paste's own prompt, so past those.
        let after = shell.transcript.through(PASTE_MARKS_ON);
        assert_eq!(position(&after, b"dropped"), None);
        input.write_all(b"echo status=$?\n")?;
        shell
            .transcript
            .until(format!("status={status}\r\n").as_bytes());
        shell.transcript.until(b"PROMPT ");
    }
    input.write_all(b"\x1b[200~(exit 130)\necho sta''tus=$?\n\x1b[201~")?;
    shell.transcript.until(b"status=130\r\n");
    Ok(())
}

fn executable(shell: &Fixture, name: &str, body: &[u8], mode: u32) -> std::io::Result<()> {
    let path = shell.directory.path().join(name);
    std::fs::write(&path, body)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
}

/// An x86-64 ELF file of one program header, a PT_INTERP naming `interpreter`.
fn elf(interpreter: &str) -> Vec<u8> {
    let mut file = b"\x7fELF\x02\x01\x01".to_vec();
    file.resize(16, 0);
    for half in [2u16, 62, 1, 0] {
        file.extend(half.to_le_bytes());
    }
    // e_entry, e_phoff, e_shoff, then e_flags and the sizes and counts.
    for word in [0u64, 64, 0] {
        file.extend(word.to_le_bytes());
    }
    for half in [0u16, 0, 64, 56, 1, 0, 0, 0] {
        file.extend(half.to_le_bytes());
    }
    let size = interpreter.len() as u64 + 1;
    for word in [4u64 << 32 | 3, 120, 0, 0, size, size, 1] {
        file.extend(word.to_le_bytes());
    }
    file.extend(interpreter.as_bytes());
    file.push(0);
    file
}

/// What runs is what the shell would have started, and a refusal is told in
/// the shell's words, by the launcher for an ELF file and by the shell for
/// whatever the kernel may answer with `ENOEXEC`. A regression that opens the
/// FIFO blocks the shell, and the transcript's deadline ends the test.
#[test]
fn a_launched_command_is_the_one_asked_for() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let program = elf("/nonexistent/loader");
    let script = b"echo \"script $0 $# $2\"\nexit 5\n";
    for (name, body, mode) in [
        ("script", script.as_slice(), 0o755),
        ("nested", b"#!./script\necho \"nested $0\"\n", 0o755),
        ("bare", b"#!\necho \"bare $0\"\n", 0o755),
        ("orphan", b"#!/nonexistent/interpreter\n", 0o755),
        ("binary", b"\x7fELF\0\n", 0o755),
        ("program", &program, 0o755),
        ("truncated", program.get(..64).ok_or("short")?, 0o755),
        ("unreadable", b": > ran\n", 0o111),
    ] {
        executable(&shell, name, body, mode)?;
    }
    let made = std::process::Command::new("mkfifo")
        .args(["-m", "755"])
        .arg(shell.directory.path().join("fifo"))
        .status()?;
    assert!(made.success());
    let mut input = shell.terminal.master();
    for (command, shown, status) in [
        ("./script 'a b' 'c  d'", "script ./script 2 c  d\r\n", 5),
        ("PATH=. script x y", "script ./script 2 y\r\n", 5),
        ("./nested", "nested ./nested\r\n", 0),
        ("./bare", "bare ./bare\r\n", 0),
        ("./orphan", "./child: ./orphan: not found\r\n", 127),
        ("./binary", "./child: ./binary: Exec format error\r\n", 126),
        ("./program", "./child: ./program: not found\r\n", 127),
        (
            "./truncated",
            "./child: ./truncated: Exec format error\r\n",
            126,
        ),
        ("./fifo", "./child: ./fifo: Permission denied\r\n", 126),
        // Exactly the descriptors asked for and the child's own on its working
        // directory, 3: neither gate nor listing.
        (
            "./child -c 'echo /proc/self/fd/*'",
            "/proc/self/fd/0 /proc/self/fd/1 /proc/self/fd/2 /proc/self/fd/3\r\n",
            0,
        ),
        (
            "./child -c 'echo /proc/self/fd/*' 7<orphan 3<&-",
            "/proc/self/fd/0 /proc/self/fd/1 /proc/self/fd/2 /proc/self/fd/3 /proc/self/fd/7\r\n",
            0,
        ),
        (
            "./child -c 'read a <&7; echo got=$a' 7<orphan",
            "got=#!/nonexistent/interpreter\r\n",
            0,
        ),
        (
            "H=hidden; X='a  b' PATH=. child -c 'echo \"[$0][$X][$H]\"'",
            "[child][a  b][]\r\n",
            0,
        ),
        (
            "./child -c 'echo \"[$0][$1][$2][$#]\"' n 'a  b' ''",
            "[n][a  b][][2]\r\n",
            0,
        ),
    ] {
        writeln!(input, "{command}; echo status=$?")?;
        shell.transcript.until(shown.as_bytes());
        shell
            .transcript
            .until(format!("status={status}\r\n").as_bytes());
    }
    // A script its user may not read is refused in some shell's words, and
    // none of it runs. Root reads it whatever its mode.
    let path = shell.directory.path();
    let readable = std::fs::File::open(path.join("unreadable")).is_ok();
    input.write_all(b"./unreadable && echo status=ra''n || echo status=refu''sed\n")?;
    let end = if readable { "ran" } else { "refused" };
    shell
        .transcript
        .until(format!("status={end}\r\n").as_bytes());
    assert_eq!(path.join("ran").exists(), readable);
    Ok(())
}

/// A directory that no path leads to is still where a job starts, whatever
/// descriptors it is given: one below a directory nobody may enter, which
/// holds a program, and one that was removed. Root enters the first by its
/// path.
#[test]
fn a_job_starts_in_a_directory_out_of_reach() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let shut = shell.directory.path().join("shut");
    std::fs::create_dir_all(shut.join("inside"))?;
    executable(
        &shell,
        "shut/inside/tool",
        b"#!/bin/sh\necho \"in $0 $#\"\n",
        0o755,
    )?;
    shell.say("mkdir gone; at=$PWD; cd shut/inside; chmod 0 ../../shut; echo sh''ut=$?")?;
    shell.transcript.until(b"shut=0\r\n");
    let numbered = "3< \"$at\" 4< \"$at\" 5< \"$at\" 6< \"$at\"";
    for given in ["", numbered] {
        for (command, shown) in [
            (format!("./tool a {given}"), "in ./tool 1\r\n"),
            (format!("./tool {given} | cat"), "in ./tool 0\r\n"),
            (format!("./tool {given} & wait $!"), "in ./tool 0\r\n"),
        ] {
            writeln!(shell.terminal.master(), "{command}; echo status=$?")?;
            shell.transcript.until(shown.as_bytes());
            shell.transcript.until(b"status=0\r\n");
        }
    }
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755))?;
    shell.say("cd \"$at/gone\"; rmdir \"$at/gone\"; echo go''ne=$?")?;
    shell.transcript.until(b"gone=0\r\n");
    for given in ["", numbered] {
        for after in ["", "| cat", "& wait $!"] {
            writeln!(
                shell.terminal.master(),
                "readlink /proc/self/cwd {given} {after}; echo status=$?"
            )?;
            shell.transcript.until(b"/gone (deleted)\r\n");
            shell.transcript.until(b"status=0\r\n");
        }
    }
    Ok(())
}

/// A job starts with the stop signals at default, though the shell was started
/// with them ignored, except those `trap ''` has it ignore. The first setup
/// leaves the shell whatever this test inherited. The bits of the ignore
/// mask are the signal's number less one: 19 to 21.
#[test]
fn a_trap_makes_a_job_ignore_a_stop() -> Result<(), Box<dyn std::error::Error>> {
    for setup in [":", "trap '' TSTP TTIN TTOU"] {
        let mut shell = interactive(setup)?;
        std::fs::write(
            shell.directory.path().join("mask"),
            "while read -r name mask; do\n\
             [ \"$name\" = SigIgn: ] && echo stops=$(((0x$mask >> 19) & 7))\n\
             done < /proc/self/status\n",
        )?;
        let mut input = shell.terminal.master();
        for (trap, stops) in [
            (":", 0),
            ("trap '' TSTP", 1),
            ("trap - TSTP; trap '' TTIN", 2),
            ("trap - TTIN; trap '' TTOU", 4),
            ("trap '' TSTP TTIN", 7),
            ("trap - TSTP TTIN TTOU", 0),
        ] {
            writeln!(input, "{trap}; ./child mask")?;
            shell
                .transcript
                .until(format!("stops={stops}\r\n").as_bytes());
        }
    }
    Ok(())
}

/// A launcher is a job like any other before its exec. One started by hand,
/// behind a gate the test holds, stays there long enough to be stopped,
/// killed, or let go of unopened. It has adopted its gate and nothing else by
/// then: a descriptor of the command's is not close-on-exec, as it would be had
/// the launcher found the gate by listing what it holds.
#[test]
fn a_launcher_can_be_stopped_or_killed_before_its_exec() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let gate = shell.directory.path().join("gate");
    assert!(std::process::Command::new("mkfifo")
        .arg(&gate)
        .status()?
        .success());
    let mut input = shell.terminal.master();
    for end in ["stop", "kill", "close"] {
        let mut go = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&gate)?;
        executable(
            &shell,
            "start",
            b"echo $$ > pid\nexec 3<gate 4<start\nexec -a td-sh-launcher ./child \\\n\
              3 report ./child child -c 'echo RAN; exit 7'\n",
            0o644,
        )?;
        let pid = shell.directory.path().join("pid");
        let _ = std::fs::remove_file(&pid);
        input.write_all(b"./child start; echo status=$?\n")?;
        let deadline = Instant::now() + PATIENCE;
        let launcher = loop {
            let id = std::fs::read_to_string(&pid).unwrap_or_default();
            let proc = Path::new("/proc").join(id.trim());
            let line = std::fs::read(proc.join("cmdline")).unwrap_or_default();
            // Blocked in read(2), number 0, on the gate.
            let call = std::fs::read(proc.join("syscall")).unwrap_or_default();
            if line.starts_with(b"td-sh-launcher\0") && call.starts_with(b"0 0x3 ") {
                break proc;
            }
            assert!(
                Instant::now() < deadline,
                "no launcher waiting: {:?}",
                String::from_utf8_lossy(&call)
            );
            std::thread::yield_now();
        };
        let info = std::fs::read_to_string(launcher.join("fdinfo/4"))?;
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .ok_or("no flags")?;
        const CLOEXEC: u32 = 0o2000000;
        assert_eq!(u32::from_str_radix(flags.trim(), 8)? & CLOEXEC, 0, "{info}");
        match end {
            "stop" => {
                input.write_all(SUSPEND)?;
                shell.transcript.until(b"PROMPT ");
                go.write_all(b"\n")?;
                input.write_all(b"fg; echo status=$?\n")?;
                shell.transcript.until(b"RAN\r\n");
                shell.transcript.until(b"status=7\r\n");
            }
            "kill" => {
                input.write_all(INTERRUPT)?;
                shell.transcript.until(b"PROMPT ");
                input.write_all(b"echo status=$?\n")?;
                shell.transcript.until(b"status=130\r\n");
            }
            _ => {
                drop(go);
                shell.transcript.until(b"status=126\r\n");
            }
        }
    }
    // Operands no shell would pass are named, not met with silence.
    input.write_all(b"./child -c 'exec -a td-sh-launcher ./child x'; echo status=$?\n")?;
    shell
        .transcript
        .until(b"td-sh-launcher: bad launcher operands\r\n");
    shell.transcript.until(b"status=2\r\n");
    Ok(())
}

fn suspend_and_resume(setup: &str) -> Result<(), Box<dyn std::error::Error>> {
    let Fixture {
        mut transcript,
        terminal,
        directory,
        session: _session,
    } = interactive(setup)?;
    let mut input = terminal.master();
    input.write_all(b"./child -c 'echo REA''DY; read line; echo got=$line; exit 7'\n")?;
    transcript.until(b"READY\r\n");
    input.write_all(SUSPEND)?;
    transcript.until(b"PROMPT ");
    input.write_all(b"jobs\n")?;
    transcript.until(b"Stopped");
    input.write_all(b"bg %1 && echo back''grounded\n")?;
    transcript.until(b"backgrounded\r\n");
    input.write_all(b"fg %1; echo status=$?\nhello\n")?;
    transcript.until(b"got=hello\r\n");
    transcript.until(b"status=7\r\n");
    // A resumed background job can keep working while the prompt accepts input.
    std::fs::write(directory.path().join("alive"), b"")?;
    input.write_all(b"./child -c 'echo WOR''KING; while [ -f alive ] && [ ! -f proceed ]; do :; done; exit 12'\n")?;
    transcript.until(b"WORKING\r\n");
    input.write_all(SUSPEND)?;
    transcript.until(b"PROMPT ");
    input.write_all(b"bg && : > proceed; wait $!; echo waited=$?\n")?;
    transcript.until(b"waited=12\r\n");
    // Suspending an explicitly selected older job makes it current again.
    for (command, ready) in [
        (
            "./child -c 'echo FI''RST; read a; echo reading=$a; read b; echo first=$b'\n",
            b"FIRST\r\n".as_slice(),
        ),
        (
            "./child -c 'echo SEC''OND; read b; echo second=$b'\n",
            b"SECOND\r\n".as_slice(),
        ),
    ] {
        input.write_all(command.as_bytes())?;
        transcript.until(ready);
        input.write_all(SUSPEND)?;
        transcript.until(b"PROMPT ");
    }
    input.write_all(b"fg %1\nagain\n")?;
    transcript.until(b"reading=again\r\n");
    input.write_all(SUSPEND)?;
    transcript.until(b"PROMPT ");
    input.write_all(b"fg\none\n")?;
    transcript.until(b"first=one\r\n");
    input.write_all(b"fg\ntwo\n")?;
    transcript.until(b"second=two\r\n");
    // Back-to-back bg commands each resume a different stopped job.
    for end in ["finish-one", "finish-two"] {
        let after = if end == "finish-one" {
            "read value; echo value=$value"
        } else {
            ":"
        };
        writeln!(input, "./child -c 'echo PARK''ED; while [ -f alive ] && [ ! -f {end} ]; do :; done; echo done-{end}; {after}'")?;
        transcript.until(b"PARKED\r\n");
        input.write_all(SUSPEND)?;
        transcript.until(b"PROMPT ");
    }
    input.write_all(
        b"bg; first=$!; bg %+; second=$!; [ $first != $second ] && echo bo''th; : > finish-two\n",
    )?;
    transcript.until(b"both\r\n");
    transcript.until(b"done-finish-two\r\n");
    // Wait for the shell to collect the exit after the child's final write, and
    // tell of it. The older job is then the current one.
    let deadline = Instant::now() + PATIENCE;
    loop {
        input.write_all(b":\n")?;
        let shown = transcript.through(PASTE_MARKS_ON);
        if position(&shown, b"Done").is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "the second job did not finish");
    }
    input.write_all(b"fg; echo foreground=$?\n")?;
    std::fs::write(directory.path().join("finish-one"), b"")?;
    transcript.until(b"done-finish-one\r\n");
    input.write_all(b"resumed\n")?;
    transcript.until(b"value=resumed\r\n");
    transcript.until(b"foreground=0\r\n");
    Ok(())
}

/// Shells to interrupt: one that leads the terminal's foreground group, so that
/// each command it starts is a job of its own, and one that shares its group.
const SHELLS: &[&str] = &["exec ./child", "./child; :"];

impl Fixture {
    fn say(&mut self, line: &str) -> std::io::Result<()> {
        writeln!(self.terminal.master(), "{line}")
    }

    /// Interrupt `line` once it has said READY, and check that the rest of it is
    /// dropped and the prompt comes back on a line of its own.
    fn interrupted(&mut self, line: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.say(&format!("{line}; echo mis''sed"))?;
        self.transcript.until(b"READY\r\n");
        self.terminal.master().write_all(INTERRUPT)?;
        let shown = self.transcript.through(b"PROMPT ");
        assert_eq!(position(&shown, b"missed"), None, "{line}");
        let end = shown.len().saturating_sub(b"PROMPT ".len());
        let before = shown.get(..end).unwrap_or_default();
        assert!(
            position(before, b"\r\n").is_some(),
            "{line}: {:?}",
            String::from_utf8_lossy(&shown)
        );
        self.say("echo status=$?")?;
        self.transcript.until(b"status=130\r\n");
        self.transcript.until(b"PROMPT ");
        Ok(())
    }

    /// Wait until every thread on the terminal sleeps or is stopped, so that no
    /// shell is still busy with the start of the one now prompting.
    fn at_rest(&self) -> std::io::Result<()> {
        let session = self.session.id();
        let mut quiet = 0;
        let deadline = Instant::now() + PATIENCE;
        while quiet < 3 {
            assert!(Instant::now() < deadline, "the shells do not come to rest");
            let mut threads = Vec::new();
            for process in std::fs::read_dir("/proc")? {
                let process = process?;
                let Ok(tasks) = std::fs::read_dir(process.path().join("task")) else {
                    continue;
                };
                let pid = process.file_name().to_string_lossy().into_owned();
                for thread in tasks.flatten() {
                    let stat = std::fs::read_to_string(thread.path().join("stat"));
                    threads.push((pid.clone(), stat.unwrap_or_default()));
                }
            }
            quiet = if rests(&session, &threads) {
                quiet + 1
            } else {
                0
            };
        }
        Ok(())
    }

    fn fifo(&self, name: &str) -> std::io::Result<std::path::PathBuf> {
        let path = self.directory.path().join(name);
        let made = std::process::Command::new("mkfifo").arg(&path).status()?;
        assert!(made.success());
        Ok(path)
    }
}

/// Ctrl-C ends whatever a prompt is running and never the shell, whether the
/// shell was waiting for a child or doing the work itself.
#[test]
fn an_interrupt_returns_to_the_prompt() -> Result<(), Box<dyn std::error::Error>> {
    for start in SHELLS {
        let mut shell = started(":", start)?;
        for name in ["hold", "pair", "full"] {
            shell.fifo(name)?;
        }
        let spin = "echo REA''DY; while :; do :; done";
        for name in ["spin", "sourced"] {
            std::fs::write(shell.directory.path().join(name), format!("{spin}\n"))?;
        }
        for line in [
            // Children, in a pipeline, in a list, in a substitution.
            "./child -c 'echo; read a' | ./child -c 'read b; echo REA\"\"DY; read b'",
            "./child -c 'echo REA\"\"DY >&2; read a' | { read b; read c; }",
            "( ./child -c 'echo REA\"\"DY; read a' )",
            "x=$(./child -c 'echo REA\"\"DY >&2; read a')",
            "./child spin",
            // The shell's own work.
            spin,
            "{ echo REA''DY >&2; while :; do :; done; } | ./child -c 'read a'",
            "f() { local PATH=/none; echo REA''DY; while :; do :; done; }; f",
            "( echo REA''DY; while :; do :; done )",
            "x=$(echo REA''DY >&2; while :; do :; done)",
            "eval \"echo REA''DY; while :; do :; done\"",
            ". ./sourced",
            // Builtins and redirections that wait.
            "echo REA''DY; read a",
            "echo REA''DY; read -t 1000 a",
            "echo REA''DY | { read a; echo $a; read a < hold; }",
            "echo REA''DY; : < hold",
            "echo REA''DY; . ./hold",
            "exec 9<> pair; echo REA''DY; read a <&9",
            // 128 KiB, which a pipe does not hold.
            "exec 8<> full; s=01234567; while [ ${#s} -lt 131072 ]; do s=$s$s; done; \
             echo REA''DY; echo $s >&8",
            "trap 'echo caught' INT; echo REA''DY; while :; do :; done",
            "trap - INT; echo REA''DY; while :; do :; done",
        ] {
            shell.interrupted(line)?;
        }
    }
    Ok(())
}

/// `trap '' INT` has the shell go on, and Ctrl-\ never stops its own work.
#[test]
fn an_ignored_interrupt_is_ignored() -> Result<(), Box<dyn std::error::Error>> {
    for start in SHELLS {
        let mut shell = started(":", start)?;
        for (trap, key, echo) in [
            ("trap '' INT", INTERRUPT, b"^C".as_slice()),
            ("trap - INT", QUIT, b"^\\"),
        ] {
            shell.say(&format!(
                "{trap}; echo REA''DY; while [ ! -f go ]; do :; done; echo surv''ived"
            ))?;
            shell.transcript.until(b"READY\r\n");
            shell.terminal.master().write_all(key)?;
            // The driver echoes the key after it has sent the signal.
            shell.transcript.until(echo);
            let go = shell.directory.path().join("go");
            std::fs::write(&go, b"")?;
            shell.transcript.until(b"survived\r\n");
            shell.transcript.until(b"PROMPT ");
            std::fs::remove_file(&go)?;
        }
    }
    Ok(())
}

/// An interrupt that ended a subshell while the shell ignored it is not left for
/// the shell to answer once it listens again.
#[test]
fn an_ignored_interrupt_is_not_answered_later() -> Result<(), Box<dyn std::error::Error>> {
    for start in SHELLS {
        let mut shell = started(":", start)?;
        for later in ["trap - INT", "trap : INT", "( trap - INT; : )"] {
            shell.say(&format!(
                "trap '' INT; ( trap - INT; echo REA''DY; while :; do :; done ); {later}; \
                 echo af''ter=$?; trap - INT"
            ))?;
            shell.transcript.until(b"READY\r\n");
            shell.terminal.master().write_all(INTERRUPT)?;
            shell.transcript.until(b"after=0\r\n");
            shell.transcript.until(b"PROMPT ");
        }
    }
    Ok(())
}

/// A stage's own trap decides whether it outlives an interrupt that ended its
/// child, and not that of the shell around it.
#[test]
fn a_stage_answers_an_interrupt_by_its_own_trap() -> Result<(), Box<dyn std::error::Error>> {
    for start in SHELLS {
        let mut shell = started(":", start)?;
        shell.say(
            ": | { trap '' INT; ( trap - INT; echo REA''DY; while :; do :; done ); echo aft''er=$?; }",
        )?;
        shell.transcript.until(b"READY\r\n");
        shell.terminal.master().write_all(INTERRUPT)?;
        shell.transcript.until(b"after=130\r\n");
        shell.transcript.until(b"PROMPT ");
        shell.say(
            "trap '' INT; : | { trap - INT; ./child -c 'echo REA''DY; while :; do :; done'; \
             echo mis''sed; }; echo aft''er=$?; trap - INT",
        )?;
        shell.transcript.until(b"READY\r\n");
        shell.terminal.master().write_all(INTERRUPT)?;
        let shown = shell.transcript.through(b"after=");
        assert_eq!(position(&shown, b"missed"), None, "{start}");
        shell.transcript.until(b"130\r\n");
        shell.transcript.until(b"PROMPT ");
    }
    Ok(())
}

/// A subshell that ignored interrupts when it opened a process substitution does
/// not wait for its body once an interrupt has ended the subshell.
#[test]
fn an_interrupt_ends_the_wait_for_a_substitution() -> Result<(), Box<dyn std::error::Error>> {
    for start in SHELLS {
        let mut shell = started(":", start)?;
        shell.fifo("hold")?;
        shell.interrupted(
            "( trap '' INT; exec 3> >(read a < hold); trap - INT; \
             echo REA''DY; while :; do :; done )",
        )?;
        std::fs::write(shell.directory.path().join("hold"), b"on\n")?;
    }
    Ok(())
}

/// The interrupt is the innermost interactive shell's. The one outside it goes
/// on with the list that started it, as it does after any command that answered
/// an interrupt itself.
#[test]
fn a_nested_shell_answers_its_own_interrupts() -> Result<(), Box<dyn std::error::Error>> {
    for start in SHELLS {
        let mut shell = started(":", start)?;
        for outer in ["./child", "( ./child )", "./child -c './child; exit $?'"] {
            // Only the inner shell shows this, so nothing is typed ahead of it:
            // an interrupt that finds the outer one still starting it is not
            // known to have reached both.
            shell.say(&format!(
                "PS1='IN''NER PROMPT '; export PS1; {outer}; echo aft''er=$?; PS1='PROMPT '"
            ))?;
            shell.transcript.until(b"INNER PROMPT ");
            shell.say("inner=1; echo se''t")?;
            shell.transcript.until(b"set\r\n");
            shell.transcript.until(b"INNER PROMPT ");
            shell.at_rest()?;
            shell.interrupted("echo REA''DY; while :; do :; done")?;
            shell.say("exit $((inner + 2))")?;
            shell.transcript.until(b"after=3\r\n");
            shell.transcript.until(b"PROMPT ");
        }
    }
    Ok(())
}

/// The first thread of a shell waits for the one that runs it, and leaves every
/// signal that a shell counts to that one. With the first thread free to take the
/// keys, the interrupt a nested shell has answered could be counted only after that
/// shell had ended, and the action of a trap could run a command late.
#[test]
fn the_shells_own_thread_takes_the_signals() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    std::fs::write(
        shell.directory.path().join("masks"),
        "for at in /proc/$1/task/*; do\nwhile read -r name mask; do\n\
         [ \"$name\" = SigBlk: ] && echo \"thread ${at##*/} $mask.\"\n\
         done < $at/status\ndone\n",
    )?;
    let shown = shell.shown("echo \"first $$.\"; ./child masks $$")?;
    let first = shown.rsplit("first ").next().unwrap_or_default();
    let first = first.split('.').next().unwrap_or_default();
    let mut own = None;
    let mut others = Vec::new();
    for (thread, mask) in shown.lines().filter_map(|line| {
        line.strip_prefix("thread ")?
            .strip_suffix('.')?
            .split_once(' ')
    }) {
        let mask = u64::from_str_radix(mask, 16)?;
        if thread == first {
            own = Some(mask);
        } else {
            others.push(mask);
        }
    }
    let own = own.ok_or_else(|| format!("no first thread in {shown:?}"))?;
    // All but 4, 5, 7, 8, 9, 11, 17, 19, 21, 22 and 31 to 33, beside whatever the
    // test was started with.
    let counted = 0xffff_fffe_3fca_fa27;
    assert_eq!(own & counted, counted, "{shown:?}");
    assert_eq!(others, [own & !counted], "{shown:?}");
    Ok(())
}

/// A background job, and what it runs, are not the foreground's to interrupt.
#[test]
fn a_background_job_outlives_an_interrupt() -> Result<(), Box<dyn std::error::Error>> {
    for start in SHELLS {
        let mut shell = started(":", start)?;
        for name in ["hold", "gate"] {
            shell.fifo(name)?;
        }
        // Reading a fifo says that the job is there, and then that it still is.
        shell.say("{ ./child -c 'read a < hold; read b < gate; exit $b'; exit $?; } &")?;
        shell.transcript.until(b"PROMPT ");
        std::fs::write(shell.directory.path().join("hold"), b"on\n")?;
        // A key is lost while the job's thread starts something, and the child
        // can be ahead of that thread. The shell catches both keys again after.
        shell.say(
            "until while read k v; do [ $k = SigCgt: ] && break; done < /proc/$$/status; \
             case $v in *[67ef]) ;; *) false;; esac; do :; done; echo list''ening",
        )?;
        shell.transcript.until(b"listening\r\n");
        shell.transcript.until(b"PROMPT ");
        shell.interrupted("echo REA''DY; wait")?;
        shell.interrupted("echo REA''DY; wait $!")?;
        shell.interrupted("echo REA''DY; while :; do :; done")?;
        shell.say("echo REA''DY; wait $!; echo waited=$?")?;
        shell.transcript.until(b"READY\r\n");
        std::fs::write(shell.directory.path().join("gate"), b"7\n")?;
        shell.transcript.until(b"waited=7\r\n");
    }
    Ok(())
}

/// Ctrl-C in a login profile drops the rest of the profile, not the session.
#[test]
fn an_interrupted_profile_leaves_a_session() -> Result<(), Box<dyn std::error::Error>> {
    for start in SHELLS {
        let mut shell = started(":", start)?;
        std::fs::write(
            shell.directory.path().join(".profile"),
            "PS1='LOGIN '\necho REA''DY\nwhile :; do :; done\necho mis''sed\n",
        )?;
        shell.say("HOME=$PWD ./child -l")?;
        shell.transcript.until(b"READY\r\n");
        shell.terminal.master().write_all(INTERRUPT)?;
        let shown = shell.transcript.through(b"LOGIN ");
        assert_eq!(position(&shown, b"missed"), None);
        shell.say("echo status=$?")?;
        shell.transcript.until(b"status=130\r\n");
    }
    // One that says nothing is read until it does.
    let mut shell = started(":", "exec ./child")?;
    let profile = shell.fifo(".profile")?;
    shell.say("HOME=$PWD exec ./child -l")?;
    let writer = std::fs::OpenOptions::new().write(true).open(profile)?;
    // The machine's own profile has the last word on how the prompt looks.
    shell.transcript.until(PASTE_MARKS_OFF);
    shell.terminal.master().write_all(INTERRUPT)?;
    shell.transcript.until(PASTE_MARKS_ON);
    drop(writer);
    shell.say("echo status=$?")?;
    shell.transcript.until(b"status=130\r\n");
    Ok(())
}

/// A shell on its way out is no longer at a prompt, so Ctrl-C ends the wait for
/// a job it would otherwise outlive.
#[test]
fn an_interrupt_ends_a_shell_that_is_leaving() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::process::ExitStatusExt;
    for setup in [":", "trap 'echo caught' INT"] {
        let mut shell = interactive(":")?;
        shell.fifo("hold")?;
        shell.say(&format!(
            "{setup}; trap 'echo BY''E' EXIT; {{ : < hold; }} & exit"
        ))?;
        shell.transcript.until(b"BYE\r\n");
        shell.terminal.master().write_all(INTERRUPT)?;
        shell.session.leaves()?;
        assert_eq!(shell.session.end()?.signal(), Some(2), "{setup}");
    }
    // One whose profile leaves never was at a prompt.
    let mut shell = started(":", "exec ./child")?;
    shell.fifo("hold")?;
    std::fs::write(
        shell.directory.path().join(".profile"),
        "trap 'echo BY''E' EXIT\n{ : < hold; } &\nexit\n",
    )?;
    shell.say("HOME=$PWD exec ./child -l")?;
    shell.transcript.until(b"BYE\r\n");
    shell.terminal.master().write_all(INTERRUPT)?;
    shell.session.leaves()?;
    assert_eq!(shell.session.end()?.signal(), Some(2));
    Ok(())
}

impl Fixture {
    /// Type `line` and wait until it has said READY.
    fn ready(&mut self, line: &str) -> std::io::Result<()> {
        self.say(line)?;
        self.transcript.until(b"READY\r\n");
        Ok(())
    }

    /// Type `key`, and return what is shown up to the next prompt.
    fn key(&mut self, key: &[u8]) -> std::io::Result<String> {
        self.terminal.master().write_all(key)?;
        Ok(self.prompt())
    }

    /// Type `line`, and return what is shown up to the next prompt.
    fn shown(&mut self, line: &str) -> std::io::Result<String> {
        self.key(format!("{line}\n").as_bytes())
    }

    /// What is shown up to the next prompt, without the line typed at the last:
    /// the editor turns the paste marks on for each prompt and off at its end,
    /// and draws the prompt again for each key.
    fn prompt(&mut self) -> String {
        let shown = self.transcript.through(PASTE_MARKS_ON);
        let from = position(&shown, PASTE_MARKS_OFF).map_or(0, |at| at + PASTE_MARKS_OFF.len());
        let end = shown.len() - PASTE_MARKS_ON.len();
        String::from_utf8_lossy(&shown[from..end]).into_owned()
    }

    /// `fg`, and wait until the job, which is `line`, has read what is typed.
    fn brought_forward(&mut self, line: &str) -> std::io::Result<()> {
        self.say("fg")?;
        self.transcript.until(format!("{line}\r\n").as_bytes());
        self.say("typed")?;
        self.transcript.until(b"got=typed\r\n");
        Ok(())
    }

    /// Prompt until what the shell says of its jobs, `shown` so far, holds `news`.
    fn told(&mut self, mut shown: String, news: &str) -> std::io::Result<()> {
        let deadline = Instant::now() + PATIENCE;
        while !shown.contains(news) {
            assert!(Instant::now() < deadline, "no {news:?} in {shown:?}");
            shown.push_str(self.shown(":")?.trim_start());
        }
        Ok(())
    }
}

/// The fifo at `path`, where something reads it.
fn reader(path: &Path) -> Option<std::fs::File> {
    const O_NONBLOCK: i32 = 0o4000;
    let mut fifo = std::fs::OpenOptions::new();
    fifo.write(true).custom_flags(O_NONBLOCK).open(path).ok()
}

/// The fifo at `path`, once something reads it.
fn opened(path: &Path) -> std::io::Result<std::fs::File> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(fifo) = reader(path) {
            return Ok(fifo);
        }
        assert!(Instant::now() < deadline, "nothing reads {path:?}");
        std::thread::yield_now();
    }
}

/// Write a line to it.
fn let_on(path: &Path) -> std::io::Result<()> {
    opened(path)?.write_all(b"on\n")
}

/// The processes of the group `id`, by the state the kernel gives each.
fn states(id: &str) -> std::io::Result<String> {
    let mut states = String::new();
    for entry in std::fs::read_dir("/proc")? {
        let stat = std::fs::read_to_string(entry?.path().join("stat")).unwrap_or_default();
        // After the name: the state, the parent and the group.
        let mut fields = stat.rsplit(") ").next().unwrap_or_default().split(' ');
        let state = fields.next().unwrap_or_default();
        if fields.nth(1) == Some(id) {
            states.push_str(state);
        }
    }
    Ok(states)
}

/// A stop, a resumption and an end each say which job it is and what it runs,
/// and a job that has been told of as over is a job no more.
#[test]
fn a_job_is_told_of_by_number_and_command() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let wait = |name: &str| format!("./child -c 'echo REA\"\"DY; read a; exit 3' {name}");
    let (one, two) = (wait("one"), wait("two"));
    for (number, line) in [(1, &one), (2, &two)] {
        shell.ready(line)?;
        let shown = shell.key(SUSPEND)?;
        let notice = format!("\r\n[{number}]+  Stopped                 {line}\r\n");
        assert!(shown.contains(&notice), "{shown:?}");
        assert!(shell.shown("echo status=$?")?.contains("status=148\r\n"));
    }
    let shown = shell.shown("jobs")?;
    for (mark, line) in [("[1]-", &one), ("[2]+", &two)] {
        let listed = format!("{mark}  Stopped                 {line}\r\n");
        assert!(shown.contains(&listed), "{shown:?}");
    }
    for (command, lines) in [
        ("jobs -s", 2),
        ("jobs -r", 0),
        ("jobs %1", 1),
        ("jobs -l %+ %-", 2),
        ("jobs '%?two'", 1),
    ] {
        let shown = shell.shown(command)?;
        assert_eq!(
            shown.matches("Stopped").count(),
            lines,
            "{command}: {shown:?}"
        );
    }
    // `fg` names what it brings forward.
    shell.say("fg '%?one'")?;
    shell.transcript.until(format!("{one}\r\n").as_bytes());
    shell.say("")?;
    shell.prompt();
    assert!(shell.shown("echo status=$?")?.contains("status=3\r\n"));
    let shown = shell.shown("fg %1")?;
    assert!(shown.contains("fg: %1: no such job\r\n"), "{shown:?}");
    // And `bg` what it lets go on, which stops when it reads the terminal.
    let shown = shell.shown("bg %2")?;
    assert!(shown.contains(&format!("[2]+ {two} &\r\n")), "{shown:?}");
    shell.told(shown, &format!("[2]+  Stopped                 {two}\r\n"))?;
    shell.say("fg")?;
    shell.transcript.until(format!("{two}\r\n").as_bytes());
    shell.say("")?;
    shell.prompt();

    let shown = shell.shown("./child -c 'exit 3' &")?;
    assert!(shown.contains("[1] "), "{shown:?}");
    shell.told(
        shown,
        "[1]+  Exit 3                  ./child -c 'exit 3'\r\n",
    )?;
    assert_eq!(shell.shown("jobs")?.trim(), "");

    // A word of a function's command that ends in a space is all on its line.
    shell.shown("f() { ./child -c 'echo REA\"\"DY; read a' 'x '; }")?;
    shell.ready("f")?;
    let shown = shell.key(SUSPEND)?;
    assert!(shown.contains("; read a x\r\n"), "{shown:?}");
    let shown = shell.shown("kill %1")?;
    shell.told(shown, "Terminated")?;
    Ok(())
}

/// Ctrl-Z stops all of a pipeline, a subshell and a list brought forward, `bg`
/// and `fg` have all of it go on, and Ctrl-C ends it.
#[test]
fn a_job_of_several_parts_stops_and_goes_on_whole() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    // The first part is ready once the second has started.
    let first = "./child -c 'echo; while read a; do echo $a; [ $a != end ] || exit; done'";
    let last = "read b; echo READY; while read b; do echo got=$b; [ $b != end ] || exit 6; done";
    for (line, programs) in [
        (format!("{first} | ./child -c '{last}'"), 2),
        (format!("{first} | {{ {last}; }}"), 1),
        (format!("( {first} | {{ {last}; }} )"), 1),
        (format!("( {first} | ./child -c '{last}'; exit 6 )"), 2),
    ] {
        shell.ready(&line)?;
        let shown = shell.key(SUSPEND)?;
        let notice = format!("[1]+  Stopped                 {line}\r\n");
        assert!(shown.contains(&notice), "{shown:?}");
        let shown = shell.shown("echo status=$?")?;
        assert!(shown.contains("status=148\r\n"), "{line}: {shown:?}");
        let shown = shell.shown("echo group=$(jobs -p)")?;
        let id = shown
            .rsplit("group=")
            .next()
            .and_then(|rest| rest.split("\r\n").next())
            .ok_or("no group")?;
        // The one that is not stopped is the job's holder.
        let states = states(id)?;
        assert_eq!(states.matches('T').count(), programs, "{line}: {states}");
        assert_eq!(states.len(), programs + 1, "{line}: {states}");
        // Twice, so that a second stop is one too.
        shell.brought_forward(&line)?;
        assert!(shell.key(SUSPEND)?.contains(&notice));
        shell.brought_forward(&line)?;
        shell.say("end")?;
        shell.prompt();
        let shown = shell.shown("echo status=$?")?;
        assert!(shown.contains("status=6\r\n"), "{line}: {shown:?}");

        // Stopped, and then interrupted.
        shell.ready(&line)?;
        shell.key(SUSPEND)?;
        shell.brought_forward(&line)?;
        shell.key(INTERRUPT)?;
        let shown = shell.shown("echo status=$?")?;
        assert!(shown.contains("status=130\r\n"), "{line}: {shown:?}");
        assert_eq!(shell.shown("jobs")?.trim(), "");
    }
    Ok(())
}

/// The shell's own work in a job stops as a program does.
#[test]
fn the_shells_part_of_a_job_stops() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let line = "( echo REA''DY; while [ ! -f go ]; do :; done; echo e''nd; exit 4 )";
    shell.ready(line)?;
    let shown = shell.key(SUSPEND)?;
    assert!(shown.contains("[1]+  Stopped "), "{shown:?}");
    std::fs::write(shell.directory.path().join("go"), b"")?;
    // Still stopped with nothing left to wait for.
    assert!(shell.shown("jobs -s")?.contains("Stopped"));
    let shown = shell.shown("fg")?;
    assert!(shown.contains("\r\nend\r\n"), "{shown:?}");
    assert!(shell.shown("echo status=$?")?.contains("status=4\r\n"));
    Ok(())
}

/// A list started with `&` has the terminal's input when it is brought forward
/// and stops for it before that, whether a program or the shell reads.
#[test]
fn a_background_list_stops_to_read_the_terminal() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    for line in [
        "./child -c 'read a; echo got=$a'",
        "{ read a; echo got=$a; }",
        "./child -c 'read a; echo got=$a' | ./child -c 'read b; echo $b'",
    ] {
        let shown = shell.shown(&format!("{line} &"))?;
        shell.told(shown, &format!("[1]+  Stopped                 {line}\r\n"))?;
        shell.say("fg")?;
        shell.transcript.until(format!("{line}\r\n").as_bytes());
        shell.say("typed")?;
        shell.transcript.until(b"got=typed\r\n");
        shell.prompt();
        assert!(shell.shown("echo status=$?")?.contains("status=0\r\n"));
    }
    // One that does not read is brought forward and stopped like any other.
    // It says when the terminal is its own; see `a_command_starts_in_the_foreground`.
    std::fs::write(
        shell.directory.path().join("spin"),
        "while :; do\nread -r stat < /proc/self/stat\nset -- $stat\n\
         if [ $5 = $8 ] && [ ! \"$said\" ]; then echo FORE; said=1; fi\ndone\n",
    )?;
    let line = "./child spin";
    shell.shown(&format!("{line} &"))?;
    shell.say("fg")?;
    shell.transcript.until(b"./child spin\r\n");
    shell.transcript.until(b"FORE\r\n");
    let shown = shell.key(SUSPEND)?;
    assert!(shown.contains("[1]+  Stopped "), "{shown:?}");
    shell.say("fg")?;
    shell.transcript.until(format!("{line}\r\n").as_bytes());
    shell.key(INTERRUPT)?;
    assert!(shell.shown("echo status=$?")?.contains("status=130\r\n"));
    Ok(())
}

/// `kill` takes a job by its spec or its `$!`, a stopped one too.
#[test]
fn kill_ends_a_job() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let spin = "./child -c 'echo REA\"\"DY >&2; while :; do :; done'";
    for (line, kill, news) in [
        (format!("{spin} &"), "kill %1", "Terminated"),
        (format!("{spin} | {spin} &"), "kill $!", "Terminated"),
        (format!("{spin} | {spin} &"), "kill -s KILL %+", "Killed"),
        (
            format!("{spin} | {{ read a; read b; }}"),
            "kill %1",
            "Terminated",
        ),
        (spin.into(), "kill -HUP %./child", "Hangup"),
    ] {
        // The job may say so before the prompt or after it.
        if line.ends_with('&') {
            if !shell.shown(&line)?.contains("READY\r\n") {
                shell.transcript.until(b"READY\r\n");
            }
        } else {
            shell.ready(&line)?;
            shell.key(SUSPEND)?;
        }
        let mut shown = shell.shown(kill)?;
        let deadline = Instant::now() + PATIENCE;
        while !shown.contains(news) {
            assert!(Instant::now() < deadline, "{line}, {kill}: {shown}");
            shown.push_str(shell.shown(":")?.trim_start());
        }
        assert_eq!(shell.shown("jobs")?.trim(), "");
    }
    let shown = shell.shown("kill %1")?;
    assert!(shown.contains("kill: %1: no such job\r\n"), "{shown:?}");
    Ok(())
}

/// What the shell's own part of a job has left to do goes with the program that a
/// `kill` ends, and goes on with one that it continues.
#[test]
fn a_signal_is_for_the_shells_part_of_a_job_too() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let line = "( ./child -c 'echo REA\"\"DY; while :; do :; done'; echo mo''re )";
    for _ in 0..10 {
        shell.ready(line)?;
        shell.key(SUSPEND)?;
        let mut shown = shell.shown("kill %1; echo ki''lled")?;
        assert!(shown.contains("killed\r\n"), "{shown:?}");
        shown.push_str(&shell.shown(":")?);
        assert!(!shown.contains("more\r\n"), "{shown:?}");
        shell.told(shown, "Terminated")?;
    }
    let hold = shell.fifo("hold")?;
    shell.ready("( ./child -c 'echo REA\"\"DY; read a < hold'; echo mo''re )")?;
    shell.key(SUSPEND)?;
    let shown = shell.shown("kill -CONT %1; jobs")?;
    assert!(shown.contains("[1]+  Running "), "{shown:?}");
    let_on(&hold)?;
    shell.transcript.until(b"more\r\n");
    Ok(())
}

/// A `kill` typed ahead, as in a paste, reaches the parts of a job that were
/// still to start when it was typed.
#[test]
fn a_signal_reaches_all_of_a_job_that_just_started() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let spin = "./child -c 'while :; do :; done'";
    for _ in 0..10 {
        let line = format!("{spin} | {spin} | {spin} &");
        let mut shown = shell.shown(&format!("{line}\nkill %1"))?;
        let id = shown
            .split("[1] ")
            .nth(1)
            .and_then(|rest| rest.split("\r\n").next())
            .ok_or("no group")?
            .to_owned();
        shown.push_str(&shell.prompt());
        shell.told(shown, "Terminated")?;
        let deadline = Instant::now() + PATIENCE;
        while !states(&id)?.replace('Z', "").is_empty() {
            assert!(Instant::now() < deadline, "a part of {id} goes on");
            std::thread::yield_now();
        }
    }
    Ok(())
}

/// A program started with `&` whose shell part would wait, here to trace it
/// into a full pipe, is waited for no longer. It is then a part of the job
/// and in its group, where a signal for the job finds it.
#[test]
fn a_program_that_starts_late_is_in_its_jobs_group() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    std::fs::write(
        shell.directory.path().join("who"),
        "read -r stat < /proc/self/stat\nset -- $stat\n\
         [ $1 = $5 ] && echo alone || echo within\n",
    )?;
    // More than any pipe holds, and no more than is read of it: both end.
    shell.say(
        "mkfifo p go; exec 7>&2 8<> p; head -c 2000000 /dev/zero >&8 & \
         { read x < go; head -c 2000000 <&8 > /dev/null; } & echo fu''ll",
    )?;
    shell.transcript.until(b"full\r\n");
    shell.transcript.until(b"PROMPT ");
    shell.at_rest()?;
    shell.say("{ set -x; } 2>&8; exec 2>&8; ./child who > said & exec 2>&7; set +x")?;
    // Both the job and the shell wait for room.
    shell.transcript.until(b"\x1b[?2004l");
    shell.at_rest()?;
    let_on(&shell.directory.path().join("go"))?;
    shell.say("wait $!; echo it is $(cat said).")?;
    shell.transcript.until(b"it is within.\r\n");
    Ok(())
}

/// A program started with `&` is a job by itself: `$!` is its PID, and the shell
/// leaves it running.
#[test]
fn a_background_program_outlives_the_shell() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.shown("./child -c 'echo $$ > pid; read a < hold; echo $a > said' &")?;
    let directory = shell.directory.path().to_owned();
    let read = |name: &str| -> Result<String, Box<dyn std::error::Error>> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let text = std::fs::read_to_string(directory.join(name)).unwrap_or_default();
            if text.ends_with('\n') {
                return Ok(text.trim().to_owned());
            }
            assert!(Instant::now() < deadline, "no {name}");
            std::thread::yield_now();
        }
    };
    let pid = read("pid")?;
    let shown = shell.shown("echo id=$!")?;
    assert!(shown.contains(&format!("id={pid}\r\n")), "{pid}: {shown:?}");
    shell.leaves()?;
    let_on(&hold)?;
    assert_eq!(read("said")?, "on");
    Ok(())
}

/// Leaving would end what is stopped, so the first try only says so.
#[test]
fn leaving_with_a_stopped_job_takes_two_tries() -> Result<(), Box<dyn std::error::Error>> {
    const END: &[u8] = &[0x04];
    for leave in [b"exit\n".as_slice(), END] {
        let mut shell = interactive(":")?;
        shell.ready("./child -c 'echo REA\"\"DY; read a'")?;
        shell.key(SUSPEND)?;
        let shown = shell.key(leave)?;
        assert!(shown.contains("There are stopped jobs.\r\n"), "{shown:?}");
        // Another command in between has it said again.
        shell.shown(":")?;
        let shown = shell.key(leave)?;
        assert!(shown.contains("There are stopped jobs.\r\n"), "{shown:?}");
        shell.terminal.master().write_all(leave)?;
        shell.session.leaves()?;
    }
    Ok(())
}

/// `fg` waits for none of the programs that a running job goes on to start.
#[test]
fn a_busy_job_is_brought_forward_at_once() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let prompt = shell.front()?;
    shell.shown("l() { while :; do ./child -c :; done; }")?;
    shell.shown("( l & l & l & l & l & l & l & l; wait ) &")?;
    let since = Instant::now();
    shell.say("fg")?;
    while shell.front()? == prompt {
        assert!(since.elapsed() < Duration::from_secs(3), "not in front");
        std::thread::yield_now();
    }
    shell.key(INTERRUPT)?;
    Ok(())
}

/// The shell ends what is stopped with SIGTERM when it leaves, and what ignores that
/// goes on. The shell's own part of such a job does nothing more.
#[test]
fn leaving_ends_what_is_stopped() -> Result<(), Box<dyn std::error::Error>> {
    for (ignored, goes_on) in [("HUP", false), ("TERM", true)] {
        let program = format!(
            "./child -c 'trap \"\" {ignored}; echo REA\"\"DY; read a < hold; echo $a > said'"
        );
        for job in [
            program.clone(),
            format!("( {program}; : > went )"),
            format!("{program} | cat"),
        ] {
            let mut shell = interactive(":")?;
            let hold = shell.fifo("hold")?;
            shell.ready(&job)?;
            shell.key(SUSPEND)?;
            shell.shown("exit")?;
            shell.leaves()?;
            if goes_on {
                let_on(&hold)?;
            }
            shell.gone()?;
            let made = |name| shell.directory.path().join(name).exists();
            assert_eq!((made("said"), made("went")), (goes_on, false), "{job}");
        }
    }
    Ok(())
}

/// So does one that a program replaces, before that has ended.
#[test]
fn a_program_in_place_of_the_shell_ends_what_is_stopped() -> Result<(), Box<dyn std::error::Error>>
{
    let mut shell = interactive(":")?;
    let other = shell.fifo("other")?;
    shell.ready("./child -c 'trap \"\" HUP; echo REA\"\"DY; read a'")?;
    shell.key(SUSPEND)?;
    shell.say("exec ./child -c 'echo GO\"\"ES; read a < other'")?;
    shell.transcript.until(b"GOES\r\n");
    shell.at_rest()?;
    let others = shell.others()?;
    assert!(!others.is_empty() && !others.contains('T'), "{others:?}");
    let_on(&other)?;
    shell.session.leaves()?;
    shell.gone()?;
    Ok(())
}

/// So does one that no program could replace, which waits for none of them.
#[test]
fn a_shell_that_failed_to_exec_leaves_at_once() -> Result<(), Box<dyn std::error::Error>> {
    const DEAF: &str = "./child -c 'trap \"\" TERM; echo REA\"\"DY; read a < hold; echo $a > said'";
    for job in [
        DEAF.to_owned(),
        format!("( {DEAF}; : )"),
        format!("{DEAF} | cat"),
    ] {
        let mut shell = interactive(":")?;
        let hold = shell.fifo("hold")?;
        executable(&shell, "orphan", b"#!/nonexistent/interpreter\n", 0o755)?;
        shell.ready(&job)?;
        shell.key(SUSPEND)?;
        shell.say("exec ./orphan")?;
        shell.transcript.until(b"./orphan: not found\r\n");
        shell.session.leaves()?;
        let shown = shell.transcript.within(Duration::from_millis(100));
        assert_eq!(String::from_utf8_lossy(&shown), "", "{job}");
        let_on(&hold)?;
        shell.gone()?;
        assert!(shell.directory.path().join("said").exists(), "{job}");
    }
    Ok(())
}

/// A job is stopped or not by what it is when the shell ends the others, whatever has
/// become of it since the prompt.
#[test]
fn leaving_looks_at_each_job_afresh() -> Result<(), Box<dyn std::error::Error>> {
    const DEAF: &str =
        "./child -c 'trap \"\" HUP; echo $$ > pid; echo REA\"\"DY; read a < hold; echo $a > said'";
    // With every thread in the state `$2`: a stop is over, and the shell told, only then.
    const SEND: &str = "kill -$1 $(cat pid); for t in /proc/$(cat pid)/task/*; do \
        while read _ _ s _ < $t/stat && [ $s != $2 ]; do :; done; done\n";
    for (job, signal, state, goes_on) in [
        // Both by the EXIT trap, which comes after the last look for the prompt.
        (DEAF.to_owned(), "CONT", "S", true),
        (format!("{DEAF} &"), "STOP", "T", false),
        // While the shell waits for that one, and for another one.
        (format!("( {DEAF}; : ) &"), "", "", false),
        (format!("{DEAF} & ( read b < other; : ) &"), "", "", false),
    ] {
        let mut shell = interactive(":")?;
        let (hold, other) = (shell.fifo("hold")?, shell.fifo("other")?);
        executable(&shell, "send", SEND.as_bytes(), 0o644)?;
        shell.ready(&job)?;
        if goes_on {
            shell.key(SUSPEND)?;
        }
        shell.at_rest()?;
        if signal.is_empty() {
            shell.say("exit")?;
            shell.transcript.until(b"Waiting for background jobs");
            let pid = std::fs::read_to_string(shell.directory.path().join("pid"))?;
            send("STOP", pid.trim())?;
            // The first one the shell ends at once.
            if job.contains("other") {
                shell.at_rest()?;
                assert!(shell.others()?.contains('T'), "{job}");
                let_on(&other)?;
            }
        } else {
            shell.shown(&format!("trap './child send {signal} {state}' EXIT"))?;
            if goes_on {
                shell.shown("exit")?;
            }
            shell.say("exit")?;
        }
        shell.session.leaves()?;
        if goes_on {
            let_on(&hold)?;
        }
        shell.gone()?;
        let said = shell.directory.path().join("said").exists();
        assert_eq!(said, goes_on, "{job}");
    }
    Ok(())
}

/// Ctrl-Z in a shell that cannot offer job control, sharing the group of the
/// one that started it, leaves it running rather than stopping both.
#[test]
fn a_shell_without_job_control_is_not_stopped() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = started(":", "./child; :")?;
    shell.ready("echo REA''DY; while [ ! -f go ]; do :; done; echo go''ne")?;
    shell.terminal.master().write_all(SUSPEND)?;
    // The driver echoes the key after it has sent the signal.
    shell.transcript.until(b"^Z");
    std::fs::write(shell.directory.path().join("go"), b"")?;
    shell.transcript.until(b"gone\r\n");
    shell.prompt();
    Ok(())
}

/// Ctrl-Z while a nested shell does the work itself stops nothing: not that
/// shell, which the outer one would then report.
#[test]
fn the_key_does_not_stop_a_nested_shell() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    shell.shown("PS1='IN''NER ' ./child")?;
    shell.ready("echo REA''DY; while :; do :; done")?;
    shell.terminal.master().write_all(SUSPEND)?;
    shell.transcript.until(b"^Z");
    let shown = shell.key(INTERRUPT)?;
    assert!(!shown.contains("Stopped"), "{shown:?}");
    assert!(shell.shown("echo status=$?")?.contains("status=130\r\n"));
    let shown = shell.shown("exit 5")?;
    assert!(!shown.contains("Stopped"), "{shown:?}");
    assert!(shell.shown("echo status=$?")?.contains("status=5\r\n"));
    Ok(())
}

/// A job that a signal ended leaves the terminal as it was before the job, any other
/// as the job had set it, whatever its status.
#[test]
fn a_job_that_a_signal_ended_leaves_the_terminal_as_it_was(
) -> Result<(), Box<dyn std::error::Error>> {
    // It ends the `$( … )` alone.
    const IGNORED: &str =
        "trap '' INT; exit 143 $(trap - INT; ./child -c 'kill -INT 0; read x < hold')";
    for (end, status, echoes) in [
        ("exit 143", 143, false),
        ("./child -c 'kill -TERM $$'", 143, true),
        (
            "trap \"./child -c 'kill -INT 0; read x < hold'\" EXIT",
            130,
            true,
        ),
        (IGNORED, 143, false),
    ] {
        let mut shell = interactive(":")?;
        shell.fifo("hold")?;
        // A prompt that is killed leaves the terminal without an echo.
        shell.shown(&format!("( ./child; {end} )"))?;
        shell.shown("echo $$ > pid")?;
        let prompt = std::fs::read_to_string(shell.directory.path().join("pid"))?;
        let mut kill = std::process::Command::new("kill");
        assert!(kill.args(["-KILL", prompt.trim()]).status()?.success());
        shell.prompt();
        let shown = shell.shown("echo status=$?")?;
        assert!(shown.contains(&format!("status={status}\r\n")), "{shown:?}");
        shell.ready("echo REA''DY; read x < /dev/tty; echo got=$x")?;
        shell.at_rest()?;
        shell.say("typed")?;
        let shown = shell.transcript.through(b"got=typed\r\n");
        assert_eq!(
            position(&shown, b"typed\r\ngot=").is_some(),
            echoes,
            "{end}"
        );
    }
    Ok(())
}

/// The lines of a paste that a key or an error kept from running are counted.
#[test]
fn the_lines_a_paste_lost_are_told() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let ask = "./child -c 'echo REA\"\"DY; read a'";
    for (lines, told) in [
        ("echo one\n\necho two\n", "2 pasted lines not run\r\n"),
        ("echo one\n", "1 pasted line not run\r\n"),
    ] {
        write!(shell.terminal.master(), "\x1b[200~{ask}\n{lines}\x1b[201~")?;
        shell.transcript.until(b"READY\r\n");
        let shown = shell.key(INTERRUPT)?;
        assert!(shown.contains(told), "{shown:?}");
    }
    // After the error that is the reason.
    let shown = shell.shown("\x1b[200~if true; then ) fi\necho one\n\x1b[201~")?;
    let at = |text: &str| shown.find(text).ok_or(format!("no {text:?} in {shown:?}"));
    assert!(at("syntax error")? < at("1 pasted line not run")?);
    Ok(())
}

/// A prompt that ignores interrupts passes on the one typed while its job reads
/// the terminal, and ignores them again after.
#[test]
fn an_interrupt_ends_a_read_under_a_prompt_that_ignores_it(
) -> Result<(), Box<dyn std::error::Error>> {
    let ignores = "while read -r name mask; do [ \"$name\" = SigIgn: ] && \
                   echo igno''red=$((0x$mask & 2)); done < /proc/$$/status";
    let read = "{ trap - INT; echo REA''DY >&2; read x; echo mis''sed; }";
    let (own, shared) = ("exec ./child", "./child; :");
    for (start, job, status) in [
        (own, format!("( {read} )"), 130),
        (own, format!("{read} | cat"), 0),
        (own, format!("( {read} ) & fg"), 130),
        // Without job control the subshell is a part of the shell.
        (shared, format!("( {read} )"), 130),
    ] {
        let mut shell = started(":", start)?;
        shell.say(&format!("trap '' INT; {job}; echo aft''er=$?; {ignores}"))?;
        shell.transcript.until(b"READY\r\n");
        shell.at_rest()?;
        shell.terminal.master().write_all(INTERRUPT)?;
        let shown = shell.transcript.through(b"after=");
        assert_eq!(position(&shown, b"missed"), None, "{start}: {job}");
        shell.transcript.until(format!("{status}\r\n").as_bytes());
        shell.transcript.until(b"ignored=2\r\n");
        shell.transcript.until(b"PROMPT ");
    }
    Ok(())
}

impl Fixture {
    /// `fg`, with Ctrl-C typed before it hands the terminal over: its output has
    /// been stopped with Ctrl-S, and the key lets it go on. What follows `fg` in
    /// the line is `rest`.
    fn interrupted_fg(&mut self, rest: &str) -> Result<String, Box<dyn std::error::Error>> {
        let go = self.directory.path().join("go");
        self.ready(&format!(
            "echo REA''DY; while [ ! -f go ]; do :; done; fg{rest}"
        ))?;
        self.terminal.master().write_all(b"\x13")?;
        std::fs::write(&go, b"")?;
        self.at_rest()?;
        let shown = self.key(INTERRUPT)?;
        std::fs::remove_file(go)?;
        Ok(shown)
    }

    /// Leave, which nothing is to hold up.
    fn leaves(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.say("exit")?;
        Ok(self.session.leaves()?)
    }

    /// The children of the shell that lead or are in a job's group, by the state
    /// the kernel gives each: one that nobody has waited for is a `Z`.
    fn job_processes(&self) -> std::io::Result<String> {
        let shell = self.session.id();
        let mut states = String::new();
        for entry in std::fs::read_dir("/proc")? {
            let stat = std::fs::read_to_string(entry?.path().join("stat")).unwrap_or_default();
            let mut fields = stat.rsplit(") ").next().unwrap_or_default().split(' ');
            let (state, parent, group) = (fields.next(), fields.next(), fields.next());
            if parent == Some(&shell) && group != Some(&shell) {
                states.push_str(state.unwrap_or_default());
            }
        }
        Ok(states)
    }
}

/// A job that waits for the terminal stays where it is when Ctrl-C comes before
/// `fg` has handed it over, and what is typed next is the prompt's.
#[test]
fn a_job_not_brought_forward_reads_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let line = "{ read a; echo got=$a; }";
    let shown = shell.shown(&format!("{line} &"))?;
    shell.told(shown, "[1]+  Stopped ")?;
    for _ in 0..3 {
        shell.interrupted_fg("")?;
        shell.at_rest()?;
        assert!(shell.shown("echo ty''ped")?.contains("typed\r\n"));
        assert!(shell.shown("jobs")?.contains("[1]+  Stopped "));
    }
    shell.brought_forward(line)?;
    shell.prompt();
    Ok(())
}

/// A job that stops while the shell's part of it reads the terminal reads no
/// more until it goes on.
#[test]
fn a_stopped_job_reads_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let line = "./child -c 'echo $$ > pid; read x < hold' | { read a < /dev/tty; echo got=$a; }";
    let hold = shell.fifo("hold")?;
    shell.say(line)?;
    let path = shell.directory.path().join("pid");
    let deadline = Instant::now() + PATIENCE;
    let pid = loop {
        let pid = std::fs::read_to_string(&path).unwrap_or_default();
        if pid.ends_with('\n') {
            break pid;
        }
        assert!(Instant::now() < deadline, "the job did not start");
        std::thread::yield_now();
    };
    shell.at_rest()?;
    let sent = std::process::Command::new("kill")
        .args(["-STOP", pid.trim()])
        .status()?;
    assert!(sent.success());
    let shown = shell.prompt();
    assert!(shown.contains("[1]+  Stopped "), "{shown:?}");
    assert!(shell.shown("echo ty''ped")?.contains("typed\r\n"));
    shell.brought_forward(line)?;
    let_on(&hold)?;
    shell.prompt();
    Ok(())
}

/// A job whose thread cannot be started leaves no process, and nothing for the
/// shell to wait for.
#[test]
fn a_job_that_cannot_start_leaves_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    // Room for less than the stack of one more thread.
    shell.shown("read -r pages rest < /proc/$$/statm; ulimit -S -v $((pages * 4 + 6000))")?;
    for line in ["( : )", ": | :", "( : ) &", "{ :; :; } &"] {
        let shown = shell.shown(line)?;
        assert!(shown.contains("cannot run job"), "{line}: {shown:?}");
        assert_eq!(shell.job_processes()?, "", "{line}");
    }
    assert_eq!(shell.shown("wait; jobs")?.trim(), "");
    shell.leaves()
}

/// A prompt that ignores the interrupt goes on with the line after the job that
/// it ended, whichever of the two reset or set the trap.
#[test]
fn an_ignored_interrupt_ends_the_job_and_not_the_line() -> Result<(), Box<dyn std::error::Error>> {
    let read = "echo REA''DY >&2; read x; echo mis''sed;";
    for line in [
        format!("trap '' INT; {{ trap - INT; {read} }} & fg; echo aft''er=$?"),
        format!("{{ {read} }} & trap '' INT; fg; echo aft''er=$?"),
    ] {
        let mut shell = interactive(":")?;
        shell.say(&line)?;
        // `fg` says what it brings forward.
        shell.transcript.until(b"mis''sed; }\r\n");
        shell.at_rest()?;
        let shown = shell.key(INTERRUPT)?;
        assert!(shown.contains("after=130\r\n"), "{line}: {shown:?}");
        assert!(!shown.contains("missed\r\n"), "{line}: {shown:?}");
    }
    Ok(())
}

/// A job killed by another signal ends as a program does: the line goes on.
#[test]
fn a_killed_job_does_not_end_the_line() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let spin = "./child -c 'echo REA\"\"DY >&2; while :; do :; done'";
    for job in [format!("( {spin} )"), format!("{spin} | {spin}")] {
        for (signal, status) in [("-TERM", 143), ("-KILL", 137)] {
            shell.ready(&format!("{job}; echo aft''er=$?"))?;
            let group = shell.job_group()?;
            let sent = std::process::Command::new("kill")
                .args([signal, "--", &format!("-{group}")])
                .status()?;
            assert!(sent.success());
            let shown = shell.prompt();
            assert!(
                shown.contains(&format!("after={status}\r\n")),
                "{job}: {shown:?}"
            );
        }
    }
    Ok(())
}

/// `fg` that Ctrl-C ends before the handover has the status of one, drops the
/// rest of the line, and has not changed what the operator was told.
#[test]
fn an_interrupted_fg_ends_the_line() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    for line in [
        "{ read a; echo got=$a; }",
        "./child -c 'read a; echo got=$a; read a < hold'",
    ] {
        let shown = shell.shown(&format!("{line} &"))?;
        shell.told(shown, "[1]+  Stopped ")?;
        for rest in ["", "; echo mis''sed"] {
            let shown = shell.interrupted_fg(rest)?;
            assert!(!shown.contains("missed\r\n"), "{shown:?}");
            assert!(!shown.contains("Stopped"), "{shown:?}");
            let shown = shell.shown("echo status=$?")?;
            assert!(shown.contains("status=130\r\n"), "{shown:?}");
            assert!(!shown.contains("Stopped"), "{shown:?}");
        }
        shell.brought_forward(line)?;
        if line.contains("hold") {
            let_on(&hold)?;
        }
        shell.prompt();
    }
    Ok(())
}

impl Fixture {
    /// The group of the job in front, once it has the terminal.
    fn job_group(&self) -> Result<String, Box<dyn std::error::Error>> {
        let shell = self.session.id();
        let deadline = Instant::now() + PATIENCE;
        loop {
            let front = self.front()?;
            if front != shell {
                return Ok(front);
            }
            assert!(Instant::now() < deadline, "no job in front");
            std::thread::yield_now();
        }
    }

    /// The group that has the terminal.
    fn front(&self) -> Result<String, Box<dyn std::error::Error>> {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.session.id()))?;
        // After the name: the state, the parent, the group, the session, the
        // terminal and its foreground group.
        let mut fields = stat.rsplit(") ").next().unwrap_or_default().split(' ');
        Ok(fields.nth(5).ok_or("no group")?.to_owned())
    }

    /// Its `programs`.
    fn session(&self) -> std::io::Result<Vec<(String, String, String)>> {
        programs(&self.session.id())
    }

    /// The group of the one job there is.
    fn leader(&self) -> Result<String, Box<dyn std::error::Error>> {
        let shell = self.session.id();
        let mut groups = self.session()?.into_iter().map(|it| it.2);
        Ok(groups.find(|group| *group != shell).ok_or("no job")?)
    }

    /// The states of the processes that the shell's jobs left.
    fn others(&self) -> std::io::Result<String> {
        Ok(self.session()?.into_iter().map(|it| it.1).collect())
    }

    /// Wait until `count` of those processes are stopped. One that has been sent a stop
    /// is running until the kernel next has it on a processor, and a job that is one
    /// program is as its process is.
    fn stopped(&self, count: usize) -> std::io::Result<()> {
        let deadline = Instant::now() + PATIENCE;
        while self.others()?.matches('T').count() < count {
            assert!(Instant::now() < deadline, "{:?}", self.session()?);
            std::thread::yield_now();
        }
        Ok(())
    }
}

/// `kill` at a prompt knows a signal by the names the program does, in any case,
/// and a group given by its number beside a job.
#[test]
fn kill_knows_its_signal_beside_any_operand() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let spin = "( ./child -c 'echo REA\"\"DY >&2; while :; do :; done'; : )";
    for (kill, news) in [
        ("kill -s term %1", "Terminated"),
        ("kill -s sigkill %1", "Killed"),
        ("kill -s SigHup %1", "Hangup"),
    ] {
        shell.ready(spin)?;
        shell.key(SUSPEND)?;
        let shown = shell.shown("kill -s cont %1; jobs")?;
        assert!(shown.contains("[1]+  Running "), "{shown:?}");
        shell.say("fg")?;
        shell.transcript.until(b" )\r\n");
        shell.job_group()?;
        shell.key(SUSPEND)?;
        let shown = shell.shown(kill)?;
        shell.told(shown, news)?;
    }
    if !shell.shown(&format!("{spin} &"))?.contains("READY\r\n") {
        shell.transcript.until(b"READY\r\n");
    }
    shell.ready(spin)?;
    shell.key(SUSPEND)?;
    let mut shown = shell.shown("kill -TERM -$! %2")?;
    let deadline = Instant::now() + PATIENCE;
    while shown.matches("Terminated").count() < 2 {
        assert!(Instant::now() < deadline, "{shown:?}");
        shown.push_str(shell.shown(":")?.trim_start());
    }
    Ok(())
}

/// The group with its `-` and a signal in its option's own word name what the
/// others do: a stopped job goes on, and one that ends is told of.
#[test]
fn kill_finds_the_job_whichever_way_it_is_named() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let job = "{ read x <&9; echo go''t=$x; } | ./child -c 'while read y; do echo $y; done'";
    let hold = shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    for go_on in ["kill -CONT -$!", "kill -sCONT %1", "kill -n18 %1"] {
        shell.shown(&format!("{job} &"))?;
        shell.at_rest()?;
        shell.shown("kill -STOP $!")?;
        shell.at_rest()?;
        let shown = shell.shown("jobs")?;
        assert!(shown.contains("Stopped"), "{go_on}: {shown:?}");
        let shown = shell.shown(&format!("{go_on}; jobs"))?;
        assert!(shown.contains("Running"), "{go_on}: {shown:?}");
        let_on(&hold)?;
        shell.transcript.until(b"got=on\r\n");
        shell.told(String::new(), "Done")?;
    }
    for (end, news) in [
        ("kill -TERM -- -$!", "Terminated"),
        ("kill -sTERM %1", "Terminated"),
        ("kill -n9 %1", "Killed"),
    ] {
        shell.shown(&format!("{job} &"))?;
        shell.at_rest()?;
        shell.shown("kill -STOP $!")?;
        shell.at_rest()?;
        let shown = shell.shown(end)?;
        shell.told(shown, news)?;
        assert_eq!(shell.others()?, "", "{end}");
    }
    Ok(())
}

/// SIGSTOP stops a job of which no program runs, too.
#[test]
fn a_stop_is_for_the_shells_part_of_a_job_too() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    shell.shown("( read x <&9; echo go''t=$x ) &")?;
    let shown = shell.shown("kill -STOP %1; jobs")?;
    assert!(shown.contains("Stopped"), "{shown:?}");
    let shown = shell.shown("kill -CONT %1; jobs")?;
    assert!(shown.contains("Running"), "{shown:?}");
    let_on(&hold)?;
    shell.transcript.until(b"got=on\r\n");
    Ok(())
}

/// A job that ignores the signal it is sent is neither waited for nor over.
#[test]
fn a_signal_the_job_ignores_ends_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.shown("trap '' TERM; exec 9<> hold")?;
    shell.shown("( read x <&9; echo go''t=$x ) &")?;
    let started = Instant::now();
    let shown = shell.shown("kill %1; jobs")?;
    // For so long the shell waits for a leader that does not answer.
    assert!(started.elapsed() < Duration::from_secs(10), "{shown:?}");
    assert!(shown.contains("Running"), "{shown:?}");
    let_on(&hold)?;
    shell.transcript.until(b"got=on\r\n");
    Ok(())
}

/// What `kill` does to the first of its jobs has no say in which the second is.
#[test]
fn a_kill_looks_its_jobs_up_first() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    // One that leaves time to see a stop.
    let slow = b"#!./child\nPATH=${PATH#.:} kill \"$@\"; s=$?; sleep 0.3; exit $s\n";
    executable(&shell, "kill", slow, 0o755)?;
    shell.shown("PATH=.:$PATH")?;
    for operands in ["%- %+", "%1 %+", "%- $!"] {
        shell.shown("sleep 100 & sleep 101 &")?;
        shell.shown(&format!("kill -STOP {operands}"))?;
        shell.stopped(2)?;
        let shown = shell.shown("jobs")?;
        assert_eq!(shown.matches("Stopped").count(), 2, "{operands}: {shown:?}");
        shell.shown("kill -9 %1 %2")?;
        // The next two are to have the same numbers.
        let deadline = Instant::now() + PATIENCE;
        while !shell.shown("jobs")?.trim().is_empty() {
            assert!(
                Instant::now() < deadline,
                "{operands}: {:?}",
                shell.session()?
            );
        }
    }
    Ok(())
}

/// A key is for a job as it was when the key was typed, even where the job changes
/// or loses its trap before it hears of the key.
#[test]
fn a_key_meets_the_trap_it_was_typed_under() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let go = shell.directory.path().join("go");
    let until = "echo REA''DY >&2; while [ ! -f go ]; do :; done";
    for (name, key, echo) in [("INT", INTERRUPT, b"^C"), ("TSTP", SUSPEND, b"^Z")] {
        // What ignores it, does so no more and goes on.
        let mut lines = vec![
            (
                format!("( trap '' {name}; {until}; trap - {name}; echo go''t )"),
                true,
            ),
            (
                format!("( trap '' {name}; {until}; trap : {name}; echo go''t )"),
                true,
            ),
            // It is not ignored until it has come.
            (format!("( {until}; trap '' {name}; echo go''t )"), false),
        ];
        // The part that ignores it ends.
        lines.push(if name == "INT" {
            (format!("( ( trap '' INT; {until} ); echo go''t )"), true)
        } else {
            (format!("{{ trap '' TSTP; {until}; }} | {{ while [ ! -f go ]; do :; done; echo go''t; }}"), true)
        });
        for _ in 0..40 {
            for (line, keeps) in &lines {
                shell.ready(line)?;
                shell.terminal.master().write_all(key)?;
                // The driver echoes the key after it has sent the signal.
                shell.transcript.until(echo);
                std::fs::write(&go, b"")?;
                let shown = shell.prompt();
                assert_eq!(shown.contains("got"), *keeps, "{line}: {shown:?}");
                if !keeps && name == "TSTP" {
                    assert!(shell.shown("fg")?.contains("got\r\n"));
                }
                assert_eq!(shell.shown("jobs")?.trim(), "", "{line}");
                std::fs::remove_file(&go)?;
            }
        }
    }
    Ok(())
}

/// A shell in which the leader of each job, before it handles any signal, waits for
/// the fifo `gate` to have been open for writing.
#[cfg(debug_assertions)]
fn with_late_leaders() -> Result<(Fixture, std::path::PathBuf), Box<dyn std::error::Error>> {
    let shell = interactive("export TD_SH_TEST_LEADER=$PWD/gate")?;
    let gate = shell.fifo("gate")?;
    Ok((shell, gate))
}

/// Ctrl-C while the leader of a job starts leaves neither the job nor what it
/// would have been as a part of the shell.
#[cfg(debug_assertions)]
#[test]
fn an_interrupt_before_a_job_begins_starts_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let (mut shell, gate) = with_late_leaders()?;
    shell.fifo("hold")?;
    let out = shell.directory.path().join("out");
    // The prompt is not back before the key, and the leader may get ready after it.
    for (end, late) in [
        ("", true),
        (" & read y", true),
        ("", false),
        (" & read y", false),
    ] {
        // What another test starts may hold the last one open until its `exec`.
        std::fs::remove_file(&gate)?;
        shell.fifo("gate")?;
        shell.say(&format!("( trap '' INT; read x < hold ) > out{end}"))?;
        let mut held = Some(opened(&gate)?);
        shell.terminal.master().write_all(INTERRUPT)?;
        // It is echoed after the signal has been sent.
        shell.transcript.until(b"^C");
        held.take_if(|_| !late);
        shell.prompt();
        assert!(!out.exists(), "job{end}");
        assert_eq!(shell.shown("jobs")?.trim(), "", "job{end}");
        shell.gone()?;
    }
    Ok(())
}

/// Ctrl-Z while the leader of a job starts is for the prompt, which ignores it.
#[cfg(debug_assertions)]
#[test]
fn a_ctrl_z_before_a_job_begins_does_not_stop_it() -> Result<(), Box<dyn std::error::Error>> {
    let (mut shell, gate) = with_late_leaders()?;
    let hold = shell.fifo("hold")?;
    shell.say("( read x < hold; echo go''t=$x )")?;
    let held = opened(&gate)?;
    shell.terminal.master().write_all(SUSPEND)?;
    shell.transcript.until(b"^Z");
    drop(held);
    let_on(&hold)?;
    shell.transcript.until(b"got=on\r\n");
    shell.prompt();
    assert_eq!(shell.shown("jobs")?.trim(), "");
    Ok(())
}

/// Ctrl-C between two operands of `kill` leaves the second alone.
#[test]
fn an_interrupted_kill_goes_no_further() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let slow = b"#!./child\nPATH=${PATH#.:} kill \"$@\"; echo sent; read y\n";
    executable(&shell, "kill", slow, 0o755)?;
    shell.shown("PATH=.:$PATH; sleep 100 & sleep 101 &")?;
    shell.say("kill -STOP %1 %2")?;
    shell.transcript.until(b"sent\r\n");
    shell.key(INTERRUPT)?;
    assert!(shell.shown("echo sta''tus=$?")?.contains("status=130"));
    shell.stopped(1)?;
    let shown = shell.shown("jobs")?;
    assert!(shown.contains("[1]+  Stopped"), "{shown:?}");
    assert!(shown.contains("[2]-  Running"), "{shown:?}");
    Ok(())
}

/// What `bg` has to say of a job that runs is no output.
#[test]
fn bg_complains_of_a_running_job() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let said = "bg: job 1 already in background";
    assert!(shell.shown("sleep 100 & bg %1 > /dev/null")?.contains(said));
    assert!(!shell.shown("bg %1 2> /dev/null")?.contains(said));
    Ok(())
}

/// `jobs %1` tells of an end as `jobs` does, once, whatever is named after it.
#[test]
fn a_finished_job_is_told_of_once_by_name() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    for (ask, lines) in [("jobs %1", 1), ("jobs %1 %9", 1), ("jobs %1 %1", 1)] {
        // The program ends once the job has, and before a prompt tells of it.
        shell.say(&format!(
            "( exit 3 ) & ./child -c 'read x <&9'; {ask}; jobs"
        ))?;
        shell.at_rest()?;
        let_on(&hold)?;
        let shown = shell.prompt();
        assert_eq!(shown.matches("Exit 3").count(), lines, "{ask}: {shown:?}");
        let shown = shell.shown("jobs")?;
        assert!(!shown.contains("Exit"), "{ask}: {shown:?}");
    }
    Ok(())
}

/// A shell that was started ignoring SIGINT goes on ignoring it once a job of
/// its own has had the terminal.
#[test]
fn an_inherited_ignore_outlasts_a_job() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive("trap '' INT")?;
    let ask = "./child -c 'while read l; do case $l in SigIgn*) echo $l;; esac; done < /proc/$PPID/status'";
    let mask = |shown: &str| {
        let at = shown.rfind("SigIgn:").map(|at| shown.split_at(at).1);
        let word = at.and_then(|it| it.split_whitespace().nth(1));
        word.and_then(|it| u64::from_str_radix(it, 16).ok())
    };
    let before = mask(&shell.shown(ask)?).ok_or("no mask")?;
    assert_ne!(before & 2, 0);
    for typed in [":", "trap '' INT"] {
        shell.shown(typed)?;
        shell.say("( trap - INT; echo REA''DY; read x; echo go''t=$x )")?;
        shell.transcript.until(b"READY\r\n");
        shell.at_rest()?;
        let status = format!("/proc/{}/status", shell.session.id());
        let now = mask(&std::fs::read_to_string(status)?).ok_or("no mask")?;
        assert_eq!(now & 2, 2, "{typed}");
        shell.say("typed")?;
        shell.transcript.until(b"got=typed\r\n");
        shell.prompt();
    }
    Ok(())
}

/// Two parts of a job read the terminal, a program and the shell's own, and
/// neither stops the job.
#[test]
fn two_readers_of_a_job_share_the_terminal() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    let program = "./child -c 'read x < hold; read a < /dev/tty; echo go\"\"t >&2'";
    shell.say(&format!("{program} | {{ read b < /dev/tty; echo go''t; }}"))?;
    shell.at_rest()?;
    // The program reaches for the terminal while the stage reads it.
    let_on(&hold)?;
    shell.at_rest()?;
    for line in ["one", "two"] {
        shell.say(line)?;
        shell.transcript.until(b"got\r\n");
    }
    let shown = shell.prompt();
    assert!(!shown.contains("Stopped"), "{shown:?}");
    assert!(shell.shown("echo status=$?")?.contains("status=0\r\n"));
    Ok(())
}

/// Where a thread of a background job reaches for the terminal, all of the job
/// stops, and none of it outlives the shell.
#[test]
fn a_read_from_the_background_stops_the_whole_job() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.fifo("begun")?;
    shell.shown("exec 8<> begun 9<> hold")?;
    let nested = "( ./child -c 'read x <&9; echo go\"\"t=$x' & read y; echo ty''ped=$y; wait )";
    // The other program is there before the first reads.
    let stage =
        "{ read x <&8; read y; echo ty''ped=$y; ./child -c 'read x <&9; echo go\"\"t=$x'; } | \
                 ./child -c 'echo >&8; while read z; do echo $z; done'";
    for job in [nested, stage] {
        let shown = shell.shown(&format!("{job} &"))?;
        shell.told(shown, "[1]+  Stopped ")?;
        shell.at_rest()?;
        // The other one is the leader.
        let mut states: Vec<char> = shell.others()?.chars().collect();
        states.sort_unstable();
        assert_eq!(states, ['S', 'T'], "{job}");
        shell.say("fg")?;
        shell.job_group()?;
        shell.at_rest()?;
        shell.say("line")?;
        shell.transcript.until(b"typed=line\r\n");
        let_on(&hold)?;
        shell.transcript.until(b"got=on\r\n");
        shell.prompt();
    }
    let shown = shell.shown(&format!("{nested} &"))?;
    shell.told(shown, "[1]+  Stopped ")?;
    // The kernel ends what is stopped by the time the shell has gone.
    shell.at_rest()?;
    // The first one warns.
    shell.shown("exit")?;
    shell.leaves()?;
    shell.gone()
}

/// A program that `( … & )` leaves behind is no part of the pipeline that the
/// subshell was, and holds nothing of it but what it was given.
#[test]
fn a_program_left_behind_holds_no_pipe() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    let shown = shell.shown(
        "( ./child -c 'read x <&9; echo go\"\"t=$x >&2' > /dev/null & echo pid=$! ) | cat; \
         echo sta''tus=$?",
    )?;
    assert!(shown.contains("status=0\r\n"), "{shown:?}");
    let left = shell.session()?;
    let named = |it: &(String, String, String)| shown.contains(&format!("pid={}\r\n", it.0));
    assert!(left.iter().any(named), "{shown:?} {left:?}");
    assert_eq!(shell.shown("jobs")?.trim(), "");
    let_on(&hold)?;
    shell.transcript.until(b"got=on\r\n");
    // The leader of the group goes with the last program of it.
    shell.gone()
}

impl Fixture {
    /// Wait until nothing is left of the session but the shell.
    fn gone(&self) -> Result<(), Box<dyn std::error::Error>> {
        let deadline = Instant::now() + PATIENCE;
        while !self.others()?.is_empty() {
            assert!(Instant::now() < deadline, "{:?}", self.session()?);
            std::thread::yield_now();
        }
        Ok(())
    }
}

/// `$!` in a job is the program itself, which `wait` there answers for.
#[test]
fn a_program_within_a_job_is_waited_for_by_its_pid() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    for line in [
        "( ./child -c 'exit 7' & wait $!; echo sta''tus=$? )",
        "( ./child -c 'exit 7' & wait %1; echo sta''tus=$? )",
        "( ./child -c 'while :; do :; done' & kill -TERM $!; wait $!; echo sta''tus=$(($? - 136)) )",
        "( ./child -c 'exit 7' & : & wait; echo sta''tus=$(($? + 7)) )",
    ] {
        let shown = shell.shown(line)?;
        assert!(shown.contains("status=7\r\n"), "{line}: {shown:?}");
    }
    Ok(())
}

/// Each operand of `kill` is signalled for itself, so one that cannot be leaves
/// the jobs beside it no other than they are.
#[test]
fn a_bad_operand_of_kill_hides_no_job() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    shell.shown("( read x <&9; echo go''t=$x ) &")?;
    for operands in ["%1 99999999", "99999999 %1", "%9 %1", "%1 %9"] {
        for (signal, state) in [("STOP", "Stopped"), ("CONT", "Running")] {
            let line = format!("kill -{signal} {operands}; echo sta''tus=$?; jobs");
            let shown = shell.shown(&line)?;
            assert!(shown.contains("status=1\r\n"), "{line}: {shown:?}");
            assert!(shown.contains(state), "{line}: {shown:?}");
        }
    }
    let shown = shell.shown("kill %1 99999999")?;
    shell.told(shown, "Terminated")?;
    Ok(())
}

/// A stage that ends takes back its own trap, and none that another stage has set
/// since.
#[test]
fn a_stage_that_ends_leaves_the_others_their_traps() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let first = shell.fifo("first")?;
    let second = shell.fifo("second")?;
    shell.shown("exec 8<> first 9<> second")?;
    shell.shown(
        "{ trap '' TERM; echo on; read x <&8; } | \
         { read y; trap '' HUP; read x <&9; echo go''t=$x; } &",
    )?;
    shell.at_rest()?;
    let_on(&first)?;
    shell.at_rest()?;
    let shown = shell.shown("kill -HUP %1; jobs")?;
    assert!(shown.contains("Running"), "{shown:?}");
    let_on(&second)?;
    shell.transcript.until(b"got=on\r\n");
    shell.told(String::new(), "Done")?;
    Ok(())
}

/// `kill -l` is asked about signals, and none of its operands is a job.
#[test]
fn kill_lists_signals_whatever_jobs_there_are() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    executable(&shell, "kill", b"#!./child\necho \"asked: $*\"\n", 0o755)?;
    shell.shown("exec 9<> hold; PATH=$PWD:$PATH")?;
    shell.shown("./child -c 'read x <&9; echo go\"\"t=$x' &")?;
    for option in ["-l", "-L", "--list", "-t", "--table"] {
        let shown = shell.shown(&format!("[ \"$(kill {option} $! %1)\" = \"asked: {option} $! %1\" ]; echo sta''tus=$?; kill {option} $! %1"))?;
        assert!(shown.contains("status=0\r\n"), "{option}: {shown:?}");
        assert!(shown.contains(&format!("asked: {option} ")), "{shown:?}");
        assert!(shown.contains(" %1\r\n"), "{option}: {shown:?}");
    }
    let_on(&hold)?;
    shell.transcript.until(b"got=on\r\n");
    Ok(())
}

/// What shares the group of a prompt goes on ignoring Ctrl-Z after `trap -`. The
/// prompt is a job itself: in the group of a session's leader the kernel stops
/// nothing.
#[test]
fn a_reset_trap_stops_nothing_of_the_prompts_own() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.shown("./child")?;
    for (typed, within) in [
        ("trap - TSTP", ""),
        ("trap '' TSTP; trap - TSTP", ""),
        (":", "trap - TSTP;"),
        (":", "trap '' TSTP; trap - TSTP;"),
        (":", ": \"$(trap - TSTP)\";"),
        ("trap '' TSTP", ": | { trap - TSTP;"),
        (":", "trap '' TSTP; : | { trap - TSTP;"),
    ] {
        shell.shown(typed)?;
        let end = if within.contains('{') { "; }" } else { "" };
        shell.say(&format!(
            "echo \"$({within} ./child -c 'echo REA\"\"DY >&2; read x < hold; echo go\"\"t'{end})\""
        ))?;
        let typed = format!("{typed}, {within}");
        shell.transcript.until(b"READY\r\n");
        shell.at_rest()?;
        shell.terminal.master().write_all(SUSPEND)?;
        shell.at_rest()?;
        assert!(!shell.others()?.contains('T'), "{typed}");
        let_on(&hold)?;
        shell.transcript.until(b"got\r\n");
        shell.prompt();
    }
    Ok(())
}

/// Only a job that still runs is waited for on the way out.
#[test]
fn leaving_waits_for_no_job_that_is_over() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    shell.shown("set -e")?;
    shell.say("( : ) & ./child -c 'read x <&9; echo le\"\"ft; exit 3'")?;
    // The program ends only once the job is over.
    shell.at_rest()?;
    let_on(&hold)?;
    let shown = shell.transcript.through(b"left\r\n");
    let mut shown = String::from_utf8_lossy(&shown).into_owned();
    shell.session.leaves()?;
    shown.push_str(&String::from_utf8_lossy(
        &shell.transcript.within(Duration::from_millis(200)),
    ));
    assert!(!shown.contains("Waiting"), "{shown:?}");
    Ok(())
}

/// `signal` for a process or, after a `-`, for a group, from outside the shell.
fn send(signal: &str, to: &str) -> Result<(), Box<dyn std::error::Error>> {
    let line = format!("kill -{signal} -- {to}");
    let sent = std::process::Command::new("/bin/sh")
        .args(["-c", &line])
        .status()?;
    sent.success().then_some(()).ok_or(line.into())
}

/// The leader of a job's group is a process that anybody can stop. A job whose
/// leader is stopped is a stopped one, and holds nobody up.
#[test]
fn a_stopped_leader_stops_its_job_and_not_the_shell() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let hold = shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    // Its last command ends while it is stopped.
    for (resume, news) in [
        ("fg; echo sta''tus=$?", "status=1\r\n"),
        ("bg", "Exit 1"),
        ("kill -CONT %1", "Exit 1"),
        ("kill %1", "Terminated"),
    ] {
        shell.shown("( ! read x <&9 ) &")?;
        // One stopped before it reads would leave the line to nobody.
        shell.at_rest()?;
        shell.shown("kill -STOP %1")?;
        let_on(&hold)?;
        shell.shown("while read -t 0 <&9; do :; done")?;
        shell.at_rest()?;
        assert!(shell.shown("jobs")?.contains("Stopped"), "{resume}");
        let shown = shell.shown(resume)?;
        shell.told(shown, news)?;
        assert_eq!(shell.shown("jobs")?.trim(), "", "{resume}");
    }
    // So does the program that its shell became, and which is killed.
    let last = "( exec ./child -c 'echo $$ > last; read x <&9' )";
    shell.shown(&format!("{last} & while [ ! -s last ]; do :; done"))?;
    shell.shown("kill -STOP %1")?;
    let last = std::fs::read_to_string(shell.directory.path().join("last"))?;
    send("KILL", last.trim())?;
    shell.at_rest()?;
    shell.shown("jobs")?;
    let shown = shell.shown("fg; echo sta''tus=$?")?;
    shell.told(shown, "status=137\r\n")?;
    shell.gone()?;
    let read = "( read x <&9; echo go''t=$x )";
    let program = "( ./child -c 'read x <&9; echo go\"\"t=$x'; : )";
    for (line, group) in [(read, ""), (read, "-"), (program, ""), (program, "-")] {
        // In front.
        shell.say(line)?;
        let leader = shell.job_group()?;
        shell.at_rest()?;
        send("STOP", &format!("{group}{leader}"))?;
        shell.prompt();
        assert!(shell.shown("jobs")?.contains("Stopped"), "{line} {group}");
        shell.say("fg")?;
        shell.job_group()?;
        shell.at_rest()?;
        let_on(&hold)?;
        shell.transcript.until(b"got=on\r\n");
        shell.prompt();
        // Behind, and then ended.
        shell.shown(&format!("{line} & echo $! > leader"))?;
        let leader = std::fs::read_to_string(shell.directory.path().join("leader"))?;
        shell.at_rest()?;
        send("STOP", &format!("{group}{}", leader.trim()))?;
        let deadline = Instant::now() + PATIENCE;
        while !shell.shown("jobs")?.contains("Stopped") {
            assert!(Instant::now() < deadline, "{line} {group}");
        }
        let shown = shell.shown("kill %1")?;
        shell.told(shown, "Terminated")?;
        shell.gone()?;
    }
    shell.shown(&format!("{read} & echo $! > leader"))?;
    let leader = std::fs::read_to_string(shell.directory.path().join("leader"))?;
    send("STOP", leader.trim())?;
    let deadline = Instant::now() + PATIENCE;
    while !states(leader.trim())?.contains('T') {
        assert!(Instant::now() < deadline, "the leader goes on");
        std::thread::yield_now();
    }
    // The first one warns.
    shell.shown("exit")?;
    shell.leaves()?;
    shell.gone()
}

/// A stopped leader reads nothing, and a job that has much to say to it goes on
/// without.
#[test]
fn a_leader_that_does_not_listen_blocks_nobody() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let talk = "( while :; do trap '' TERM; trap - TERM; done )";
    shell.shown(&format!("{talk} & echo $! > leader"))?;
    let leader = std::fs::read_to_string(shell.directory.path().join("leader"))?;
    send("STOP", leader.trim())?;
    // More than a pipe holds.
    std::thread::sleep(Duration::from_secs(2));
    shell.stopped(1)?;
    assert!(shell.shown("jobs")?.contains("Stopped"));
    shell.shown("bg")?;
    assert!(shell.shown("jobs")?.contains("Running"));
    let shown = shell.shown("kill -KILL %1")?;
    shell.told(shown, "Killed")?;
    Ok(())
}

/// Where the leader alone was killed, Ctrl-Z ends what is left of the job: there
/// is no job to stop any more, and nothing else would give the prompt back.
#[test]
fn a_job_without_its_leader_cannot_be_stopped() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    shell.say("( ./child -c 'read x <&9'; echo mis''sed )")?;
    let leader = shell.job_group()?;
    shell.at_rest()?;
    send("KILL", &leader)?;
    shell.at_rest()?;
    shell.key(SUSPEND)?;
    assert!(shell.shown("echo sta''tus=$?")?.contains("status=137"));
    shell.gone()
}

/// A program can be stopped between joining its job's group and becoming the
/// program, while the thread that starts it waits for that.
#[test]
fn a_stop_while_a_program_starts_stops_the_job() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let mut ways = [SUSPEND, b"STOP"].into_iter().cycle();
    shell.say("( while :; do ./child -c 'echo g\"\"o'; done )")?;
    // One that was on its way at the stop can still say so before the job goes on.
    let goes_on = b"go\r\ngo\r\n";
    for _ in 0..150 {
        // The job goes on, and is about to start the next.
        shell.transcript.until(goes_on);
        match ways.next() {
            Some(b"STOP") => send("STOP", &format!("-{}", shell.leader()?))?,
            _ => shell.terminal.master().write_all(SUSPEND)?,
        }
        shell.prompt();
        shell.say("fg")?;
        shell.transcript.until(b"; done )\r\n");
    }
    shell.transcript.until(goes_on);
    shell.key(SUSPEND)?;
    let shown = shell.shown("kill %1")?;
    shell.told(shown, "Terminated")?;
    shell.gone()
}

/// A signal from outside for the group of a job misses a program that has yet to
/// join it. That one ends all the same.
#[test]
fn a_program_that_joins_a_killed_job_ends() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    shell.fifo("hold")?;
    shell.shown("exec 9<> hold")?;
    for _ in 0..150 {
        shell.ready("{ echo REA''DY >&2; ./child -c 'read x <&9'; } | ./child -c 'read x <&9'")?;
        let group = shell.job_group()?;
        // Whoever is in it by now.
        send("TERM", &format!("-{group}"))?;
        shell.prompt();
    }
    shell.gone()
}

/// `wait` for all jobs takes the statuses with it, of those too that the prompt
/// has told of.
#[test]
fn a_wait_for_all_leaves_no_status() -> Result<(), Box<dyn std::error::Error>> {
    let mut shell = interactive(":")?;
    let shown = shell.shown("( exit 3 ) &")?;
    shell.told(shown, "Exit 3")?;
    let shown = shell.shown("wait; wait $!; echo sta''tus=$?")?;
    assert!(shown.contains("status=127\r\n"), "{shown:?}");
    Ok(())
}
