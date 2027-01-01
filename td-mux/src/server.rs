//! One PTY owner per task. No client operation waits on a keyboard writer or
//! leaves an output thread behind. A slow display holds one frame at most.
use crate::{
    runtime::{Directory, Endpoint},
    wire, Result,
};
use std::{
    ffi::OsString,
    fmt,
    io::{self, Read, Write},
    net::Shutdown,
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
    process::Child,
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError},
        Arc,
    },
    time::{Duration, Instant},
};
use td_alloc::Reservations;
use td_mux_core::{Grid, BLANK};
use td_pty::context::{self, Context, Title};
use td_pty::{ChildCommand, Input, Output, Pty};
use td_vt::vt::{Cell, Terminal};

pub fn command(admission: &impl Reservations, target: &str) -> Result<ChildCommand> {
    let mut arguments = Vec::<OsString>::new();
    let program = if target == "--here" {
        td_alloc::push_in(
            admission,
            &mut arguments,
            td_alloc::string_in(admission, "-i")?.into(),
        )?;
        "/bin/sh"
    } else {
        for word in ["shell", target] {
            td_alloc::push_in(
                admission,
                &mut arguments,
                td_alloc::string_in(admission, word)?.into(),
            )?;
        }
        "/bin/td-sandbox"
    };
    Ok(ChildCommand {
        program: td_alloc::string_in(admission, program)?.into(),
        arguments,
        leads_session: true,
    })
}

/// The session's `PATH`: the system's programs, then the account's own in
/// `~/.local/bin`, where user-installed tools put theirs. A home that is
/// `/`, not absolute, or holds a `:` that would split it into other entries,
/// adds none.
pub fn search_path(admission: &impl Reservations, home: &str) -> Result<String> {
    let mut path = td_alloc::string_in(admission, "/bin:/usr/bin")?;
    let home = home.trim_end_matches('/');
    if home.starts_with('/') && !home.contains(':') {
        for part in [":", home, "/.local/bin"] {
            td_alloc::push_str_in(admission, &mut path, part)?;
        }
    }
    Ok(path)
}

struct Shell(Child);
impl Drop for Shell {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct Session {
    shell: Shell,
    title: String,
    pty: Pty,
    model: Terminal,
    input: Arc<Input>,
    input_failed: bool,
    output: Receiver<Output>,
    shadow: Vec<Cell>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.input.close();
    }
}

impl Session {
    fn launch(
        admission: &impl Reservations,
        home: &Path,
        name: &str,
        target: &str,
        size: Grid,
    ) -> Result<Self> {
        let (rows, cols) = size.dimensions();
        let model =
            Terminal::new_in(admission, rows, cols).map_err(|_| "terminal storage refused")?;
        let shadow = td_alloc::filled_vec(admission, size.cells(), BLANK)?;
        let pty = Pty::open()?;
        Pty::resize(&pty, rows, cols)?;
        let cmd = command(admission, target)?;
        let home = home.to_str().ok_or("non-UTF-8 home")?;
        let path = search_path(admission, home)?;
        let inherited = crate::current_sandbox();
        let sandbox = if target == "--here" {
            inherited.as_deref()
        } else {
            Some(target)
        };
        let mut storage = [0; 65];
        let host = context::hostname(&mut storage);
        let labels = Context {
            ssh: false,
            mux: Some(name),
            sandbox,
        };
        let title = td_alloc::format_in(admission, format_args!("{host}{labels}"))
            .map_err(|_| "session title refused")?;
        let mut environment = td_alloc::copy_vec(
            admission,
            &[
                ("HOME", home),
                ("PATH", path.as_str()),
                ("TERM", "td-term"),
                ("TERMINFO", "/etc/terminfo"),
                ("COLORTERM", "truecolor"),
                ("LANG", "C.UTF-8"),
                (crate::INSIDE, name),
            ],
        )?;
        let directory = if target == "--here" {
            if let Some(name) = sandbox {
                td_alloc::push_in(admission, &mut environment, ("TD_SANDBOX", name))?;
            }
            Path::new(".")
        } else {
            Path::new(home)
        };
        let shell = Shell(td_pty::spawn(&cmd, &environment, directory, pty.peer()?)?);
        let input = Input::holding(MAX_WAITING);
        let (sender, output) = mpsc::sync_channel(td_pty::MAX_OUTPUT_CHUNKS);
        let _reader = td_pty::spawn_reader(
            pty.master().try_clone()?,
            sender,
            std::convert::identity,
            || {},
        )?;
        let _writer = td_pty::spawn_writer(pty.master().try_clone()?, Arc::clone(&input))?;
        Ok(Self {
            shell,
            title,
            pty,
            model,
            input,
            input_failed: false,
            output,
            shadow,
        })
    }

    fn set_grid(&mut self, admission: &impl Reservations, size: Grid) -> Result<()> {
        let (rows, cols) = size.dimensions();
        if (rows, cols) != (self.model.rows(), self.model.columns()) {
            let shadow = td_alloc::filled_vec(admission, size.cells(), BLANK)?;
            self.model
                .resize_in(admission, rows, cols)
                .map_err(|_| "terminal resize refused")?;
            self.shadow = shadow;
            Pty::resize(&self.pty, rows, cols)?;
        }
        Ok(())
    }

    fn feed(&mut self, data: &[u8]) {
        self.model.feed(data);
        let _ = self.model.take_clipboard_write();
        let mut missed = false;
        let result = self.model.drain_replies(|reply| {
            missed |= !Input::push(&self.input, reply)?;
            Ok::<_, String>(())
        });
        self.input_failed |= result.is_err();
        if missed {
            self.model.ring();
        }
    }
}

/// What may wait for a program that is not reading: the largest paste of a
/// td window, 1 MiB, and as much again typed or pasted behind it. The room
/// is taken as it fills and given up once it is read.
const MAX_WAITING: usize = 2 * 1024 * 1024;

// Even with a new truecolor rendition per cell the encoder needs <96 bytes
// per scalar including its UTF-8. Reserve the rest for row and mode changes.
fn frame_bytes(model: &Terminal) -> usize {
    model
        .columns()
        .saturating_mul(96)
        .saturating_add(256)
        .saturating_mul(model.rows())
        .saturating_add(16384)
}

struct Sink<'a, A> {
    admission: &'a A,
    out: &'a mut String,
    most: usize,
}
impl<A: Reservations> fmt::Write for Sink<'_, A> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() > self.most.saturating_sub(self.out.len()) {
            return Err(fmt::Error);
        }
        td_alloc::push_str_in(self.admission, self.out, s).map_err(|_| fmt::Error)
    }
}
pub struct Frame {
    text: String,
    offset: usize,
}
impl Frame {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            offset: 0,
        }
    }
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn paint(
        &mut self,
        admission: &impl Reservations,
        model: &Terminal,
        shadow: &mut [Cell],
        full: bool,
        back: usize,
    ) -> Result<()> {
        self.text.clear();
        self.offset = 0;
        let mut sink = Sink {
            admission,
            out: &mut self.text,
            most: frame_bytes(model),
        };
        td_mux_core::draw(&mut sink, model, shadow, full, back)
            .map_err(|_| "redraw buffer refused")?;
        Ok(())
    }

    fn send(&mut self, stream: &mut UnixStream) -> Result<()> {
        let remaining = self
            .text
            .as_bytes()
            .get(self.offset..)
            .ok_or("bad redraw offset")?;
        if remaining.is_empty() {
            return Ok(());
        }
        match stream.write(remaining) {
            Ok(0) => return Err("attachment closed".into()),
            Ok(n) => self.offset += n,
            Err(e) if stalled(&e) => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

fn stalled(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// A shell may already name this exact session. Keep the owner's prefix
/// for applications with their own titles and for a shell on another host.
fn window_title(prefix: &str, child: Option<&str>, remote: bool) -> Title {
    let ssh = if remote { " [ssh]" } else { "" };
    let child = child.unwrap_or_default();
    if let Some(tail) = child
        .strip_prefix(prefix)
        .filter(|s| s.is_empty() || s.starts_with(" · ") || s.starts_with(" [sandbox "))
    {
        Title::new(format_args!("{prefix}{ssh}{tail}"))
    } else if child.is_empty() {
        Title::new(format_args!("{prefix}{ssh}"))
    } else {
        Title::new(format_args!("{prefix}{ssh} · {child}"))
    }
}

struct Attachment {
    stream: UnixStream,
    titles: wire::Titles,
    shown: Option<Title>,
    packet: wire::Packet,
    frame: Frame,
    next_paint: Instant,
    dirty: bool,
    full: bool,
    back: usize,
    blocked: Option<Instant>,
}

impl Drop for Attachment {
    fn drop(&mut self) {
        // The initial attachment also has a descriptor on the owner's stdin.
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl Attachment {
    fn open(stream: UnixStream, titles: wire::Titles) -> Result<Self> {
        let mut current = Self {
            stream,
            titles,
            shown: None,
            packet: wire::Packet::new(),
            frame: Frame::new(),
            next_paint: Instant::now(),
            dirty: true,
            full: true,
            back: 0,
            blocked: None,
        };
        current.stream.set_nonblocking(true)?;
        current.stream.write_all(b"+")?;
        Ok(current)
    }

    fn poll(&mut self, admission: &impl Reservations, session: &mut Session) -> Result<()> {
        for _ in 0..32 {
            let remaining = self.packet.remaining()?;
            if !remaining.is_empty() {
                match self.stream.read(remaining) {
                    Ok(0) => return Err("attachment ended".into()),
                    Ok(n) => self.packet.used += n,
                    Err(e) if stalled(&e) => break,
                    Err(e) => return Err(e.into()),
                }
                continue;
            }
            let [kind, _, _] = self.packet.header;
            let data = self
                .packet
                .data
                .get(..self.packet.length()?)
                .ok_or("bad packet")?;
            let page = session.model.rows().saturating_sub(1).max(1);
            match (kind, data) {
                (b'K', bytes) if !bytes.is_empty() => {
                    let Ok(accepted) = Input::push(&session.input, bytes) else {
                        session.input_failed = true;
                        break;
                    };
                    if !accepted {
                        if self.blocked.get_or_insert_with(Instant::now).elapsed()
                            >= Duration::from_secs(3)
                        {
                            return Err("keyboard queue stalled".into());
                        }
                        break;
                    }
                    self.blocked = None;
                    if self.back > 0 {
                        self.back = 0;
                        self.dirty = true;
                    }
                }
                (b'G', &[a, b, c, d]) => {
                    let size = Grid::decode([a, b, c, d]).ok_or("bad grid")?;
                    session.set_grid(admission, size)?;
                    self.back = 0;
                    self.full = true;
                    self.dirty = true;
                }
                (b'U', []) => {
                    self.back = (self.back + page).min(session.model.history_lines());
                    self.dirty = true;
                }
                (b'N', []) => {
                    self.back = self.back.saturating_sub(page);
                    self.dirty = true;
                }
                (b'R', []) => {
                    self.full = true;
                    self.dirty = true;
                }
                _ => return Err("bad control".into()),
            }
            self.packet.used = 0;
        }
        self.paint(admission, session, false)?;
        self.frame.send(&mut self.stream)
    }

    fn paint(
        &mut self,
        admission: &impl Reservations,
        session: &mut Session,
        finish: bool,
    ) -> Result<()> {
        if self.frame.offset == self.frame.text.len()
            && self.dirty
            && (finish || Instant::now() >= self.next_paint)
        {
            self.frame.paint(
                admission,
                &session.model,
                &mut session.shadow,
                self.full,
                self.back,
            )?;
            if self.titles != wire::Titles::Off {
                let title = window_title(
                    &session.title,
                    session.model.title(),
                    self.titles == wire::Titles::Ssh,
                );
                if self.full || self.shown.as_ref().map(Title::sequence) != Some(title.sequence()) {
                    td_alloc::push_str_in(admission, &mut self.frame.text, title.sequence())?;
                    self.shown = Some(title);
                }
            }
            if session.model.take_bell() {
                td_alloc::push_str_in(admission, &mut self.frame.text, "\x07")?;
            }
            self.dirty = false;
            self.full = false;
            self.next_paint = Instant::now() + Duration::from_millis(33);
        }
        Ok(())
    }

    fn drain(&mut self, deadline: Instant) -> Result<()> {
        while self.frame.offset != self.frame.text.len() {
            if Instant::now() >= deadline {
                return Err("display drain timed out".into());
            }
            let offset = self.frame.offset;
            self.frame.send(&mut self.stream)?;
            if self.frame.offset == offset {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    }

    fn finish(
        &mut self,
        admission: &impl Reservations,
        session: &mut Session,
        status: u8,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(750);
        self.drain(deadline)?;
        self.paint(admission, session, true)?;
        self.drain(deadline)?;
        self.stream.set_nonblocking(false)?;
        self.stream
            .set_write_timeout(Some(Duration::from_millis(200)))?;
        self.stream.write_all(&[status])?;
        Ok(())
    }
}

fn end(
    admission: &impl Reservations,
    session: &mut Session,
    client: &mut Option<Attachment>,
    status: u8,
) {
    if let Some(mut current) = client.take() {
        let _ = current.finish(admission, session, status);
    }
}

fn request(
    admission: &impl Reservations,
    mut stream: UnixStream,
    session: &mut Session,
    client: &mut Option<Attachment>,
) -> Result<Option<UnixStream>> {
    match wire::receive(&mut stream, Duration::from_millis(100))? {
        (b'A', Some(_), _) if client.is_some() => stream.write_all(b"B")?,
        (b'A' | b'T', Some(size), titles) => {
            // Only `T` finds one here. It is told, so that its command ends.
            end(admission, session, client, wire::TAKEN);
            session.set_grid(admission, size)?;
            *client = Some(Attachment::open(stream, titles)?);
        }
        (b'L', None, _) => stream.write_all(if client.is_some() { b"A" } else { b"D" })?,
        (b'D', None, _) => {
            end(admission, session, client, wire::DONE);
            stream.write_all(b"+")?;
        }
        (b'S', None, _) => return Ok(Some(stream)),
        _ => return Err("unknown request".into()),
    }
    Ok(None)
}

fn run(
    admission: &impl Reservations,
    endpoint: Endpoint,
    mut session: Session,
    mut client: Option<Attachment>,
) -> Result<()> {
    let mut drain = None;
    let mut ended = false;
    let mut failed = false;
    loop {
        if !session.input_failed && !ended {
            if let Some(current) = client.as_mut() {
                if current.poll(admission, &mut session).is_err() {
                    client = None;
                }
            }
        }
        for _ in 0..4 {
            let stream = match endpoint.listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if stalled(&error) => break,
                Err(error) => return Err(error.into()),
            };
            if let Ok(Some(mut stop)) = request(admission, stream, &mut session, &mut client) {
                end(admission, &mut session, &mut client, wire::DONE);
                drop(session);
                drop(endpoint);
                stop.write_all(b"+")?;
                return Ok(());
            }
        }
        let exited = session.shell.0.try_wait()?;
        if session.input_failed || ended || exited.is_some() {
            // A descendant can keep the slave open after the shell exits.
            let since = drain.get_or_insert_with(Instant::now);
            if (ended && exited.is_some()) || since.elapsed() >= Duration::from_millis(500) {
                let ok = !failed && exited.is_some_and(|status| status.success());
                end(
                    admission,
                    &mut session,
                    &mut client,
                    if ok { wire::DONE } else { wire::FAILED },
                );
                return Ok(());
            }
        }
        let wait = if client.is_some() {
            Duration::from_millis(15)
        } else {
            Duration::from_millis(75)
        };
        if ended {
            std::thread::sleep(wait);
            continue;
        }
        // Limit each turn so continuous output cannot starve input or controls.
        for i in 0..16 {
            match session
                .output
                .recv_timeout(if i == 0 { wait } else { Duration::ZERO })
            {
                Ok(Output::Bytes(bytes)) => {
                    let before = session.model.history_pushed();
                    session.feed(&bytes);
                    if let Some(current) = client.as_mut() {
                        if current.back > 0 {
                            let growth = session.model.history_pushed().saturating_sub(before);
                            current.back = current
                                .back
                                .saturating_add(growth as usize)
                                .min(session.model.history_lines());
                        }
                        current.dirty = true;
                    }
                }
                Ok(Output::Ended(result)) => {
                    failed = result.is_err();
                    ended = true;
                    break;
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Err("lost PTY reader".into()),
            }
        }
    }
}

pub fn start(admission: &impl Reservations, name: &str, target: &str) -> Result<()> {
    let mut initial = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    initial.peer_addr()?;
    let (b'A', Some(size), titles) = wire::receive(&mut initial, Duration::from_secs(6))? else {
        return Err("missing initial grid".into());
    };
    let dir = Directory::open(name).inspect_err(|e| {
        wire::refuse(
            &mut initial,
            e,
            "check home and private ~/.td-mux permissions",
        )
    })?;
    let endpoint = dir.bind(name).inspect_err(|e| {
        wire::refuse(&mut initial, e, "cannot reserve task socket in ~/.td-mux")
    })?;
    let session = Session::launch(admission, &dir.home, name, target, size).inspect_err(|e| {
        wire::refuse(
            &mut initial,
            e,
            "cannot start terminal (check workspace, devpts and shell)",
        )
    })?;
    // Even if the initiating SSH connection vanished after the launch, the
    // operator can find the task with list and attach to the original shell.
    run(
        admission,
        endpoint,
        session,
        Attachment::open(initial, titles).ok(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn keep_one_session_prefix_and_only_title_text_from_the_child() {
        let prefix = "box [mux build] [sandbox tools]";
        for (child, expected) in [
            (None, ""),
            (Some(prefix), ""),
            (
                Some("box [mux build] [sandbox tools] · sh · ~"),
                " · sh · ~",
            ),
            (
                Some("remote [ssh] · make · ~/td"),
                " · remote [ssh] · make · ~/td",
            ),
            (Some("x\x00\x01\x02\x07\x1b]52;"), " · x     ]52;"),
        ] {
            assert_eq!(
                window_title(prefix, child, false).sequence(),
                format!("\x1b]2;{prefix}{expected}\x07"),
            );
        }
    }

    #[test]
    fn shell_has_only_fixed_launcher_arguments_and_admits_storage_before_spawn() {
        for target in ["--here", "work"] {
            assert!(command(&Alloc::new(0), target).is_err());
            let admission = Alloc::UNLIMITED;
            let cmd = command(&admission, target).unwrap();
            assert!(cmd.leads_session);
            if target == "--here" {
                assert_eq!(cmd.program, Path::new("/bin/sh"));
                assert_eq!(cmd.arguments, ["-i"]);
            } else {
                assert_eq!(cmd.program, Path::new("/bin/td-sandbox"));
                assert_eq!(cmd.arguments, ["shell", target]);
            }
        }
    }

    #[test]
    fn the_search_path_ends_in_the_accounts_own_programs() {
        let admission = Alloc::UNLIMITED;
        assert_eq!(
            search_path(&admission, "/home/ada").unwrap(),
            "/bin:/usr/bin:/home/ada/.local/bin"
        );
        assert_eq!(
            search_path(&admission, "/home/a:b").unwrap(),
            "/bin:/usr/bin"
        );
        assert_eq!(
            search_path(&admission, "/home/ada/").unwrap(),
            "/bin:/usr/bin:/home/ada/.local/bin"
        );
        for home in ["", "/", "home/ada"] {
            assert_eq!(search_path(&admission, home).unwrap(), "/bin:/usr/bin");
        }
        assert!(search_path(&Alloc::new(0), "/home/ada").is_err());
    }

    #[test]
    fn rejected_redraw_never_enters_the_stream_and_new_clients_fully_redraw() {
        let mut model = Terminal::new(2, 6).unwrap();
        model.feed(b"latest");
        let mut frame = Frame::new();
        let mut shadow = [BLANK; 12];
        assert!(frame
            .paint(&Alloc::new(0), &model, &mut shadow, true, 0)
            .is_err());
        let admission = Alloc::UNLIMITED;
        frame
            .paint(&admission, &model, &mut shadow, true, 0)
            .unwrap();
        assert!(frame.text().contains("latest"));
    }

    #[test]
    fn grid_change_updates_both_kernel_and_model() {
        let home = td_fs::TempDir::new("mux-grid").unwrap();
        let admission = Alloc::UNLIMITED;
        let mut task =
            Session::launch(&admission, home.path(), "work", "--here", Grid::new(24, 80)).unwrap();
        let grid = Grid::new(32, 108);
        assert!(task.set_grid(&Alloc::new(0), grid).is_err());
        assert_eq!(task.model.rows(), 24);
        assert_eq!(task.pty.window().unwrap().columns, 80);
        task.set_grid(&admission, grid).unwrap();
        let win = task.pty.window().unwrap();
        assert_eq!((win.rows, win.columns), (32, 108));
        assert_eq!((task.model.rows(), task.model.columns()), grid.dimensions());
        // Each larger than any grid before it, and drawn to its last cell.
        let upright = Grid::new(320, 420);
        task.set_grid(&admission, upright).unwrap();
        assert_eq!(task.shadow.len(), upright.cells());
        task.feed(b"\x1b[320;418Hend");
        let mut frame = Frame::new();
        frame
            .paint(&admission, &task.model, &mut task.shadow, true, 0)
            .unwrap();
        assert!(frame.text().contains("end"));
    }

    /// A program that reads nothing, `sleep` say, takes the largest paste
    /// without the viewer being cut off.
    #[test]
    fn the_largest_paste_waits_for_a_program_that_does_not_read() {
        let input = Input::holding(MAX_WAITING);
        let chunk = [b'x'; 4096];
        // Two of 1 MiB, and nothing past them.
        for _ in 0..512 {
            assert!(input.push(&chunk).unwrap());
        }
        assert!(!input.push(b"x").unwrap());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod pressure {
    use super::*;
    #[test]
    fn status_follows_backpressured_frame_and_final_dirty_rows() {
        let home = td_fs::TempDir::new("mux-drain").unwrap();
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut task =
            Session::launch(&admission, home.path(), "work", "--here", Grid::new(24, 80)).unwrap();
        task.feed(b"parting");
        let (stream, mut observer) = UnixStream::pair().unwrap();
        let mut view = Attachment::open(stream, wire::Titles::Off).unwrap();
        view.frame.text = "x".repeat(2 * 1024 * 1024);
        view.frame.send(&mut view.stream).unwrap();
        view.next_paint = Instant::now() + Duration::from_secs(10);
        let observer = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            std::thread::sleep(Duration::from_millis(50));
            observer.read_to_end(&mut bytes).unwrap();
            bytes
        });
        end(&admission, &mut task, &mut Some(view), wire::DONE);
        let bytes = observer.join().unwrap();
        assert_eq!(bytes.first(), Some(&b'+'));
        assert_eq!(
            bytes.iter().skip(1).take_while(|&&b| b == b'x').count(),
            2 * 1024 * 1024
        );
        assert!(bytes.windows(7).any(|s| s == b"parting"));
        assert_eq!(bytes.last(), Some(&wire::DONE));
    }
}
