use crate::{diagnostic, transport};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::Duration;
use td_desktop_protocol::{Output, Position, Reply, Request};
use td_remote::{Host, Link, RemoteProgram};
use td_ui::client::{self, App, Client, ClipboardEvent, Handled, KeyboardEvent};
use td_ui::clipboard::{Incoming, Outgoing, OwnedText};
use td_ui::pointer::Event as Pointer;
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Object {
    ScaleManager,
    FractionalScale,
    Viewporter,
    Viewport,
}
impl client::Tag for Object {
    fn retired(self) -> bool {
        false
    }
}
use td_ui::wire::{Cursor, Message};

type Result<T> = std::result::Result<T, String>;

use std::os::unix::net::UnixStream;
#[derive(Clone, Copy, PartialEq)]
enum Agent {
    Other,
    Submit,
    Poll,
}
struct ReturnPath {
    stream: UnixStream,
    next: Option<u64>,
}
struct Command {
    bytes: Vec<u8>,
    copy: Option<u32>,
    voice: Agent,
}
enum Update {
    Connected(Link),
    Prompt(u8, Vec<u8>, Option<UnixStream>),
    Reply(u32, Option<u32>, Agent, Vec<u8>),
    End(String),
}

fn prompt_for_host(version: u32, mode: u8, data: &[u8]) -> Option<Request<'_>> {
    let extended = version >= 9;
    let (words, clip) = match mode {
        3 => data.split_at_checked(td_desktop_protocol::MAX_PROMPT)?,
        1 => (&[][..], data),
        _ => return (extended || data.len() <= 256).then_some(Request::Prompt(data)),
    };
    if !extended && clip.len() > 384000 {
        return None;
    }
    if mode == 3 && version >= td_desktop_protocol::CAPTION_VERSION {
        if extended {
            return Some(Request::Spoken(words, clip));
        }
        let (short, tail) = words.split_at_checked(512)?;
        if tail.iter().all(|b| *b == 0) {
            return Some(Request::Spoken(short, clip));
        }
    }
    Some(Request::Voice(clip))
}

// One local compositor submission per connection. The SSH peer never
// requests a recording and receives no microphone handle.
fn listen_voice(updates: td_alloc::BudgetShared<SyncSender<Update>>) -> Option<()> {
    use std::io::{Read, Write};
    let endpoint = std::path::Path::new("/run/td-compositor/1000/agent-picture");
    loop {
        let mut stream =
            td_fs::unix_connect_until(endpoint, std::time::Instant::now() + Duration::from_secs(1))
                .ok()?;
        stream.write_all(&[10]).ok()?;
        let mut header = [0; 5];
        stream.read_exact(&mut header).ok()?;
        let [flags, a, b, c, d] = header;
        let mode = flags & 127;
        let len = u32::from_be_bytes([a, b, c, d]) as usize;
        if !matches!(mode, 1..=4)
            || (mode == 3
                && !td_desktop_protocol::valid_voice(
                    len.saturating_sub(td_desktop_protocol::MAX_PROMPT),
                ))
            || (mode == 1 && !td_desktop_protocol::valid_voice(len))
            || (matches!(mode, 2 | 4) && !(1..=td_desktop_protocol::MAX_PROMPT).contains(&len))
        {
            return None;
        }
        let mut pcm = td_alloc::filled_vec(updates.budget(), len, 0u8).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(4))).ok()?;
        stream.read_exact(&mut pcm).ok()?;
        stream.set_nonblocking(true).ok()?;
        updates
            .send(Update::Prompt(
                mode,
                pcm,
                (flags & 128 != 0).then_some(stream),
            ))
            .ok()?;
    }
}

fn connect(
    host: Host,
    updates: &td_alloc::BudgetShared<SyncSender<Update>>,
    display: Receiver<Command>,
    control: Receiver<Command>,
) -> Result<()> {
    let mut link = Link::ssh_accepting_versions(
        &host,
        &RemoteProgram::parse("/bin/td-desktop")?,
        &["--serve"],
        transport::options(),
        &[
            td_desktop_protocol::NATIVE_VERSION,
            td_desktop_protocol::SIZED_VERSION,
            td_desktop_protocol::VOICE_VERSION,
            td_desktop_protocol::PROMPT_VERSION,
            td_desktop_protocol::CAPTION_VERSION,
            td_desktop_protocol::RETURN_VERSION,
            td_desktop_protocol::HISTORY_VERSION,
        ],
    )
    .map_err(diagnostic)?;
    for (channel, commands) in [(transport::DISPLAY, display), (transport::CONTROL, control)] {
        let sender = link.sender();
        let inbox = link
            .take_inbox(channel)
            .ok_or_else(|| diagnostic("missing desktop stream"))?;
        let updates = updates.try_clone().map_err(|_| String::new())?;
        std::thread::Builder::new()
            .spawn(move || {
                for command in commands {
                    match sender
                        .send(channel, &command.bytes)
                        .and_then(|()| inbox.recv())
                    {
                        Ok(reply) => {
                            if updates
                                .send(Update::Reply(channel, command.copy, command.voice, reply))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(why) => {
                            let _ = updates.send(Update::End(diagnostic(why)));
                            break;
                        }
                    }
                }
            })
            .map_err(diagnostic)?;
    }
    updates.send(Update::Connected(link)).map_err(diagnostic)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct View {
    output: Output,
    width: usize,
    height: usize,
    left: usize,
    top: usize,
    drawn_width: usize,
    drawn_height: usize,
}

impl View {
    fn fit(output: Output, width: u16, height: u16, window: (usize, usize)) -> Option<Self> {
        let (width, height) = (usize::from(width), usize::from(height));
        let (w, h) = window;
        if width == 0 || height == 0 || w == 0 || h == 0 {
            return None;
        }
        let drawn_width = w.min(h.checked_mul(width)? / height).max(1);
        let drawn_height = h.min(w.checked_mul(height)? / width).max(1);
        Some(Self {
            output,
            width,
            height,
            left: (w - drawn_width) / 2,
            top: (h - drawn_height) / 2,
            drawn_width,
            drawn_height,
        })
    }

    fn at(self, x: usize, y: usize) -> Option<Position> {
        let x = x.checked_sub(self.left)?;
        let y = y.checked_sub(self.top)?;
        if x >= self.drawn_width || y >= self.drawn_height {
            return None;
        }
        Some(Position {
            output: self.output,
            x: u16::try_from(x.checked_mul(self.width)? / self.drawn_width).ok()?,
            y: u16::try_from(y.checked_mul(self.height)? / self.drawn_height).ok()?,
        })
    }

    fn paint(self, dst: &mut [u8], stride: usize, src: &[u8]) {
        for (y, row) in dst
            .chunks_exact_mut(stride)
            .enumerate()
            .skip(self.top)
            .take(self.drawn_height)
        {
            let source_y = (y - self.top) * self.height / self.drawn_height;
            let start = source_y * self.width * 4;
            let Some(source) = src.get(start..start + self.width * 4) else {
                return;
            };
            for (x, pixel) in row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .skip(self.left)
                .take(self.drawn_width)
                .enumerate()
            {
                let from = (x * self.width / self.drawn_width) * 4;
                if let Some(value) = source.get(from..from + 4) {
                    pixel.copy_from_slice(value);
                }
            }
        }
    }
}

struct Viewer {
    answer: Option<ReturnPath>,
    voice: Option<td_alloc::BudgetShared<SyncSender<Update>>>,
    title: String,
    paused: bool,
    client: Client<Object>,
    updates: Receiver<Update>,
    display: SyncSender<Command>,
    control: SyncSender<Command>,
    link: Option<Link>,
    window: (usize, usize),
    match_size: bool,
    viewport: Option<u32>,
    scale_120: u32,
    requested: Option<(u16, u16)>,
    resize_after: u64,
    frame: Option<Vec<u8>>,
    shown: Option<View>,
    dirty: bool,
    pending_frame: bool,
    next_frame: u64,
    clock: u64,
    point: (i32, i32),
    motion_pending: bool,
    controls_pending: usize,
    buttons: u8,
    copy: Option<u32>,
    owned: Option<OwnedText>,
    paste: Option<(u32, u32)>,
    incoming: Option<(u64, Incoming)>,
    outgoing: Option<Outgoing>,
    budget: td_alloc::Budget,
    wheel: td_ui::pointer::Wheel,
}

pub fn run(host: Host, match_size: bool) -> Result<()> {
    let budget = td_alloc::Budget::with_reservation_limit(256 * 1024, usize::MAX)
        .map_err(|_| String::new())?;
    let title = td_alloc::format_in(&budget, format_args!("td-desktop — {}", host.as_str()))
        .map_err(|_| String::new())?;
    let endpoint = td_ui::wayland::endpoint(
        std::env::var_os("WAYLAND_SOCKET"),
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )?;
    let mut client = Client::new(td_ui::wayland::connect(endpoint)?, std::env::temp_dir())?;
    client.request_buffer_scale();
    let (display, frames) = mpsc::sync_channel(1);
    let (control, commands) = mpsc::sync_channel(64);
    let (tx, updates) = mpsc::sync_channel(4);
    let tx = td_alloc::BudgetShared::new(&budget, tx).map_err(|_| String::new())?;
    let voice = Some(tx.try_clone().map_err(|_| String::new())?);
    std::thread::Builder::new()
        .spawn(move || {
            if let Err(error) = connect(host, &tx, frames, commands) {
                let _ = tx.send(Update::End(error));
            }
        })
        .map_err(diagnostic)?;
    let mut viewer = Viewer {
        answer: None,
        voice,
        title,
        paused: false,
        client,
        updates,
        display,
        control,
        link: None,
        window: (800, 600),
        match_size,
        viewport: None,
        scale_120: 120,
        requested: None,
        resize_after: 0,
        frame: None,
        shown: None,
        dirty: true,
        pending_frame: false,
        next_frame: 0,
        clock: 0,
        point: (-1, -1),
        motion_pending: false,
        controls_pending: 0,
        buttons: 0,
        copy: None,
        owned: None,
        incoming: None,
        paste: None,
        outgoing: None,
        budget,
        wheel: Default::default(),
    };
    client::run(&mut viewer)
}

// Use the preferred pixel density up to the shared SHM frame budget.
fn raster(window: (usize, usize), preferred: u32, unit: u32) -> Option<((usize, usize), u32)> {
    let extent = |scale: u32| {
        let axis = |n: usize| {
            usize::try_from(
                (u64::try_from(n)
                    .ok()?
                    .checked_mul(u64::from(scale))?
                    .checked_add(u64::from(unit / 2))?
                    / u64::from(unit))
                .max(1),
            )
            .ok()
        };
        let (w, h) = (axis(window.0)?, axis(window.1)?);
        (w <= td_ui::raster::MAX_AXIS
            && h <= td_ui::raster::MAX_AXIS
            && w.checked_mul(h)? <= td_ui::raster::MAX_FRAME_BYTES / 4)
            .then_some((w, h))
    };
    if let Some(size) = extent(preferred) {
        return Some((size, preferred));
    }
    let (mut low, mut high) = (1, preferred);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if extent(mid).is_some() {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    Some((extent(low)?, low))
}

impl Viewer {
    fn raster(&self) -> Result<((usize, usize), u32)> {
        let fractional = self.viewport.is_some();
        let unit = if fractional { 120 } else { 1 };
        let scale = if fractional {
            self.scale_120
        } else {
            self.client.preferred_buffer_scale()
        };
        raster(self.window, scale, unit)
            .ok_or_else(|| diagnostic("desktop window exceeds raster limits"))
    }

    fn bind_scale(&mut self) -> Result<()> {
        if self.client.find_global("wp_viewporter", 1).is_none()
            || self
                .client
                .find_global("wp_fractional_scale_manager_v1", 1)
                .is_none()
        {
            return Ok(());
        }
        let manager = self.client.allocate(Object::Viewporter)?;
        self.client.bind("wp_viewporter", 1, manager)?;
        let viewport = self.client.allocate(Object::Viewport)?;
        self.client
            .words(manager, 1, &[viewport, client::SURFACE])?;
        let manager = self.client.allocate(Object::ScaleManager)?;
        self.client
            .bind("wp_fractional_scale_manager_v1", 1, manager)?;
        let scale = self.client.allocate(Object::FractionalScale)?;
        self.client.words(manager, 1, &[scale, client::SURFACE])?;
        self.viewport = Some(viewport);
        Ok(())
    }

    fn changed_size(&mut self) {
        self.resize_after = self.clock.saturating_add(150);
        self.shown = None;
        self.dirty = true;
    }
    fn submit(&mut self, request: Request<'_>, copy: Option<u32>) -> Result<()> {
        if self.link.is_none() {
            return Ok(());
        }
        let display = matches!(request, Request::Frame | Request::SizedFrame { .. });
        let sender = if display {
            &self.display
        } else {
            &self.control
        };
        sender
            .try_send(Command {
                voice: match request {
                    Request::Voice(_) | Request::Spoken(..) | Request::Prompt(_) => Agent::Submit,
                    Request::AgentAnswer { cancel: false } => Agent::Poll,
                    _ => Agent::Other,
                },
                bytes: transport::encode(&self.budget, request)?,
                copy,
            })
            .map_err(|_| diagnostic("desktop connection cannot keep up with input"))?;
        if !display {
            self.controls_pending += 1;
        }
        Ok(())
    }
    fn release(&mut self) -> Result<()> {
        self.motion_pending = false;
        self.buttons = 0;
        self.copy = None;
        self.incoming = None;
        self.paste = None;
        self.wheel = Default::default();
        self.submit(Request::ReleaseAll, None)
    }
    fn position(&self) -> Option<Position> {
        let ((w, h), _) = self.raster().ok()?;
        let pixel = |fixed: i32, buffer: usize, logical: usize| {
            usize::try_from(u64::try_from(fixed).ok()? * buffer as u64 / (256 * logical as u64))
                .ok()
        };
        self.shown?.at(
            pixel(self.point.0, w, self.window.0)?,
            pixel(self.point.1, h, self.window.1)?,
        )
    }
    fn pointer(&mut self, event: Pointer) -> Result<()> {
        match event {
            Pointer::Enter { x, y, .. } | Pointer::Motion(x, y) => {
                self.point = (x, y);
                self.motion_pending = true;
            }
            Pointer::Leave(_) => {
                self.point = (-1, -1);
                return self.release();
            }
            Pointer::Button {
                button, pressed, ..
            } => {
                self.motion_pending = false;
                let bit = match button {
                    272 => 1,
                    273 => 2,
                    274 => 4,
                    _ => return Ok(()),
                };
                if pressed {
                    if self.position().is_none() {
                        return Ok(());
                    }
                    self.buttons |= bit;
                } else {
                    self.buttons &= !bit;
                }
                if let Some(at) = self.position() {
                    self.submit(
                        Request::Pointer {
                            at,
                            buttons: self.buttons,
                        },
                        None,
                    )?;
                } else if !pressed {
                    self.release()?;
                }
            }
            Pointer::Frame => {
                let (rows, cols) = self.wheel.frame();
                if let Some(at) = self.position() {
                    let steps = |v: isize| {
                        i16::try_from(
                            v.signum()
                                * ((v.unsigned_abs().saturating_add(2) / 3).min(32767) as isize),
                        )
                        .unwrap_or(0)
                    };
                    if rows != 0 || cols != 0 {
                        self.submit(
                            Request::Scroll {
                                at,
                                x: steps(cols),
                                y: steps(rows),
                            },
                            None,
                        )?;
                    }
                }
            }
            other => self.wheel.update(other)?,
        }
        Ok(())
    }

    fn key(&mut self, message: &Message) -> Result<()> {
        if !self.client.input().focused {
            return Ok(());
        }
        let mut cursor = Cursor::new(&message.payload);
        let serial = cursor.u32()?;
        let _time = cursor.u32()?;
        let code = u16::try_from(cursor.u32()?).map_err(diagnostic)?;
        let down = cursor.u32()? == 1;
        // A resize invalidates the picture while keys can still be held.
        // The remote seat ignores a release it did not receive a press for.
        if down && self.shown.is_none() {
            return Ok(());
        }
        match code {
            67 if down => {
                self.copy = Some(serial);
                self.submit(Request::ReadText, Some(serial))?;
            }
            68 if down && self.client.selection_mime().is_some() => {
                self.incoming = None;
                self.paste = self.client.selection().map(|id| (serial, id));
                if self.paste.is_some() {
                    self.submit(Request::PrepareText, Some(serial))?;
                }
            }
            67 | 68 => {}
            _ => self.submit(Request::Key { code, down }, None)?,
        }
        Ok(())
    }

    fn register_voice(&mut self) {
        if self.client.bound()
            && self
                .link
                .as_ref()
                .is_some_and(|link| link.version() >= td_desktop_protocol::PROMPT_VERSION)
        {
            if let Some(sender) = self.voice.take() {
                if let Err(error) = std::thread::Builder::new().spawn(move || listen_voice(sender))
                {
                    eprintln!("td-desktop: cannot receive voice prompts: {error}");
                }
            }
        }
    }

    fn update(&mut self, update: Update) -> Result<()> {
        match update {
            Update::Prompt(mode, data, stream) => {
                if self.answer.is_some()
                    || (stream.is_some()
                        && !self
                            .link
                            .as_ref()
                            .is_some_and(|l| l.version() >= td_desktop_protocol::RETURN_VERSION))
                {
                    return Ok(());
                }
                if mode == 4
                    && !self
                        .link
                        .as_ref()
                        .is_some_and(|l| l.version() >= td_desktop_protocol::HISTORY_VERSION)
                {
                    self.client
                        .set_title("td-desktop — update the remote host to use desktop history")?;
                    return Ok(());
                }
                let version = self.link.as_ref().map_or(0, Link::version);
                let Some(request) = prompt_for_host(version, mode, &data) else {
                    self.client
                        .set_title("td-desktop — update the remote host for longer prompts")?;
                    return Ok(());
                };
                // The local prompt owns keyboard focus until it hands us
                // the request. The compositor has checked the selected tile.
                if self.shown.is_some() && !self.paused {
                    self.client.set_title(&self.title)?;
                    self.answer = stream.map(|stream| ReturnPath { stream, next: None });
                    self.submit(request, None)?;
                } else {
                    self.client
                        .set_title("td-desktop — prompt discarded, desktop unavailable")?;
                }
            }
            Update::Connected(link) => {
                if link.version() < td_desktop_protocol::PROMPT_VERSION {
                    self.voice = None;
                }
                if self.match_size && link.version() == td_desktop_protocol::NATIVE_VERSION {
                    self.match_size = false;
                    eprintln!("td-desktop: this host uses its native desktop size");
                }
                self.link = Some(link);
                self.register_voice();
                if self.client.bound() {
                    self.client.set_title(&self.title)?;
                }
            }
            Update::End(why) => return Err(why),
            Update::Reply(channel, serial, voice, bytes) => {
                let reply = Reply::decode(&bytes).map_err(diagnostic)?;
                if voice != Agent::Other {
                    if let Some(path) = self.answer.as_mut() {
                        self.controls_pending = self.controls_pending.saturating_sub(1);
                        match reply {
                            Reply::Applied => path.next = Some(self.clock.saturating_add(300)),
                            Reply::Text(s)
                                if voice == Agent::Poll && (1..=512).contains(&s.len()) =>
                            {
                                use std::io::Write;
                                let mut answer = [0; 512];
                                let _ = answer.as_mut_slice().write_all(s.as_bytes());
                                if path
                                    .stream
                                    .set_write_timeout(Some(Duration::from_millis(50)))
                                    .and_then(|_| path.stream.set_nonblocking(false))
                                    .and_then(|_| path.stream.write_all(&answer))
                                    .is_err()
                                {
                                    eprintln!("td-desktop: viewer closed before speech reply");
                                }
                                self.answer = None;
                            }
                            _ => self.answer = None,
                        }
                        return Ok(());
                    }
                }
                if voice == Agent::Submit && reply == Reply::Unavailable {
                    self.client
                        .set_title("td-desktop — prompt unavailable on remote desktop")?;
                }
                if channel == transport::DISPLAY {
                    if reply == Reply::Applied && self.frame.is_some() {
                        self.pending_frame = false;
                        self.next_frame = self.clock.saturating_add(90);
                        return Ok(());
                    }
                    let paused = reply == Reply::Unavailable;
                    if paused != self.paused {
                        self.paused = paused;
                        if self.client.bound() {
                            if paused {
                                let title = td_alloc::format_in(
                                    &self.budget,
                                    format_args!("{} — desktop unavailable", self.title),
                                )
                                .map_err(|_| String::new())?;
                                self.client.set_title(&title)?;
                            } else {
                                self.client.set_title(&self.title)?;
                            }
                        }
                    }
                    self.frame = match reply {
                        Reply::Frame { .. } => Some(bytes),
                        Reply::Unavailable => None,
                        _ => return Err(diagnostic("unexpected frame reply")),
                    };
                    if self.frame.is_none() {
                        self.shown = None;
                        self.motion_pending = false;
                        self.buttons = 0;
                        self.copy = None;
                        self.incoming = None;
                        self.paste = None;
                    }
                    self.pending_frame = false;
                    self.next_frame = self.clock.saturating_add(90);
                    self.dirty = true;
                } else {
                    self.controls_pending = self.controls_pending.saturating_sub(1);
                    match reply {
                        Reply::Applied => {}
                        Reply::Revision(revision) => {
                            if self.paste.is_some_and(|(gesture, source)| {
                                Some(gesture) == serial && Some(source) == self.client.selection()
                            }) && self.client.input().focused
                            {
                                self.paste = None;
                                match Incoming::begin_bounded(
                                    self.clock,
                                    td_desktop_protocol::MAX_TEXT,
                                ) {
                                    Ok((incoming, endpoint)) => {
                                        self.client.receive(&endpoint)?;
                                        self.incoming = Some((revision, incoming));
                                    }
                                    Err(error) => eprintln!("td-desktop: clipboard: {error}"),
                                }
                            }
                        }
                        Reply::Text(s)
                            if serial.is_some()
                                && serial == self.copy
                                && self.client.input().focused =>
                        {
                            let owned = OwnedText::copy(&self.budget, s)
                                .map_err(|_| diagnostic("clipboard budget exhausted"))?;
                            if let Some(serial) = self.copy.take() {
                                self.client.offer_selection(serial)?;
                                self.owned = Some(owned);
                            }
                        }
                        Reply::Text(_) | Reply::Unavailable => {}
                        Reply::StaleOutput => {
                            self.shown = None;
                            self.dirty = true;
                            self.next_frame = 0;
                        }
                        _ => return Err(diagnostic("unexpected desktop input reply")),
                    }
                }
            }
        }
        Ok(())
    }
}

impl App for Viewer {
    type Tag = Object;
    fn client(&mut self) -> &mut Client<Object> {
        &mut self.client
    }
    fn needs_descriptor(&self, _: &Message) -> Result<bool> {
        Ok(false)
    }
    fn descriptor_wait(&mut self) {}
    fn tick(&mut self, now: u64) -> Result<()> {
        self.clock = now;
        if let Some(path) = self
            .answer
            .as_mut()
            .filter(|p| p.next.is_some_and(|due| now >= due))
        {
            use std::io::Read;
            path.next = None;
            let cancel = !matches!(path.stream.read(&mut [0]),Err(e) if matches!(e.kind(),std::io::ErrorKind::WouldBlock|std::io::ErrorKind::Interrupted));
            if cancel {
                self.answer = None;
            }
            self.submit(Request::AgentAnswer { cancel }, None)?;
        }
        Ok(())
    }
    fn event(&mut self, message: Message) -> Result<()> {
        let key = self.client.keyboard() == Some(message.object) && message.opcode == 3;
        let old_scale = self.client.preferred_buffer_scale();
        let handled = self.client.handle(&message, self.clock)?;
        if self.viewport.is_none() && self.client.preferred_buffer_scale() != old_scale {
            self.changed_size();
        }
        match handled {
            Handled::Unhandled
                if self.client.kind(message.object)?
                    == client::Kind::App(Object::FractionalScale)
                    && message.opcode == 0 =>
            {
                let mut cursor = Cursor::new(&message.payload);
                let scale = cursor.u32()?;
                cursor.finish()?;
                if scale == 0 {
                    return Err(diagnostic("zero fractional scale"));
                }
                if scale != self.scale_120 {
                    self.scale_120 = scale;
                    self.changed_size();
                }
            }
            Handled::Bound => {
                self.register_voice();
                self.bind_scale()?;
                self.client.set_title(if self.link.is_some() {
                    &self.title
                } else {
                    "td-desktop — connecting"
                })?;
                self.client.set_app_id("td-desktop")?;
                self.client.commit()?;
            }
            Handled::Configure { size, serial } => {
                let old = self.window;
                if let Some((w, h)) = size {
                    if w > 0 {
                        self.window.0 = usize::try_from(w).map_err(diagnostic)?;
                    }
                    if h > 0 {
                        self.window.1 = usize::try_from(h).map_err(diagnostic)?;
                    }
                    self.shown = None;
                    self.dirty = true;
                }
                if self.window != old {
                    self.changed_size();
                }
                self.client.acknowledge(serial)?;
            }
            Handled::CloseRequested => self.client.close(),
            Handled::Keyboard(KeyboardEvent::Focus(false)) | Handled::SeatRemoved => {
                self.release()?
            }
            Handled::Capabilities { keyboard, pointer } if !keyboard || !pointer => {
                self.release()?
            }
            Handled::Pointer(event) => self.pointer(event)?,
            Handled::Clipboard(ClipboardEvent::Send(fd)) if self.outgoing.is_none() => {
                if let Some(text) = &self.owned {
                    self.outgoing = Some(
                        Outgoing::begin_owned(
                            fd,
                            text.try_clone().map_err(diagnostic)?,
                            self.clock,
                        )
                        .map_err(diagnostic)?,
                    );
                }
            }
            Handled::Clipboard(ClipboardEvent::Cancelled | ClipboardEvent::Released) => {
                self.owned = None;
                self.outgoing = None;
            }
            Handled::Clipboard(ClipboardEvent::Selection) => {
                self.incoming = None;
                self.paste = None;
            }
            Handled::GlobalRemoved { required: true, .. } => {
                return Err(diagnostic("required Wayland global removed"))
            }
            _ => {}
        }
        if key {
            self.key(&message)?;
        }
        Ok(())
    }
    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        self.clock = now;
        loop {
            match self.updates.try_recv() {
                Ok(update) => self.update(update)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return Err(diagnostic("desktop transport ended"))
                }
            }
        }
        if self.motion_pending && self.controls_pending == 0 {
            self.motion_pending = false;
            if let Some(at) = self.position() {
                self.submit(
                    Request::Pointer {
                        at,
                        buttons: self.buttons,
                    },
                    None,
                )?;
            }
        }
        if self.link.is_some() && !self.pending_frame && now >= self.next_frame {
            if self.match_size && self.client.configured() && now >= self.resize_after {
                let ((w, h), _) = self.raster()?;
                self.requested = Some((
                    u16::try_from(w).map_err(diagnostic)?,
                    u16::try_from(h).map_err(diagnostic)?,
                ));
            }
            let frame =
                self.requested
                    .map_or(Request::Frame, |(width, height)| Request::SizedFrame {
                        width,
                        height,
                    });
            self.submit(frame, None)?;
            self.pending_frame = true;
        }
        if let Some(out) = &mut self.outgoing {
            match out.step(now) {
                Ok(false) => {}
                Ok(true) => self.outgoing = None,
                Err(error) => {
                    self.outgoing = None;
                    eprintln!("td-desktop: clipboard: {error}");
                }
            }
        }
        if idle && self.client.input().focused {
            if let Some((revision, mut incoming)) = self.incoming.take() {
                match incoming.step(now) {
                    Ok(false) => self.incoming = Some((revision, incoming)),
                    Ok(true) => match incoming.finish() {
                        Ok(text) => self.submit(
                            Request::WriteText {
                                revision,
                                text: &text,
                            },
                            None,
                        )?,
                        Err(error) => eprintln!("td-desktop: clipboard: {error}"),
                    },
                    Err(error) => eprintln!("td-desktop: clipboard: {error}"),
                }
            }
        }
        self.client.connection().set_wait(Duration::from_millis(16));
        Ok(())
    }
    fn draw(&mut self) -> Result<()> {
        if !self.dirty || !self.client.can_present() {
            return Ok(());
        }
        let (window, scale) = self.raster()?;
        if let Some(viewport) = self.viewport {
            self.client
                .words(viewport, 2, &[self.window.0 as u32, self.window.1 as u32])?;
        } else {
            self.client.words(client::SURFACE, 8, &[scale])?;
        }
        let mut next = None;
        let frame = self
            .frame
            .as_deref()
            .map(Reply::decode)
            .transpose()
            .map_err(diagnostic)?;
        let shown =
            self.client
                .present_geometry(window.0, window.1, self.window, &mut |bytes, _| {
                    bytes.fill(0);
                    if let Some(Reply::Frame {
                        output,
                        width,
                        height,
                        pixels,
                    }) = frame
                    {
                        next = View::fit(output, width, height, window);
                        if let Some(view) = next {
                            view.paint(bytes, window.0 * 4, pixels);
                        }
                    }
                    Ok(client::Changed::All)
                })?;
        if shown {
            self.shown = next;
            self.dirty = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn older_hosts_receive_only_prompts_and_caption_fields_they_support() {
        let mut data = vec![0; td_desktop_protocol::MAX_PROMPT];
        data.get_mut(..5).unwrap().copy_from_slice(b"hello");
        data.extend([1; 3200]);
        let (words, clip) = data.split_at(td_desktop_protocol::MAX_PROMPT);
        assert_eq!(prompt_for_host(5, 3, &data), Some(Request::Voice(clip)));
        assert_eq!(
            prompt_for_host(8, 3, &data),
            Some(Request::Spoken(words.get(..512).unwrap(), clip))
        );
        *data.get_mut(512).unwrap() = b'x';
        let (words, clip) = data.split_at(td_desktop_protocol::MAX_PROMPT);
        assert_eq!(prompt_for_host(8, 3, &data), Some(Request::Voice(clip)));
        assert_eq!(
            prompt_for_host(9, 3, &data),
            Some(Request::Spoken(words, clip))
        );
        assert!(prompt_for_host(8, 2, &[b'a'; 257]).is_none());
        assert!(prompt_for_host(9, 2, &[b'a'; 257]).is_some());
        data.resize(td_desktop_protocol::MAX_PROMPT + 384002, 1);
        assert!(prompt_for_host(8, 3, &data).is_none());
        assert!(prompt_for_host(9, 3, &data).is_some());
    }

    #[test]
    fn preferred_density_rounds_fractional_pixels_and_obeys_the_buffer_limit() {
        assert_eq!(
            super::raster((801, 599), 150, 120),
            Some(((1001, 749), 150))
        );
        assert_eq!(super::raster((640, 480), 2, 1), Some(((1280, 960), 2)));
        assert_eq!(
            super::raster((3840, 2160), 240, 120),
            Some(((7680, 4320), 240))
        );
        let ((w, h), scale) = super::raster((3840, 2400), 240, 120).unwrap();
        assert!(w * h * 4 <= td_ui::raster::MAX_FRAME_BYTES);
        assert!(scale < 240);
    }

    #[test]
    fn pointer_maps_to_the_pixel_shown_and_letterboxing_has_no_target() {
        let output = Output(std::num::NonZeroU64::MIN);
        for (width, height, window) in [
            (4, 3, (5, 9)),
            (3, 5, (10, 7)),
            (4, 4, (1, 1)),
            (2, 1, (4, 2)),
        ] {
            let view = View::fit(output, width, height, window).unwrap();
            let source = (1..=u32::from(width) * u32::from(height))
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>();
            let mut painted = vec![0; window.0 * window.1 * 4];
            view.paint(&mut painted, window.0 * 4, &source);
            for (i, pixel) in painted.as_chunks::<4>().0.iter().enumerate() {
                let at = view.at(i % window.0, i / window.0);
                let expected = at.map_or(0, |p| {
                    1 + u32::from(p.x) + u32::from(p.y) * u32::from(width)
                });
                assert_eq!(u32::from_be_bytes(*pixel), expected);
            }
        }
    }
}
