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
    _session: Session,
    directory: td_fs::TempDir,
}

/// `setup` runs in a shell that then becomes the interactive one.
fn interactive(setup: &str) -> Result<Fixture, Box<dyn std::error::Error>> {
    let directory = td_fs::TempDir::new("td-sh-job-control")?;
    let shell = Path::new(env!("CARGO_BIN_EXE_td-sh"));
    std::os::unix::fs::symlink(shell, directory.path().join("child"))?;
    let terminal = pty::Pty::open()?;
    let session = Session(pty::spawn(
        &pty::ChildCommand {
            program: shell.into(),
            arguments: vec!["-c".into(), format!("{setup}; exec ./child").into()],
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
        _session: session,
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
        // Exactly the descriptors asked for: neither gate nor listing.
        (
            "./child -c 'echo /proc/self/fd/*'",
            "/proc/self/fd/0 /proc/self/fd/1 /proc/self/fd/2\r\n",
            0,
        ),
        (
            "./child -c 'echo /proc/self/fd/*' 7<orphan 3<&-",
            "/proc/self/fd/0 /proc/self/fd/1 /proc/self/fd/2 /proc/self/fd/7\r\n",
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
        _session,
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
