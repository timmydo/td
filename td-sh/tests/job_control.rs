#![forbid(unsafe_code)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Child;
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};
use td_pty as pty;

/// Ctrl-Z, the line discipline's default VSUSP character.
const SUSPEND: &[u8] = &[0x1a];
/// Ctrl-C, its default VINTR character.
const INTERRUPT: &[u8] = &[0x03];
/// Ctrl-\, its default VQUIT character.
const QUIT: &[u8] = &[0x1c];

struct Session(Child);

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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

    /// The output up to and including `marker`.
    fn through(&mut self, marker: &[u8]) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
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
    let session = Session(pty::spawn(
        &pty::ChildCommand {
            program: shell.into(),
            arguments: vec!["-c".into(), format!("{setup}; {start}").into()],
            leads_session: true,
        },
        &[("PS1", "PROMPT "), ("HISTFILE", "")],
        directory.path(),
        terminal.peer()?,
    )?);
    let (send, output) = sync_channel(32);
    let _reader = pty::spawn_reader(terminal.master().try_clone()?, send, |o| o, || {})?;
    let mut transcript = Transcript {
        output,
        pending: vec![],
    };
    transcript.until(b"PROMPT ");
    Ok(Fixture {
        transcript,
        terminal,
        session,
        directory,
    })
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
        let deadline = Instant::now() + Duration::from_secs(5);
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
    // Wait for the shell to collect the exit after the child's final write.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        input.write_all(b"jobs > states; echo lis''ted\n")?;
        transcript.until(b"listed\r\n");
        if std::fs::read_to_string(directory.path().join("states"))?.contains("Done") {
            break;
        }
        assert!(Instant::now() < deadline, "the second job did not finish");
    }
    // Keep the newer exit status listed while the older group is still alive.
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
            shell.interrupted("echo REA''DY; while :; do :; done")?;
            shell.say("exit $((inner + 2))")?;
            shell.transcript.until(b"after=3\r\n");
            shell.transcript.until(b"PROMPT ");
        }
    }
    Ok(())
}

/// The first thread of a shell waits for the one that runs it, and leaves the
/// keys to that one: SIGINT, SIGQUIT and SIGTSTP. With the first thread free to
/// take them, the interrupt a nested shell has answered could be counted only
/// after that shell had ended.
#[test]
fn the_shells_own_thread_takes_the_keys() -> Result<(), Box<dyn std::error::Error>> {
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
    // SIGINT, SIGQUIT and SIGTSTP, beside whatever the test was started with.
    let keys = 0x8_0006;
    assert_eq!(own & keys, keys, "{shown:?}");
    assert_eq!(others, [own & !keys], "{shown:?}");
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
    shell.say("PS1='LOG''IN ' HOME=$PWD exec ./child -l")?;
    let writer = std::fs::OpenOptions::new().write(true).open(profile)?;
    shell.terminal.master().write_all(INTERRUPT)?;
    shell.transcript.until(b"LOGIN ");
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
    let mut shell = started(":", "exec ./child")?;
    shell.fifo("hold")?;
    shell.say("trap 'echo BY''E' EXIT; { : < hold; } & exit")?;
    shell.transcript.until(b"BYE\r\n");
    shell.terminal.master().write_all(INTERRUPT)?;
    assert_eq!(shell.session.0.wait()?.signal(), Some(2));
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
    assert_eq!(shell.session.0.wait()?.signal(), Some(2));
    Ok(())
}

impl Fixture {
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
