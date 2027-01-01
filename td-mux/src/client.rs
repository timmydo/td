use crate::{runtime::Directory, wire, Error, Result};
use std::{
    env,
    fs::File,
    io::{self, IsTerminal, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Command, Stdio},
    time::Duration,
};
use td_mux_core::{Action, Grid, Keys};
use td_pty::{RelayTerminal, WindowSize};

fn titles() -> wire::Titles {
    if env::var_os("TERM").as_deref() != Some("td-term".as_ref()) {
        wire::Titles::Off
    } else if td_pty::context::via_ssh(env::var_os) {
        wire::Titles::Ssh
    } else {
        wire::Titles::Local
    }
}

fn terminal() -> Result<File> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("a terminal is required (ssh -t)".into());
    }
    Ok(File::from(io::stdin().as_fd().try_clone_to_owned()?))
}

pub fn start(name: &str, target: &str) -> Result<()> {
    let tty = terminal()?;
    let (stream, peer) = UnixStream::pair()?;
    // No inherited SSH pipes, foreground group, or blocked relay signals.
    let mut owner = Command::new("/proc/self/exe");
    owner.env_clear();
    if target == "--here" {
        if let Some(name) = crate::current_sandbox() {
            owner.env("TD_SANDBOX", name);
        }
    }
    let mut child = owner
        .args(["--serve", name, target])
        .current_dir(if target == "--here" { "." } else { "/" })
        .env("HOME", env::var_os("HOME").ok_or("HOME is unset")?)
        .process_group(0)
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let outcome = relay(tty, name, |size| {
        ask(stream, titles().operation(b'A'), size)
    });
    let _ = child.try_wait();
    outcome
}

pub fn attach(name: &str, stream: UnixStream) -> Result<()> {
    relay(terminal()?, name, |size| {
        ask_terminal(name, stream, b'A', size)
    })
}

/// Its display would draw itself, with no terminal left to stop it from.
fn outside(name: &str) -> Result<()> {
    if env::var_os(crate::INSIDE).is_some_and(|inside| inside == name) {
        return Err("this terminal is inside that session".into());
    }
    Ok(())
}

/// Whether there is no session, as against one that could not be entered.
fn none(outcome: &Result<()>) -> bool {
    matches!(outcome, Err(Error::System(e)) if matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ))
}

/// Enters the session, from whichever terminal has it. It starts none.
pub fn enter(name: &str) -> Result<()> {
    outside(name)?;
    let outcome = relay(terminal()?, name, |size| take(name, size));
    if none(&outcome) {
        return Err(
            "there is no session of that name here: `td-mux list` shows those there are".into(),
        );
    }
    outcome
}

/// Enters the session, from whichever terminal has it, or starts it.
pub fn open(name: &str, target: &str) -> Result<()> {
    outside(name)?;
    // It can end, or another terminal start it, between the two.
    for _ in 0..3 {
        let entered = relay(terminal()?, name, |size| take(name, size));
        if !none(&entered) {
            return entered;
        }
        match start(name, target) {
            Err(Error::Refusal(why)) if why.trim_ascii_end() == wire::EXISTS.as_bytes() => {}
            other => return other,
        }
    }
    Err("the session keeps ending, try again".into())
}

type Opening = (UnixStream, u8);

fn ask(mut stream: UnixStream, kind: u8, size: Grid) -> Result<Opening> {
    let code = wire::request(&mut stream, kind, Some(size))?;
    Ok((stream, code))
}

/// Old owners close an unknown request without changing the attachment.
fn ask_terminal(name: &str, stream: UnixStream, kind: u8, size: Grid) -> Result<Opening> {
    let operation = titles().operation(kind);
    match ask(stream, operation, size) {
        Err(Error::System(e)) if operation != kind && e.kind() == io::ErrorKind::UnexpectedEof => {
            ask(Directory::open(name)?.dial(name)?, kind, size)
        }
        other => other,
    }
}

/// The owner is the td-mux that started the session, and one from before this
/// request hangs up on it: that one is asked to release the other terminal first.
fn take(name: &str, size: Grid) -> Result<Opening> {
    let dial = || Directory::open(name)?.dial(name);
    match ask_terminal(name, dial()?, b'T', size) {
        Err(Error::System(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
            wire::control(dial()?, b'D')?;
            ask(dial()?, b'A', size)
        }
        other => other,
    }
}

/// A non-PTY forced command. Only forward bytes after the owner has
/// accepted an attachment, never during its control handshake.
pub fn console() -> Result<()> {
    use std::net::Shutdown;
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut header = [0; 2];
    input.read_exact(&mut header)?;
    let [1, len] = header else {
        return Err("unsupported console version".into());
    };
    if len == 0 {
        Directory::open("x")?.list()?;
        io::stdout().flush()?;
        output.write_all(&[wire::DONE])?;
        return Ok(());
    }
    let mut name = [0; 32];
    let name = name.get_mut(..usize::from(len)).ok_or("bad task")?;
    input.read_exact(name)?;
    let name = std::str::from_utf8(name)
        .ok()
        .filter(|s| td_mux_core::task(s))
        .ok_or("bad task")?;
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let grid = Grid::decode(size).ok_or("bad grid")?;
    let mut owner = Directory::open(name)?.dial(name)?;
    let code = wire::request(&mut owner, b'A', Some(grid))?;
    output.write_all(&[code])?;
    if code != b'+' {
        return Err("attachment refused".into());
    }
    owner.set_read_timeout(None)?;
    let mut keyboard = owner.try_clone()?;
    // The process exits with the display even if SSH still has stdin open.
    std::thread::Builder::new().spawn(move || {
        let _ = console_input(&mut input, &mut keyboard);
        let _ = keyboard.shutdown(Shutdown::Both);
    })?;
    Ok(forward(&mut owner, &mut output)?)
}

fn console_input(input: &mut impl Read, owner: &mut UnixStream) -> Result<()> {
    let mut keys = Keys::default();
    let mut packet = wire::Packet::new();
    loop {
        input.read_exact(&mut packet.header)?;
        let [kind, _, _] = packet.header;
        let n = packet.length()?;
        let bytes = packet.data.get_mut(..n).ok_or("bad packet")?;
        input.read_exact(bytes)?;
        match (kind, n) {
            (b'K', 1..) => {
                if !keyboard(&mut keys, owner, bytes)? {
                    return Ok(());
                }
            }
            (b'G', 4) | (b'R' | b'U' | b'N', 0) => wire::send(owner, kind, bytes)?,
            _ => return Err("bad console event".into()),
        }
    }
}

fn keyboard(keys: &mut Keys, stream: &mut UnixStream, bytes: &[u8]) -> Result<bool> {
    keys.handle(bytes, |event| match event {
        Action::Send(data) => wire::send(stream, b'K', data),
        Action::Redraw => wire::send(stream, b'R', &[]),
        Action::Older => wire::send(stream, b'U', &[]),
        Action::Newer => wire::send(stream, b'N', &[]),
    })
}

fn forward(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    let mut buffer = [0; 16384];
    loop {
        let n = match input.read(&mut buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(());
        }
        output.write_all(buffer.get(..n).ok_or(io::ErrorKind::InvalidData)?)?;
    }
}

fn grid(size: WindowSize) -> Grid {
    Grid::new(size.rows, size.columns)
}

fn relay(tty: File, name: &str, opening: impl FnOnce(Grid) -> Result<Opening>) -> Result<()> {
    use std::{net::Shutdown, thread, time::Instant};
    let mut raw = RelayTerminal::enter(tty)?;
    let initial = grid(raw.window()?);
    let mut stream = match opening(initial)? {
        (stream, b'+') => stream,
        (_, b'B') => return Err("already attached (use detach TASK to release it)".into()),
        _ => return Err("cannot start terminal (check workspace and shell)".into()),
    };
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let reader = stream.try_clone()?;
    // The relay guards this thread's signal mask. The independent display
    // inherits it and can echo immediately even while a key read sleeps.
    let viewer = thread::Builder::new().spawn(move || display(reader))?;
    let keyboard = input(&mut raw, &mut stream, initial, || viewer.is_finished());
    // Allow pending status to arrive, then wake the viewer locally even
    // when the owner is waiting for space in the PTY keyboard queue.
    for (how, millis) in [(Shutdown::Write, 150), (Shutdown::Both, 1000)] {
        let _ = stream.shutdown(how);
        let deadline = Instant::now() + Duration::from_millis(millis);
        while !viewer.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if viewer.is_finished() {
            break;
        }
    }
    if !viewer.is_finished() {
        raw.restore()?;
        return Err("display stalled, use attach to reconnect".into());
    }
    let status = thread::JoinHandle::join(viewer).map_err(|_| "display failed")?;
    raw.restore()?;
    match status? {
        Some(wire::DONE) => Ok(()),
        // An end, not a failure: what ran this must not take the session back.
        Some(wire::TAKEN) => {
            let _ = writeln!(
                io::stderr(),
                "td-mux: {name} was opened on another terminal, so this one has left it."
            );
            Ok(())
        }
        Some(wire::FAILED) => Err(
            "shell or workspace exited unsuccessfully (check the profile with td-sandbox inspect)"
                .into(),
        ),
        _ if keyboard? => Ok(()),
        _ => Err("lost terminal connection".into()),
    }
}

fn display(mut stream: UnixStream) -> Result<Option<u8>> {
    let mut out = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let result = draw_stream(&mut stream, &mut out);
    out.write_all(td_mux_core::LEAVE.as_bytes())?;
    if titles() != wire::Titles::Off {
        out.write_all(b"\x1b]2;\x07")?;
    }
    result
}

fn draw_stream(stream: &mut UnixStream, out: &mut File) -> Result<Option<u8>> {
    out.write_all(td_mux_core::ENTER.as_bytes())?;
    let mut frame = [0; 16384];
    loop {
        let n = match stream.read(&mut frame) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        let bytes = frame.get(..n).ok_or("bad frame length")?;
        if let Some((&status @ (wire::DONE | wire::FAILED | wire::TAKEN), last)) =
            bytes.split_last()
        {
            out.write_all(last)?;
            return Ok(Some(status));
        }
        out.write_all(bytes)?;
    }
}

/// True denotes an explicit local detach. Otherwise expect a remote status.
fn input(
    raw: &mut RelayTerminal,
    stream: &mut UnixStream,
    mut size: Grid,
    finished: impl Fn() -> bool,
) -> Result<bool> {
    let mut keys = Keys::default();
    let mut input = [0; wire::CAP];
    while !finished() {
        if raw.signal()?.is_some() {
            return Ok(true);
        }
        let current = grid(raw.window()?);
        if current != size {
            wire::send(stream, b'G', &current.encode())?;
            size = current;
        }
        let count = match raw.read(&mut input) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if !keyboard(
            &mut keys,
            stream,
            input.get(..count).ok_or("bad terminal read")?,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}
