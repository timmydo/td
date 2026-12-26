//! Wayland adapter; collection and input scheduling do not depend on frames.
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use td_taskmgr::budget::{Budget, LIMIT};
use td_taskmgr::history::Interval;
use td_taskmgr::ui::{Outcome, Phase, State};
use td_taskmgr::worker::Worker;
use td_ui::client::{App, Client, Handled, KeyboardEvent, Tag};
use td_ui::font::Font;
use td_ui::keys::{self, Overlay, Step};
use td_ui::pointer::{self, Wheel};
use td_ui::raster::{Raster, Scale, Surface, XrgbBuffer};
use td_ui::wire::Message;
type Result<T> = std::result::Result<T, String>;
fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Object {}
impl Tag for Object {
    fn retired(self) -> bool {
        match self {}
    }
}
struct Window {
    client: Client<Object>,
    font: Font,
    /// The outline face the live window draws its text in.
    typeface: Option<td_ui::typeface::Typeface>,
    /// The theme the live window paints in and the file it is kept in.
    theme: td_ui::theme_file::Kept,
    /// The theme or the key list changed since the last frame, which the
    /// state cannot see.
    repaint: bool,
    /// The key list `keys::CHORD` shows over the frame.
    key_list: Overlay,
    state: State,
    profile: crate::profile_view::Panel,
    worker: Option<Worker>,
    actions: Option<td_taskmgr::action_worker::Worker>,
    origin: Instant,
    quit_at: Option<u64>,
    size: (usize, usize),
    clock: u64,
    pointer: (i64, i64),
    wheel: Wheel,
    last_collection: u64,
    control: Option<td_ui::control_worker::Worker<td_ui::driven::Payload>>,
    remote_pointer: (i64, i64),
    /// The left button is down from a press the key list took, so its
    /// release is the list's too.
    list_press: bool,
    presentations: u64,
}
impl Window {
    fn new(
        stream: UnixStream,
        temporary: PathBuf,
        control: Option<td_ui::control_worker::Worker<td_ui::driven::Payload>>,
    ) -> Result<Self> {
        let budget = Budget::new(LIMIT).map_err(error)?;
        let surface = Surface::new(1280, 960, Scale::default()).map_err(error)?;
        let mut state = State::new(&budget, surface)?;
        let worker = match Worker::start(&budget, 1, Interval::Second) {
            Ok(worker) => Some(worker),
            Err(why) => {
                state.note(&format!("Collection unavailable: {why}"));
                None
            }
        };
        let actions = match td_taskmgr::action_worker::Worker::start(&budget, 1) {
            Ok(worker) => Some(worker),
            Err(why) => {
                state.action_unavailable(&format!("Process controls unavailable: {why}"));
                None
            }
        };
        Ok(Self {
            client: Client::new(stream, temporary)?,
            font: td_ui::font::pinned()?,
            typeface: None,
            theme: td_ui::theme_file::Kept::default(),
            repaint: false,
            key_list: Overlay::default(),
            state,
            profile: crate::profile_view::Panel::new(budget),
            worker,
            actions,
            origin: Instant::now(),
            quit_at: None,
            size: (1280, 960),
            clock: 0,
            pointer: (0, 0),
            wheel: Wheel::default(),
            last_collection: 0,
            control,
            remote_pointer: (0, 0),
            list_press: false,
            presentations: 0,
        })
    }
    fn process_actions(&mut self) {
        if let Some(command) = self.state.take_action_command() {
            let result = self
                .actions
                .as_ref()
                .ok_or_else(|| io::Error::other("process controls unavailable"))
                .and_then(|worker| worker.submit(command));
            if let Err(why) = result {
                if !matches!(command, td_taskmgr::actions::Command::Cancel(_)) {
                    self.actions = None;
                    self.state
                        .action_unavailable(&format!("Process controls unavailable: {why}"));
                }
            }
        }
        if let Some(worker) = &mut self.actions {
            match worker.take() {
                Ok(Some(update)) => self.state.action_update(update),
                Ok(None) => {}
                Err(why) => {
                    self.actions = None;
                    self.state
                        .action_unavailable(&format!("Process controls unavailable: {why}"));
                }
            }
        }
    }
    fn apply(&mut self, outcome: Outcome) -> Result<()> {
        match outcome {
            Outcome::Quit => self.client.close(),
            Outcome::Interval(interval) => {
                if let Some(worker) = &self.worker {
                    if let Err(why) = worker.interval(interval) {
                        self.state.note(&format!("Collection unavailable: {why}"));
                    }
                }
            }
            // Only the live pointer's Help button answers this: the
            // control socket's `Remote` keeps it from the window.
            Outcome::ShowKeys => self.show_keys(),
            Outcome::ShowProfile => {
                self.state.cancel_gesture();
                self.client.cancel_repeat();
                let at = if self.state.model.historical() {
                    let Some(wall) = self
                        .state
                        .model
                        .history()
                        .selected()
                        .and_then(|s| s.value.wall)
                    else {
                        self.state
                            .note("Observation has no wall timestamp for profiler lookup.");
                        return Ok(());
                    };
                    Some(wall)
                } else {
                    None
                };
                self.profile.open(crate::profile::Target {
                    at,
                    directory: None,
                });
                self.repaint = true;
            }
            _ => {}
        }
        Ok(())
    }
    fn key(&mut self, chord: &str, repeated: bool) -> Result<Outcome> {
        if self.profile.visible() {
            if chord == "C-q" && !repeated {
                self.client.close();
                return Ok(Outcome::Quit);
            }
            let reading = self.profile.key(self.state.surface(), chord, repeated);
            self.repaint = true;
            return Ok(if reading {
                Outcome::Changed
            } else {
                Outcome::Ignored
            });
        }
        let outcome = self.state.key(chord, repeated);
        self.apply(outcome)?;
        Ok(outcome)
    }
    /// Opens the key list from its top with the state's keys as they are
    /// now; a drag under way ends first, as the list takes the pointer.
    fn show_keys(&mut self) {
        self.state.cancel_gesture();
        let surface = self.state.surface();
        self.key_list.open(self.state.key_sections(), surface);
        self.repaint = true;
    }
    /// A chord the open key list takes in the state's stead.
    fn help_key(&mut self, chord: &str) -> Step {
        let step = self.key_list.key(chord, self.state.surface());
        if step != Step::Kept {
            self.repaint = true;
        }
        step
    }
    fn pointer(&mut self, event: pointer::Event) -> Result<()> {
        match event {
            // The key list over the frame takes a press and the left
            // button's release after it; a release ending a press made
            // before it opened still reaches the state, whose drag the
            // opening ended. A left press closes it, and a reading key
            // held through the click stops repeating rather than reach
            // the state; a right press reaches nothing and leaves it open.
            pointer::Event::Button {
                button,
                pressed: true,
                ..
            } if self.key_list.is_open() && matches!(button, 272 | 273) => {
                if button == 272 {
                    self.list_press = true;
                    if self.key_list.press() != Step::Kept {
                        self.client.cancel_repeat();
                        self.repaint = true;
                    }
                }
            }
            pointer::Event::Button {
                button: 272,
                pressed: false,
                ..
            } if self.list_press => self.list_press = false,
            // Motion under the open list only moves the pointer: the
            // state behind it would otherwise hover its hidden rows,
            // and the list itself follows the pointer only in a drag,
            // which opening ended.
            pointer::Event::Enter { x, y, .. } | pointer::Event::Motion(x, y) => {
                self.pointer = (i64::from(x).div_euclid(256), i64::from(y).div_euclid(256));
                if self.key_list.is_open() || self.profile.visible() {
                    return Ok(());
                }
                let outcome = self
                    .state
                    .pointer(Phase::Move, self.pointer.0, self.pointer.1);
                self.apply(outcome)?;
            }
            pointer::Event::Leave(_) => {
                self.list_press = false;
                self.profile.cancel();
                self.state.cancel_gesture();
            }
            pointer::Event::Button {
                button: 272,
                pressed,
                ..
            } => {
                if self.profile.visible() {
                    self.client.cancel_repeat();
                    self.profile
                        .pointer(self.state.surface(), self.pointer, pressed);
                    self.repaint = true;
                    return Ok(());
                }
                let phase = if pressed {
                    Phase::Press
                } else {
                    Phase::Release
                };
                let outcome = self.state.pointer(phase, self.pointer.0, self.pointer.1);
                self.apply(outcome)?;
            }
            pointer::Event::Button {
                button: 273,
                pressed: true,
                ..
            } if !self.profile.visible() => self.state.context_menu(self.pointer),
            pointer::Event::Button { .. } => {}
            pointer::Event::Frame => {
                let (rows, cols) = self.wheel.frame();
                if self.profile.visible() {
                    if rows != 0 {
                        self.profile.scroll(rows as i64);
                    }
                    self.repaint |= rows != 0;
                } else if self.key_list.is_open() {
                    // Rows scroll the list; columns are dropped.
                    if rows != 0 {
                        self.key_list.wheel(rows, self.state.surface());
                        self.repaint = true;
                    }
                } else if rows != 0 || cols != 0 {
                    let outcome =
                        self.state
                            .scroll(self.pointer.0, self.pointer.1, rows as i64, cols as i64);
                    self.apply(outcome)?;
                }
            }
            _ => self.wheel.update(event)?,
        }
        Ok(())
    }
}
impl App for Window {
    type Tag = Object;
    fn client(&mut self) -> &mut Client<Object> {
        &mut self.client
    }
    fn needs_descriptor(&self, _: &Message) -> Result<bool> {
        Ok(false)
    }
    fn descriptor_wait(&mut self) {
        self.state.cancel_gesture();
    }
    fn tick(&mut self, now: u64) -> Result<()> {
        self.clock = now;
        Ok(())
    }
    fn event(&mut self, message: Message) -> Result<()> {
        match self.client.handle(&message, self.clock)? {
            Handled::Bound => {
                self.client.set_title("Task Manager")?;
                self.client.set_app_id("td-taskmgr")?;
                self.client.commit()?;
            }
            Handled::Configure { size, serial } => {
                if let Some((width, height)) = size {
                    if width > 0 {
                        self.size.0 = width as usize;
                    }
                    if height > 0 {
                        self.size.1 = height as usize;
                    }
                }
                match Surface::new(self.size.0, self.size.1, Scale::default()) {
                    Ok(surface) => {
                        self.profile.cancel();
                        self.state.resize(surface)?;
                        self.key_list.lay_out(surface);
                    }
                    Err(why) => {
                        let current = self.state.surface();
                        self.size = (current.width, current.height);
                        self.state.cancel_gesture();
                        self.state.note(&format!(
                            "Requested window size exceeds the surface limit: {why}"
                        ));
                    }
                }
                self.client.acknowledge(serial)?;
            }
            Handled::CloseRequested => self.client.close(),
            Handled::Keyboard(event) => match event {
                // The toolkit's theme chord is the window's, taken from the
                // keyboard alone: neither the state nor the control socket
                // hears it.
                KeyboardEvent::Key { stroke, .. } if stroke.chord == td_ui::theme::CHORD => {
                    if let Err(why) = self.theme.advance() {
                        let _ = writeln!(io::stderr().lock(), "td-taskmgr: {why}");
                    }
                    self.repaint = true;
                }
                // The key list, open, takes every other press, its reading
                // keys repeating as the state's would; the state hears none.
                KeyboardEvent::Key { key, stroke, .. } if self.key_list.is_open() => {
                    if self.help_key(&stroke.chord) == Step::Moved && stroke.repeat {
                        self.client.arm(key, self.clock);
                    }
                }
                // `keys::CHORD` opens it, arming no repeat.
                KeyboardEvent::Key { stroke, .. }
                    if stroke.chord == keys::CHORD && !self.profile.visible() =>
                {
                    self.show_keys()
                }
                KeyboardEvent::Key { key, stroke, .. } => {
                    let outcome = self.key(&stroke.chord, false)?;
                    if stroke.repeat
                        && outcome != Outcome::Ignored
                        && !matches!(outcome, Outcome::Quit | Outcome::Interval(_))
                    {
                        self.client.arm(key, self.clock);
                    }
                }
                KeyboardEvent::Focus(false) => {
                    self.profile.cancel();
                    self.state.cancel()
                }
                KeyboardEvent::Focus(true) => self.state.restore_focus(),
                KeyboardEvent::Keymap(Err(why)) | KeyboardEvent::Refused(why) => {
                    let _ = writeln!(io::stderr().lock(), "td-taskmgr: {why}");
                }
                _ => {}
            },
            Handled::Pointer(event) => self.pointer(event)?,
            Handled::SeatRemoved => {
                self.profile.cancel();
                self.list_press = false;
                self.state.cancel();
            }
            Handled::Capabilities { keyboard, pointer } => {
                if !pointer {
                    self.profile.cancel();
                    self.list_press = false;
                    self.state.cancel_gesture();
                }
                if !keyboard {
                    self.state.cancel();
                }
            }
            Handled::GlobalRemoved { required: true, .. } => {
                return Err("required Wayland global was removed".into())
            }
            Handled::Unhandled => {
                return Err(format!(
                    "unexpected Wayland event {}:{}",
                    message.object, message.opcode
                ))
            }
            _ => {}
        }
        Ok(())
    }
    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        self.clock = now;
        if idle {
            if let Some(stroke) = self.client.repeat(now)? {
                if self.key_list.is_open() {
                    // A repeat that stops moving the list stops.
                    if self.help_key(&stroke.chord) != Step::Moved {
                        self.client.cancel_repeat();
                    }
                } else if self.key(&stroke.chord, true)? == Outcome::Ignored {
                    self.client.cancel_repeat();
                }
            }
        }
        if now.saturating_sub(self.last_collection) >= 50 {
            self.last_collection = now;
            if let Some(worker) = &mut self.worker {
                match worker
                    .take()
                    .and_then(|update| Ok((update, worker.elapsed_ns()?)))
                {
                    Ok((update, now_ns)) => self.state.update(update, now_ns),
                    Err(why) => self.state.note(&format!("Collection unavailable: {why}")),
                }
            } else {
                self.state.update(
                    td_taskmgr::worker::Update {
                        batch: None,
                        skipped: 0,
                        failure: None,
                    },
                    self.origin.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
                );
            }
        }
        self.repaint |= self.profile.poll();
        self.process_actions();
        if self.quit_at.is_some_and(|at| now >= at) {
            self.client.close();
        }
        for _ in 0..if self.quit_at.is_some() { 0 } else { 4 } {
            let job = match self.control.as_ref() {
                Some(worker) => match worker.try_request() {
                    Ok(job) => job,
                    Err(why) => {
                        let _ = writeln!(io::stderr().lock(), "td-taskmgr: control stopped: {why}");
                        self.control = None;
                        None
                    }
                },
                None => None,
            };
            let Some(job) = job else { break };
            let mut remote = td_taskmgr::control::Remote {
                state: &mut self.state,
                pointer: &mut self.remote_pointer,
                effect: None,
                presentations: self.presentations,
            };
            let answer =
                job.respond_with(|payload| td_ui::driven::request(&mut remote, payload.bytes()));
            let effect = remote.effect;
            if let Err(why) = answer {
                let _ = writeln!(io::stderr().lock(), "td-taskmgr: control reply: {why}");
            }
            if let Some(effect) = effect {
                if effect == Outcome::Quit {
                    self.quit_at = Some(now.saturating_add(200));
                    break;
                }
                self.apply(effect)?;
            }
        }
        let wait = self.client.wait_ms(now).min(50);
        self.client
            .connection()
            .set_wait(Duration::from_millis(wait));
        Ok(())
    }
    fn draw(&mut self) -> Result<()> {
        if !(self.state.dirty() || self.repaint) || !self.client.can_present() {
            return Ok(());
        }
        let surface = self.state.surface();
        let state = &self.state;
        let profile = &self.profile;
        let key_list = &mut self.key_list;
        let font = &self.font;
        let typeface = &mut self.typeface;
        let theme = self.theme.theme();
        if self
            .client
            .present(surface.width, surface.height, &mut |pixels| {
                let mut raster = Raster::new(pixels, font, surface, surface.width * 4)
                    .map_err(error)?
                    .with_typeface(typeface.as_mut())
                    .with_theme(theme);
                if profile.visible() {
                    profile.emit(surface, &mut |draw| raster.draw(draw));
                    return Ok(());
                }
                state.emit(surface.bounds(), &mut |draw| raster.draw(draw));
                // The key list, when open, is the last thing painted.
                key_list.emit(surface, surface.bounds(), &mut |draw| raster.draw(draw));
                Ok(())
            })?
        {
            self.state.painted();
            self.repaint = false;
            self.presentations = self.presentations.saturating_add(1);
        }
        Ok(())
    }
}
pub fn open(
    control_path: Option<PathBuf>,
    directory: Option<td_taskmgr::format::Text<4096>>,
) -> io::Result<()> {
    let work = || -> Result<()> {
        let control = control_path
            .as_deref()
            .map(td_ui::control_socket::Socket::bind)
            .transpose()
            .map_err(error)?
            .map(td_ui::control_worker::Worker::start)
            .transpose()
            .map_err(error)?;
        let endpoint = td_ui::wayland::endpoint(
            std::env::var_os("WAYLAND_SOCKET"),
            std::env::var_os("WAYLAND_DISPLAY"),
            std::env::var_os("XDG_RUNTIME_DIR"),
        )?;
        let stream = td_ui::wayland::connect(endpoint)?;
        let mut window = Window::new(stream, std::env::temp_dir(), control)?;
        if directory.is_some() {
            window.profile.open(crate::profile::Target {
                at: None,
                directory,
            });
        }
        window.typeface = td_ui::pinned_face::load_or_note(
            "td-taskmgr",
            std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
        );
        let (theme, notice) = td_ui::theme_file::Kept::host("td-taskmgr");
        window.theme = theme;
        if let Some(notice) = notice {
            let _ = writeln!(io::stderr().lock(), "td-taskmgr: {notice}");
        }
        td_ui::client::run(&mut window)
    };
    work().map_err(io::Error::other)
}
pub fn preview(width: usize, height: usize) -> io::Result<()> {
    let budget = Budget::new(LIMIT).map_err(io::Error::other)?;
    let surface = Surface::new(width, height, Scale::default()).map_err(io::Error::other)?;
    let mut state = State::new(&budget, surface).map_err(io::Error::other)?;
    let mut collector = td_taskmgr::collector::Collector::new(&budget, 1)?;
    for _ in 0..2 {
        let batch = collector.sample(&std::sync::atomic::AtomicBool::new(false))?;
        let now = batch.ended_ns;
        state.update(
            td_taskmgr::worker::Update {
                batch: Some(batch),
                skipped: 0,
                failure: None,
            },
            now,
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let font = td_ui::font::pinned().map_err(io::Error::other)?;
    let mut pixels = vec![0u8; surface.width * surface.height * 4];
    let mut raster =
        Raster::new(&mut pixels, &font, surface, surface.width * 4).map_err(io::Error::other)?;
    state.emit(surface.bounds(), &mut |draw| raster.draw(draw));
    let mut scratch = [0; Surface::PPM_HEADER_BYTES];
    let (header, body) = XrgbBuffer::new(&mut pixels, surface, surface.width * 4)
        .and_then(|buffer| buffer.ppm_parts(&mut scratch))
        .map_err(io::Error::other)?;
    let mut output = io::stdout().lock();
    output.write_all(header)?;
    output.write_all(body)
}
