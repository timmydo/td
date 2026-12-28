//! Wayland presentation and input, with an optional asynchronous file session.

use crate::control::ControlAnswer;
use crate::control_jobs::{
    input_wait, poll_wait, spelling_wait, ControlTurn, ReloadOutcome, CONTROL_JOBS_PER_TURN,
};
use crate::font::Font;
use crate::wire::Message;
use std::collections::VecDeque;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use td_ui::client::{run, App, Client, ClipboardEvent, Handled, KeyboardEvent, Tag};
use td_ui::data::{PLAIN, UTF8};
use td_ui::editor::{Controller, Event, Outcome};
use td_ui::editor_dialog::{Close, Closed, Conflict, Scope, Target};
use td_ui::editor_keys::Profile;
use td_ui::editor_render::{Geometry, Label};
use td_ui::keys::{Overlay, Step};
use td_ui::raster::Raster;
use td_ui::wayland::{connect, endpoint};

type Result<T> = std::result::Result<T, String>;

fn error(value: impl std::fmt::Display) -> String {
    value.to_string()
}

/// The editor owns no Wayland objects of its own: the seat's devices and
/// the clipboard's are the client's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Object {}

impl Tag for Object {
    fn retired(self) -> bool {
        match self {}
    }
}

/// The editor's half of the clipboard: the text behind the client's live
/// source, and the transfers in flight.
#[derive(Default)]
struct Clipboard {
    text: Option<std::sync::Arc<str>>,
    incoming: Option<crate::transfer::Incoming>,
    incoming_target: Option<(
        td_ui::editor_model::TabId,
        u64,
        td_ui::editor_model::Selection,
    )>,
    /// Whether the paste arriving is the path question's, not the
    /// document's.
    incoming_prompt: bool,
    outgoing: Option<crate::transfer::Outgoing>,
}

/// The editor's pointer gesture over the client's pointer: the last
/// position, the held left button and the wheel accumulator.
#[derive(Default)]
struct Pointer {
    x: i32,
    y: i32,
    held: bool,
    wheel: td_ui::pointer::Wheel,
    wheel_target: Option<Target>,
    wheel_context: Option<Target>,
}

struct Window {
    client: Client<Object>,
    ui: Controller,
    font: Font,
    /// The outline face a live window draws its text in; `None` draws the
    /// bitmap face, as every test and preview does.
    typeface: Option<td_ui::typeface::Typeface>,
    /// The theme a live window paints in and the file it is kept in;
    /// `SAND` with no file, as every test and preview paints.
    theme: td_ui::theme_file::Kept,
    /// Why the theme file was not read, said with the keymap's readiness
    /// or its failure, since the keymap's own notices replace any said
    /// before them; a window that never hears its keymap never says it.
    theme_notice: Option<String>,
    labels: Vec<(td_ui::editor_model::TabId, &'static str)>,
    pointer: Pointer,
    control_pointer: Option<td_ui::editor_model::RevisionPoint>,
    frames: crate::control_frame::Frames,
    clock: u64,
    notice: Option<std::borrow::Cow<'static, str>>,
    /// The browser command a followed link is opened with; none, as in
    /// production, is `BROWSER` then `xdg-open` (`td_ui::open`).
    browser: Option<String>,
    quitting: bool,
    files: Option<crate::session::Session>,
    prompt: Option<PathPrompt>,
    path_completion: Option<crate::path_completion::Worker>,
    last_completion: u64,
    closing: Option<Close>,
    last_dialog_id: u64,
    closing_save: bool,
    conflict: Option<Conflict>,
    reloading: Option<Target>,
    menu: Option<crate::menu::Menu>,
    /// The key list `td_ui::keys::CHORD` shows over the frame, which takes
    /// the keyboard while it is open.
    key_list: Overlay,
    clipboard: Clipboard,
    activation_serial: Option<u32>,
    search: Option<crate::search::Prompt>,
    number: Option<crate::number::Prompt>,
    command: Option<crate::command::Prompt>,
    replace: Option<crate::replace::Prompt>,
    searches: td_ui::editor_search::History,
    spelling: crate::spelling::WindowState,
    control_jobs: crate::control_jobs::Jobs,
    control_file_job: Option<ControlFile>,
    control_input_error: Option<String>,
    control: Option<crate::control::Worker>,
    frame_waiters: VecDeque<crate::control::Job>,
    control_cleanup_error: Option<String>,
}

enum ControlFile {
    Delete(u64),
    Mkdir(u64),
    Copy(u64),
    Open(u64),
    Save(u64),
    Reload(u64),
    Dictionary(u64),
    Rename(u64),
}

enum PathAction {
    Delete(DeletePrompt),
    Mkdir(crate::files::DirectorySource),
    Copy(crate::files::RenameSource),
    Open,
    Dictionary,
    Rename(crate::files::RenameSource),
    Save {
        tab: td_ui::editor_model::TabId,
        revision: u64,
    },
}
struct PathPrompt {
    action: PathAction,
    text: td_ui::entry_model::EntryModel,
    identity: Option<PathIdentity>,
    completion: crate::path_completion::State,
    /// Whether the paste arriving is this question's.
    pasting: bool,
}
struct PathIdentity {
    id: u64,
    point: td_ui::editor_model::RevisionPoint,
}

struct DeletePrompt {
    plan: crate::files::DeletePlan,
    page: usize,
}

impl DeletePrompt {
    fn lines(&self, columns: usize, page: usize) -> td_editor_model::review::Page {
        td_editor_model::review::Page::scan(
            self.plan
                .paths()
                .map(|path| path.as_os_str().as_encoded_bytes()),
            columns,
            page,
        )
    }

    fn page(&mut self, backward: bool, columns: usize) {
        let last = self.lines(columns, 0).last();
        let page = self.page.min(last);
        self.page = if backward {
            page.saturating_sub(1)
        } else {
            page.saturating_add(1).min(last)
        };
    }

    fn notice(&self, text: &str, columns: usize) -> String {
        let total = self.lines(columns, 0).total;
        let page = self.page.min(total.saturating_sub(1) / 2);
        let preview = self.lines(columns, page);
        format!(
            "Delete {} permanently; NO UNDO\nPage {}/{}; PgUp/PgDn\n{preview}\nType DELETE+Return; Esc cancels\n{}|",
            self.plan.len(),
            page + 1,
            total.div_ceil(2),
            text.chars().take(16).collect::<String>()
        )
    }
}
impl PathPrompt {
    fn new(action: PathAction, identity: Option<PathIdentity>) -> Option<Self> {
        Some(Self {
            action,
            text: crate::path_entry::field().ok()?,
            identity,
            completion: crate::path_completion::State::Idle,
            pasting: false,
        })
    }

    fn completion_notice(
        &self,
        columns: usize,
        rows: usize,
        paused: &str,
        closing: bool,
    ) -> String {
        let columns = columns.clamp(1, 72);
        let action = match self.action {
            PathAction::Open => "Open",
            PathAction::Dictionary => "Dictionary",
            PathAction::Save { .. } => "Save As",
            PathAction::Rename(_) => "Rename / Move",
            PathAction::Delete(_) => "Delete",
            PathAction::Mkdir(_) => "New Directory",
            PathAction::Copy(_) => "Copy File",
        };
        let header = if !paused.is_empty() {
            paused.to_string()
        } else if closing {
            "Save before close; Esc/C-g cancels ALL closing".into()
        } else {
            format!("{action}: Enter submits; Esc cancels; Tab/Up/Down chooses")
        };
        let escaped: String = self
            .text
            .text()
            .chars()
            .flat_map(char::escape_debug)
            .collect();
        let start = escaped
            .char_indices()
            .rev()
            .nth(columns.saturating_sub(2))
            .map_or(0, |(i, _)| i);
        let entry = if columns == 1 {
            "|".into()
        } else {
            format!("{}|", escaped.get(start..).unwrap_or_default())
        };
        format!("{header}\n{entry}\n{}", self.completion.notice(rows))
            .lines()
            .take(3 + rows)
            .map(|line| line.chars().take(columns).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The question and, last, its text about the caret. The full literal
    /// value, never this presentation, is passed to the worker.
    fn notice(&self) -> String {
        let shown = crate::path_entry::Shown::of(&self.text);
        let action = match &self.action {
            PathAction::Open => "Open",
            PathAction::Dictionary => "Dictionary (read only)",
            PathAction::Delete(review) => return review.notice(self.text.text(), 64),
            PathAction::Mkdir(_) => return format!(
                "New directory in this tab\nNew basename only; existing names refused\nReturn: submit; Escape/Ctrl+G: cancel; Ctrl+U: clear\n{shown}"
            ),
            PathAction::Save { .. } => "Save As (new path only)",
            PathAction::Copy(source) | PathAction::Rename(source) => {
                let label: String = format!(
                    "{:?}",
                    source
                        .path()
                        .file_name()
                        .unwrap_or(source.path().as_os_str())
                )
                .chars()
                .take(80)
                .collect();
                let action = if matches!(self.action, PathAction::Copy(_)) {
                    "Copy on-disk file"
                } else {
                    "Rename / Move"
                };
                return format!(
                    "{action} {label}\nAbsolute or directory-relative filename; never overwrites\nTab: complete; Return: submit; Esc/C-g: cancel\n{shown}"
                );
            }
        };
        format!(
            "{action}: literal path; Tab completes; no shell expansion\nReturn: submit; Escape/Ctrl+G: cancel; Ctrl+U: clear\n{shown}"
        )
    }
}

impl Window {
    fn new(stream: UnixStream, temporary: PathBuf) -> Result<Self> {
        let mut ui = Controller::default();
        let first = match ui.dispatch(Event::Load(b"td-editor scratch preview -- NO SAVE\n\nYou can type, select, undo and switch tabs with the keyboard.\nCtrl+Tab switches tabs. Emacs: M-q fills a paragraph.\n\nMouse selection, tab clicks, scrolling and menus work. F10 opens menus. Clipboard needs data-device v3. Open, Save and spelling are not connected.\nUse --keys=emacs or --keys=windows at startup.\n\nUnicode scalars: caf\xc3\xa9, na\xc3\xafve, \xce\xbb.\n\tTabs advance to eight-column stops.\n\nClosing dirty text asks for explicit discard. Do not use as $EDITOR.\nProcess termination still loses scratch text; keep nothing important here.\n")).map_err(error)? {
            Outcome::Created(tab) => tab, _ => return Err("preview fixture creation".into()),
        };
        let second = match ui
            .dispatch(Event::Load(b"A second tab, for the rendering fixture.\n"))
            .map_err(error)?
        {
            Outcome::Created(tab) => tab,
            _ => return Err("preview fixture creation".into()),
        };
        ui.dispatch(Event::SelectTab(first)).map_err(error)?;
        ui.dispatch(Event::Focus(false)).map_err(error)?;
        let mut client = Client::new(stream, temporary)?;
        client.retry_live_pool_writes();
        Ok(Self {
            client,
            ui,
            font: crate::font::pinned()?,
            typeface: None,
            theme: td_ui::theme_file::Kept::default(),
            theme_notice: None,
            labels: vec![(first, "Scratch (no save)"), (second, "Second tab")],
            pointer: Pointer::default(),
            control_pointer: None,
            frames: crate::control_frame::Frames::default(),
            clock: 0,
            notice: None,
            browser: None,
            quitting: false,
            files: None,
            prompt: None,
            path_completion: None,
            last_completion: 0,
            closing: None,
            last_dialog_id: 0,
            closing_save: false,
            conflict: None,
            reloading: None,
            menu: None,
            key_list: Overlay::default(),
            clipboard: Clipboard::default(),
            activation_serial: None,
            search: None,
            number: None,
            command: None,
            replace: None,
            searches: td_ui::editor_search::History::default(),
            spelling: crate::spelling::WindowState::default(),
            control_jobs: crate::control_jobs::Jobs::default(),
            control_file_job: None,
            control_input_error: None,
            control: None,
            frame_waiters: VecDeque::new(),
            control_cleanup_error: None,
        })
    }

    fn initialize(&mut self) -> Result<()> {
        if self.client.seat().is_none() {
            if self.files.is_some() {
                return Err("file window requires wl_seat v5+".into());
            }
            self.notify("No wl_seat v5+; scratch input unavailable");
        }
        // The machine a save lands on is named wherever the window is.
        let remote = self
            .files
            .as_ref()
            .and_then(|files| files.remote())
            .map(|remote| format!("td-editor — {} — experimental file window", remote.label()));
        self.client
            .set_title(match (&remote, self.files.is_some()) {
                (Some(title), _) => title,
                (None, true) => "td-editor — experimental file window",
                (None, false) => "td-editor — scratch preview (NO SAVE)",
            })?;
        self.client.set_app_id("td-editor")?;
        self.client.commit()
    }

    fn event(&mut self, message: Message) -> Result<()> {
        let result = self.event_inner(message);
        self.sync_prompt_layout()?;
        self.cancel_stale_paste();
        self.searches.observe(self.ui.editor());
        self.frames
            .invalidate(self.spelling.observe(self.ui.editor()));
        self.observe_control_jobs();
        self.underline_link();
        result
    }

    fn event_inner(&mut self, message: Message) -> Result<()> {
        match self.client.handle(&message, self.clock)? {
            Handled::Done => Ok(()),
            Handled::Bound => self.initialize(),
            Handled::Configure { size, serial } => {
                self.menu = None;
                if let Some((width, height)) = size {
                    let current = self.ui.geometry();
                    self.ui
                        .dispatch(Event::Resize {
                            width: if width == 0 {
                                current.dimensions().0
                            } else {
                                width as usize
                            },
                            height: if height == 0 {
                                current.dimensions().1
                            } else {
                                height as usize
                            },
                            scale: 1,
                        })
                        .map_err(|e| format!("Wayland configure geometry: {e}"))?;
                    self.key_list.lay_out(self.ui.geometry().surface());
                }
                self.client.acknowledge(serial)?;
                self.frames.invalidate(true);
                Ok(())
            }
            Handled::CloseRequested => {
                self.close();
                Ok(())
            }
            Handled::FrameDone => self.frames.complete().map_err(error),
            Handled::GlobalRemoved { required: true, .. } => {
                Err("required Wayland global was removed".into())
            }
            Handled::GlobalRemoved { .. } => Ok(()),
            Handled::Capabilities { keyboard, pointer } => {
                if !pointer {
                    self.pointer_lost()?;
                }
                if !keyboard {
                    self.keyboard_lost()?;
                    self.notify("Seat has no keyboard; scratch text retained");
                }
                Ok(())
            }
            Handled::SeatRemoved => {
                self.keyboard_lost()?;
                self.pointer_lost()?;
                self.release_clipboard();
                self.notify("Seat removed; scratch text retained");
                Ok(())
            }
            Handled::Keyboard(event) => self.keyboard_event(event),
            Handled::Pointer(event) => self.pointer_event(event),
            Handled::Clipboard(event) => self.clipboard_event(event),
            // The editor never asks for the primary selection.
            Handled::Primary(_) => Ok(()),
            Handled::Unhandled => Err(format!(
                "unexpected Wayland event {}:{}",
                message.object, message.opcode
            )),
        }
    }

    /// The client's clipboard outcomes: the editor's half of each.
    fn clipboard_event(&mut self, event: ClipboardEvent) -> Result<()> {
        match event {
            ClipboardEvent::Selection => {
                if self.clipboard.incoming.take().is_some() {
                    self.notify("Paste cancelled: clipboard offer changed.");
                }
                self.refresh_menu();
                self.frames.invalidate(true);
            }
            ClipboardEvent::Send(right) => {
                if self.clipboard.outgoing.is_some() {
                    // A busy send drops exactly its right.
                    drop(right);
                    return Ok(());
                }
                // The client's live source and this text are set together by
                // `offer_clipboard` and cleared together on `Cancelled` and
                // release, so a send without text is the editor's own fault.
                let text = self
                    .clipboard
                    .text
                    .clone()
                    .ok_or("clipboard source disappeared")?;
                match crate::transfer::Outgoing::begin(right, text, self.clock) {
                    Ok(transfer) => self.clipboard.outgoing = Some(transfer),
                    Err(e) => self.notify(format!("Clipboard send refused: {e}")),
                }
            }
            // An already-started send retains its immutable snapshot.
            ClipboardEvent::Cancelled => self.clipboard.text = None,
            ClipboardEvent::Released => self.release_clipboard(),
        }
        Ok(())
    }

    fn notify(&mut self, detail: impl AsRef<str>) {
        self.notice = Some(std::borrow::Cow::Owned(
            detail
                .as_ref()
                .chars()
                .take(512)
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect(),
        ));
        self.frames.invalidate(true);
    }

    fn notify_limit(&mut self, message: &'static str) {
        self.notice = Some(std::borrow::Cow::Borrowed(message));
        self.frames.invalidate(true);
    }

    fn close(&mut self) {
        self.search = None;
        self.number = None;
        self.command = None;
        self.replace = None;
        self.searches.cancel_wrap();
        self.clipboard.incoming = None;
        self.menu = None;
        self.stop_pointer();
        self.client.cancel_repeat();
        if self.files.is_some() {
            let _ = self.start_close(Scope::Window);
            return;
        }
        self.prompt = None;
        if self.ui.editor().tabs().any(|(_, doc)| doc.dirty()) {
            self.quitting = true;
            self.frames.invalidate(true);
        } else {
            self.client.close();
        }
    }

    /// The client released the keyboard, or the seat with it: the editor
    /// drops what focus and a map allowed and keeps every document.
    fn keyboard_lost(&mut self) -> Result<()> {
        self.searches.cancel_wrap();
        self.clipboard_focus_lost();
        self.menu = None;
        self.ui.dispatch(Event::Focus(false)).map_err(error)?;
        self.frames.invalidate(true);
        Ok(())
    }

    /// The client released the pointer: the gesture ends without touching
    /// keyboard focus or the selection.
    fn pointer_lost(&mut self) -> Result<()> {
        self.pointer = Pointer::default();
        self.control_pointer = None;
        self.ui.dispatch(Event::CancelPointer).map_err(error)?;
        Ok(())
    }

    fn pointer_modal(&self) -> bool {
        self.quitting
            || self.search.is_some()
            || self.number.is_some()
            || self.command.is_some()
            || self.replace.is_some()
            || self.prompt.is_some()
            || self.closing.is_some()
            || self.conflict.is_some()
            || self.reloading.is_some()
    }

    fn clear_pointer_gesture(&mut self) {
        self.control_pointer = None;
        self.pointer.held = false;
        self.pointer.wheel = td_ui::pointer::Wheel::default();
        self.pointer.wheel_target = None;
        self.pointer.wheel_context = None;
    }

    fn stop_pointer(&mut self) {
        self.clear_pointer_gesture();
        if let Err(e) = self.ui.dispatch(Event::CancelPointer) {
            self.notify(format!("Pointer reset refused: {e}"));
        }
    }

    /// The live pointer's event, decoded by the client, which showed the
    /// pointer image on enter and keeps the enter serial.
    fn pointer_event(&mut self, event: td_ui::pointer::Event) -> Result<()> {
        use td_ui::pointer::Event as P;
        if self.control_pointer.is_some() {
            self.stop_pointer();
        }
        // The open key list keeps the pointer inert itself, and keeps the
        // wheel it scrolls by.
        if self.pointer_modal() && !self.key_list.is_open() {
            self.stop_pointer();
        }
        match event {
            P::Enter { x, y, .. } => {
                self.pointer.x = x;
                self.pointer.y = y;
                self.stop_pointer();
            }
            P::Leave(_) => {
                self.frames.invalidate(self.menu.take().is_some());
                self.stop_pointer();
            }
            P::Motion(x, y) => {
                self.pointer.x = x;
                self.pointer.y = y;
                if !self.key_list.is_open() && !self.menu_hover(x, y) {
                    self.pointer_action(td_ui::editor::PointerPhase::Move)?;
                }
            }
            // A left press closes the key list over the frame, whatever
            // menu or prompt is under it, and reaches nothing else; the
            // release after it ends nothing, as opening ended any drag.
            P::Button {
                button: 0x110,
                pressed,
                ..
            } if self.client.entered().is_some() && self.key_list.is_open() => {
                if pressed && self.key_list.press() == Step::Closed {
                    // A reading key held under the click stops with the
                    // list rather than repeating into the editor.
                    self.client.cancel_repeat();
                    self.frames.invalidate(true);
                }
            }
            P::Button {
                button: 0x110,
                pressed,
                serial,
            } if self.client.entered().is_some() && !self.pointer_modal() => {
                if pressed != self.pointer.held {
                    self.pointer.held = pressed;
                    self.activation_serial = pressed.then_some(serial);
                    self.pointer_action(if pressed {
                        td_ui::editor::PointerPhase::Press
                    } else {
                        td_ui::editor::PointerPhase::Release
                    })?;
                    self.activation_serial = None;
                }
            }
            P::Axis(..) | P::Source(_) | P::Stop(_) | P::Discrete(..)
                if self.client.entered().is_some() && self.key_list.is_open() =>
            {
                self.pointer.wheel_target = None;
                self.pointer.wheel.update(event)?;
            }
            P::Axis(..) | P::Source(_) | P::Stop(_) | P::Discrete(..)
                if self.client.entered().is_some()
                    && !self.pointer_modal()
                    && self.menu.is_none() =>
            {
                if self.pointer.wheel_target.is_none() {
                    let target = self.ui.editor().active().and_then(|tab| {
                        self.ui.editor().document(tab).ok().map(|doc| Target {
                            tab,
                            revision: doc.revision(),
                        })
                    });
                    if target != self.pointer.wheel_context {
                        self.pointer.wheel = td_ui::pointer::Wheel::default();
                        self.pointer.wheel_context = target;
                    }
                    self.pointer.wheel_target = target;
                }
                self.pointer.wheel.update(event)?;
            }
            P::Frame => {
                let (rows, columns) = self.pointer.wheel.frame();
                if self.key_list.is_open() {
                    // Rows scroll the open list; columns are dropped.
                    self.pointer.wheel_target = None;
                    if rows != 0 {
                        self.key_list.wheel(rows, self.ui.geometry().surface());
                        self.frames.invalidate(true);
                    }
                } else if let Some(Target { tab, revision }) = self.pointer.wheel_target.take() {
                    if (rows != 0 || columns != 0)
                        && !self.pointer_modal()
                        && self.ui.editor().active() == Some(tab)
                    {
                        self.decoded_scroll(tab, revision, rows, columns);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn large_request(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
        request: crate::large::Request,
    ) {
        if let Some(files) = self.files.as_mut() {
            if !files.busy() {
                self.client.cancel_repeat();
                if let Err(detail) = files.page(&self.ui, tab, revision, request) {
                    self.notify(detail);
                } else {
                    self.notify("Reading large file...");
                }
            } else {
                self.notify("File operation pending. Escape cancels a large file scan.");
            }
        }
    }

    fn large_edge(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
        backward: bool,
    ) -> bool {
        let Some(span) = self.files.as_ref().and_then(|f| f.span(tab)) else {
            return false;
        };
        let Ok(view) = self.ui.tab_view(tab) else {
            return false;
        };
        if view.revision != revision {
            return false;
        }
        let first = view.viewport.origin().row;
        let request = if backward && first == 0 && span.start > 0 {
            crate::large::Request::Before(span.start)
        } else if !backward
            && first.saturating_add(view.viewport.dimensions().1) >= view.metrics.rows
            && span.end < span.total
        {
            crate::large::Request::At(span.end)
        } else {
            return false;
        };
        self.large_request(tab, revision, request);
        true
    }

    fn decoded_scroll(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
        rows: isize,
        columns: isize,
    ) {
        if rows != 0 && self.large_edge(tab, revision, rows < 0) {
            return;
        }
        let before = self.ui.generation();
        match self.ui.dispatch(Event::Scroll {
            tab,
            revision,
            rows,
            columns,
        }) {
            Ok(_) | Err(crate::Error::MissingTab | crate::Error::StaleRevision) => {}
            // Native input may exhaust the controller; remote admission reserves headroom.
            Err(e) => self.notify(format!("Scroll refused: {e}")),
        }
        self.frames.invalidate(before != self.ui.generation());
    }

    fn menu_hover(&mut self, x: i32, y: i32) -> bool {
        if self.menu.is_none() {
            return false;
        }
        if let Err(error) = self.menu_event(td_ui::menus::Event::Move {
            x: i64::from(x).div_euclid(256),
            y: i64::from(y).div_euclid(256),
        }) {
            self.menu = None;
            self.notify(format!("Menu cancelled: {error}"));
        }
        true
    }

    fn pointer_action(&mut self, phase: td_ui::editor::PointerPhase) -> Result<()> {
        let held = self.client.input().held();
        if held.control
            && phase == td_ui::editor::PointerPhase::Press
            && self.menu.is_none()
            && self.follow_link()
        {
            self.pointer.held = false;
            // The followed press is no click: the next press starts anew.
            let _ = self.ui.dispatch(Event::CancelPointer);
            return Ok(());
        }
        let extend = held.shift;
        self.decoded_pointer_action(phase, self.pointer.x, self.pointer.y, extend)
    }

    /// Points the underline at the link under the pointer while Control
    /// is held over the surface, the window focused, where a Control-press
    /// would follow it: no menu open and no prompt taking the pointer.
    fn underline_link(&mut self) {
        let held = self.client.entered().is_some() && self.client.input().held().control;
        let at = (held && self.menu.is_none() && !self.pointer_modal()).then(|| {
            (
                i64::from(self.pointer.x).div_euclid(256),
                i64::from(self.pointer.y).div_euclid(256),
            )
        });
        if self.ui.hover_link(at) {
            self.frames.invalidate(true);
        }
    }

    /// A Control-press over a link in the active document's text opens it
    /// in the browser and is no press of the document's: whether it was
    /// over one.
    fn follow_link(&mut self) -> bool {
        let x = i64::from(self.pointer.x).div_euclid(256);
        let y = i64::from(self.pointer.y).div_euclid(256);
        let Some(tab) = self.ui.editor().active() else {
            return false;
        };
        let Ok(doc) = self.ui.editor().document(tab) else {
            return false;
        };
        let Ok(Some(range)) = self.ui.link_at(tab, doc.revision(), x, y) else {
            return false;
        };
        let Some(link) = doc.text().get(range).map(str::to_owned) else {
            return false;
        };
        match td_ui::open::link(&link, self.browser.as_deref()) {
            Ok(program) => self.notify(format!("Opened {link} with {program}")),
            Err(why) => self.notify(format!("Link not opened: {why}")),
        }
        true
    }

    fn decoded_pointer_action(
        &mut self,
        phase: td_ui::editor::PointerPhase,
        fixed_x: i32,
        fixed_y: i32,
        extend: bool,
    ) -> Result<()> {
        let raw_x = i64::from(fixed_x).div_euclid(256);
        let raw_y = i64::from(fixed_y).div_euclid(256);
        if phase == td_ui::editor::PointerPhase::Press && self.menu_pointer(raw_x, raw_y)? {
            self.pointer.held = false;
            return Ok(());
        }
        if self.menu.is_some() {
            return Ok(());
        }
        let Some(tab) = self.ui.editor().active() else {
            return Ok(());
        };
        let revision = self.ui.editor().document(tab).map_err(error)?.revision();
        let geometry = self.ui.geometry();
        let x = raw_x;
        let y = raw_y;
        let area = geometry.document();
        // Keep chrome hit boxes on integer pixels; inside text preserve strict
        // midpoint ties even for signed 24.8 subpixel coordinates.
        let text = x >= area.x
            && x < area.x + i64::from(area.width)
            && y >= area.y
            && y < area.y + i64::from(area.height);
        if text
            && phase == td_ui::editor::PointerPhase::Press
            && self.ui.editor().document(tab).map_err(error)?.directory()
        {
            let (columns, rows) = geometry.grid();
            let full_row = ((y - area.y) as usize) < rows * 16 * geometry.scale().value();
            if columns != 0 && full_row {
                let row = self.ui.tab_view(tab).map_err(error)?.viewport.origin().row
                    + (y - area.y) as usize / (16 * geometry.scale().value());
                let path = self
                    .files
                    .as_ref()
                    .and_then(|files| files.directory(tab))
                    .and_then(|directory| directory.entry(row));
                if let Some(path) = path {
                    self.browse_directory(tab, revision, path, extend);
                }
                self.pointer.held = false;
            }
            return Ok(());
        }
        let x =
            if !self.ui.scrollbar_drag() && (text || phase != td_ui::editor::PointerPhase::Press) {
                let ceil = x + i64::from(fixed_x.rem_euclid(256) != 0);
                if text {
                    ceil.min(area.x + i64::from(area.width) - 1)
                } else {
                    ceil
                }
            } else {
                x
            };
        let before = self.ui.generation();
        let outcome = match self.ui.dispatch(Event::Pointer {
            tab,
            revision,
            phase,
            x,
            cell_x: raw_x,
            y,
            extend,
        }) {
            Ok(outcome) => outcome,
            Err(detail) => {
                self.stop_pointer();
                self.notify(format!("Pointer refused: {detail}"));
                return Ok(());
            }
        };
        self.frames.invalidate(before != self.ui.generation());
        if !matches!(outcome, Outcome::Ignored) {
            self.client.cancel_repeat();
        }
        if let Outcome::Request {
            name: "close-tab",
            tab,
            revision,
        } = outcome
        {
            self.close_tab(tab, revision);
        }
        Ok(())
    }

    /// The live keyboard's event, which the client already applied to its
    /// map, focus, snapshot and held keys.
    fn keyboard_event(&mut self, event: KeyboardEvent) -> Result<()> {
        match event {
            KeyboardEvent::Keymap(result) => {
                self.menu = None;
                self.clipboard.incoming = None;
                self.searches.cancel_wrap();
                self.ui.dispatch(Event::Focus(false)).map_err(error)?;
                match result {
                    Ok(()) => {
                        self.ui
                            .dispatch(Event::Focus(self.client.input().focused))
                            .map_err(error)?;
                        self.notify(
                            "Keymap compiled; waiting for focus/modifier snapshot. \
                             Tap and release Shift if needed.",
                        );
                    }
                    Err(detail) => match self.theme_notice.take() {
                        Some(theme) => self.notify(format!("Keyboard disabled: {detail} {theme}")),
                        None => self.notify(format!("Keyboard disabled: {detail}")),
                    },
                }
                self.frames.invalidate(true);
            }
            KeyboardEvent::Focus(true) => {
                self.ui
                    .dispatch(Event::Focus(self.client.input().map.is_some()))
                    .map_err(error)?;
                self.frames.invalidate(true);
            }
            KeyboardEvent::Focus(false) => {
                self.searches.cancel_wrap();
                self.clipboard_focus_lost();
                self.menu = None;
                self.ui.dispatch(Event::Focus(false)).map_err(error)?;
                self.frames.invalidate(true);
            }
            KeyboardEvent::Ready => {
                let ready = if self.files.is_some() {
                    "Keymap ready. Experimental file window."
                } else {
                    "Keymap ready. Scratch only: no Save."
                };
                match self.theme_notice.take() {
                    Some(theme) => self.notify(format!("{ready} {theme}")),
                    None => self.notify(ready),
                }
            }
            KeyboardEvent::Key {
                serial,
                key,
                stroke,
            } => {
                // The toolkit's theme chord is the window's, taken from the
                // keyboard alone: neither the editor nor the control
                // socket's keys reach it.
                if stroke.chord == td_ui::theme::CHORD {
                    if let Err(why) = self.theme.advance() {
                        self.notify(why);
                    }
                    self.frames.invalidate(true);
                    return Ok(());
                }
                // The key list, open, takes every other press, menus and
                // prompts under it hearing nothing until it closes; its
                // reading keys repeat. `keys::CHORD` opens it.
                if self.key_list.is_open() {
                    let step = self.list_key(&stroke.chord);
                    if stroke.repeat && step == Step::Moved {
                        self.client.arm(key, self.clock);
                    }
                    return Ok(());
                }
                if stroke.chord == td_ui::keys::CHORD {
                    self.show_keys();
                    return Ok(());
                }
                self.activation_serial = Some(serial);
                if self.chord(&stroke.chord, false)? && stroke.repeat {
                    self.client.arm(key, self.clock);
                }
                self.activation_serial = None;
            }
            KeyboardEvent::Refused(detail) => self.notify(detail),
            // The editor shows no hints; held roles matter only under a key.
            KeyboardEvent::Held(_) => {}
        }
        Ok(())
    }

    /// Opens the key list from its top with the active profile's keys
    /// over whatever menu or prompt is showing. A drag under way ends
    /// first, as the list takes the pointer.
    fn show_keys(&mut self) {
        self.stop_pointer();
        let sections = self.key_sections();
        self.key_list.open(sections, self.ui.geometry().surface());
        self.frames.invalidate(true);
    }

    /// The menus' bound items and the keys beside them, for the profile
    /// in force; a directory listing's first when one is active.
    fn key_sections(&self) -> Vec<td_ui::keys::Section> {
        let editor = self.ui.editor();
        let in_listing = editor
            .active()
            .and_then(|tab| editor.document(tab).ok())
            .is_some_and(|doc| doc.directory());
        crate::menu::key_sections(
            self.ui.keys().profile(),
            self.files.is_some() || in_listing,
            in_listing,
        )
    }

    /// A chord the open key list takes in the editor's stead.
    fn list_key(&mut self, chord: &str) -> Step {
        let step = self.key_list.key(chord, self.ui.geometry().surface());
        self.frames.invalidate(step != Step::Kept);
        step
    }

    fn chord(&mut self, chord: &str, repeated: bool) -> Result<bool> {
        let cancelled = matches!(chord, "Escape" | "C-g")
            && !repeated
            && self.files.as_mut().is_some_and(|f| f.cancel_scan());
        let result = self.chord_inner(chord, repeated);
        if cancelled {
            self.notify("Cancelling large file scan...");
        }
        self.sync_prompt_layout()?;
        result
    }

    fn chord_inner(&mut self, chord: &str, repeated: bool) -> Result<bool> {
        if self.control_pointer.is_some() {
            self.stop_pointer();
        }
        if matches!(chord, "Escape" | "C-g") && !repeated {
            self.clipboard.incoming = None;
            self.searches.cancel_wrap();
            self.frames.invalidate(self.spelling.cancel());
        }
        if self.quitting {
            if !repeated {
                match chord {
                    "C-d" => self.client.close(),
                    "Escape" | "C-g" => {
                        self.quitting = false;
                        self.frames.invalidate(true);
                    }
                    _ => {}
                }
            }
            return Ok(false);
        }
        if self.prompt.is_some() {
            self.path_chord(chord, repeated);
            return Ok(false);
        }
        if self.closing.is_some() {
            self.close_chord(chord, repeated);
            return Ok(false);
        }
        if self.conflict.is_some() || self.reloading.is_some() {
            self.conflict_chord(chord, repeated);
            return Ok(false);
        }
        if self.number.is_some() {
            self.number_chord(chord, repeated)?;
            return Ok(false);
        }
        if self.command.is_some() {
            self.command_chord(chord, repeated)?;
            return Ok(false);
        }
        if self.search.is_some() {
            self.search_chord(chord, repeated)?;
            return Ok(false);
        }
        if self.replace.is_some() {
            self.replace_chord(chord, repeated)?;
            return Ok(false);
        }
        if self.menu.is_some() {
            self.menu_chord(chord, repeated)?;
            return Ok(false);
        }
        if chord == "F10" {
            if !repeated {
                self.open_menu(crate::menu::Group::File)?;
            }
            return Ok(false);
        }
        if matches!(chord, "Escape" | "C-g") && self.notice.take().is_some() {
            self.frames.invalidate(true);
        }
        let Some(tab) = self.ui.editor().active() else {
            return Ok(false);
        };
        let doc = self.ui.editor().document(tab).map_err(error)?;
        let revision = doc.revision();
        let directory = doc.directory();
        if directory
            && !self.ui.keys().pending()
            && matches!(
                chord,
                "w" | "s" | "S" | "R" | "C" | "d" | "u" | "x" | "+" | "q"
            )
        {
            if !repeated {
                if chord == "q" {
                    self.close_tab(tab, revision);
                } else if chord == "w" {
                    self.clipboard_request("copy-entry-path", tab, revision)?;
                } else if chord == "R" {
                    self.rename_request(tab, revision);
                } else if chord == "x" {
                    self.delete_request(tab, revision);
                } else if chord == "+" {
                    self.mkdir_request(tab, revision);
                } else if chord == "C" {
                    self.copy_request(tab, revision);
                } else if matches!(chord, "d" | "u") {
                    self.mark_directory(tab, revision, chord == "d");
                } else {
                    let directory = self.files.as_ref().and_then(|files| files.directory(tab));
                    if let Some(directory) = directory {
                        let sort = if chord == "s" {
                            directory.sort.next()
                        } else {
                            directory.sort
                        };
                        let reverse = if chord == "S" {
                            !directory.reverse
                        } else {
                            directory.reverse
                        };
                        self.sort_directory(tab, revision, sort, reverse);
                    }
                }
            }
            return Ok(false);
        }
        if directory
            && !self.ui.keys().pending()
            && matches!(chord, "Return" | "S-Return" | "^" | "g")
        {
            if !repeated {
                let path = self
                    .files
                    .as_ref()
                    .and_then(|files| files.directory(tab))
                    .and_then(|directory| match chord {
                        "^" => Some(
                            directory
                                .path
                                .parent()
                                .unwrap_or(&directory.path)
                                .to_owned(),
                        ),
                        "g" => Some(directory.path.clone()),
                        _ => {
                            let doc = self.ui.editor().document(tab).ok()?;
                            let row = doc
                                .text()
                                .get(..doc.selection().caret)?
                                .bytes()
                                .filter(|b| *b == b'\n')
                                .count();
                            directory.entry(row)
                        }
                    });
                if let Some(path) = path {
                    self.browse_directory(tab, revision, path, chord == "S-Return");
                }
            }
            return Ok(false);
        }
        let mut document_chord = chord;
        if !self.ui.keys().pending() {
            if let Some(span) = self.files.as_ref().and_then(|f| f.span(tab)) {
                use crate::large::Request;
                let motion = match (self.ui.keys().profile(), chord) {
                    (Profile::Emacs, "C-f") => "Right",
                    (Profile::Emacs, "C-b") => "Left",
                    (Profile::Emacs, "C-p") => "Up",
                    (Profile::Emacs, "C-n") => "Down",
                    (Profile::Emacs, "M-<") => "C-Home",
                    (Profile::Emacs, "M->") => "C-End",
                    _ => chord,
                };
                if matches!(motion, "C-Home" | "C-End") {
                    document_chord = motion;
                }
                let request = match motion {
                    "C-Home" if span.start != 0 => Some(Request::At(0)),
                    "C-End" if span.end != span.total => Some(Request::Before(span.total)),
                    "Down" | "Right"
                        if doc.selection().caret == doc.text().len() && span.end < span.total =>
                    {
                        Some(Request::At(span.end))
                    }
                    "Up" | "Left" if doc.selection().caret == 0 && span.start != 0 => {
                        Some(Request::Before(span.start))
                    }
                    _ => None,
                };
                if let Some(request) = request {
                    self.large_request(tab, revision, request);
                    return Ok(false);
                }
                if matches!(chord, "PageUp" | "PageDown")
                    && self.large_edge(tab, revision, chord == "PageUp")
                {
                    return Ok(false);
                }
            }
        }
        if chord == "F7" {
            if !repeated {
                // The shared action already renders startup feedback.
                let _ = self.spelling_request(tab, revision);
            }
            return Ok(false);
        }
        if chord == "F6" {
            if !repeated {
                self.number_request(tab, revision, crate::number::Kind::Line)?;
            }
            return Ok(false);
        }
        let before = self.ui.generation();
        let result = self.ui.dispatch(Event::Key {
            tab,
            revision,
            chord: document_chord,
        });
        self.frames.invalidate(self.ui.generation() != before);
        match result {
            Ok(Outcome::Changed) => Ok(true),
            Ok(Outcome::Request { name: "quit", .. }) => {
                self.close();
                Ok(false)
            }
            Ok(Outcome::Request {
                name: "close-tab",
                tab,
                revision,
            }) => {
                self.close_tab(tab, revision);
                Ok(false)
            }
            Ok(Outcome::Request {
                name: "command-prompt",
                tab,
                revision,
            }) => {
                if !repeated {
                    self.command_request(tab, revision)?;
                }
                Ok(false)
            }
            Ok(Outcome::Request {
                name: "replace",
                tab,
                revision,
            }) => {
                if !repeated {
                    self.replace_request(tab, revision)?;
                }
                Ok(false)
            }
            Ok(Outcome::Request {
                name,
                tab,
                revision,
            }) if matches!(
                name,
                "find" | "find-backward" | "find-next" | "find-previous"
            ) =>
            {
                if !repeated {
                    self.search_request(name, tab, revision)?;
                }
                Ok(false)
            }
            Ok(Outcome::Request {
                name,
                tab,
                revision,
            }) if matches!(name, "cut" | "copy" | "paste") => {
                if !repeated {
                    self.clipboard_request(name, tab, revision)?;
                }
                Ok(false)
            }
            Ok(Outcome::Request {
                name,
                tab,
                revision,
            }) if self.files.is_some() && matches!(name, "open" | "save" | "save-as") => {
                self.file_request(name, tab, revision);
                Ok(false)
            }
            Ok(Outcome::Request { name, .. }) => {
                self.notify(format!(
                    "{name} is not connected in this {}. Escape dismisses.",
                    if self.files.is_some() {
                        "experimental window"
                    } else {
                        "scratch preview"
                    }
                ));
                Ok(false)
            }
            Ok(_) => Ok(false),
            Err(detail) => {
                self.notify(format!("Key refused: {detail}"));
                Ok(false)
            }
        }
    }

    fn tick(&mut self, now: u64, repeat: bool) -> Result<()> {
        if let Some((id, result)) = self
            .path_completion
            .as_mut()
            .and_then(|worker| worker.poll())
        {
            self.completed_path(id, result);
        }
        let active = self.ui.editor().active().and_then(|tab| {
            self.ui
                .editor()
                .document(tab)
                .ok()
                .map(|doc| (tab, doc.revision()))
        });
        if let Some(result) = self
            .files
            .as_mut()
            .and_then(|files| files.poll(&mut self.ui))
        {
            let mut job_error = None;
            if let Some(job) = self.control_file_job.take() {
                // Session completes the single file job on this UI thread.
                let outcome = match job {
                    ControlFile::Open(id) => {
                        // Open success follows selection or creation of its tab.
                        let opened = result.as_ref().map_err(|error| error.code).and_then(|_| {
                            self.ui
                                .editor()
                                .active()
                                .ok_or(crate::Error::MissingTab)
                                .and_then(|tab| {
                                    Ok(Target {
                                        tab,
                                        revision: self.ui.editor().document(tab)?.revision(),
                                    })
                                })
                        });
                        self.control_jobs.opened(id, opened)
                    }
                    ControlFile::Save(id) => self
                        .control_jobs
                        .saved(id, result.as_ref().map(|_| ()).map_err(|error| error.code)),
                    ControlFile::Reload(id) => self.control_jobs.reloaded(
                        id,
                        result
                            .as_ref()
                            .map(|_| ReloadOutcome::Complete)
                            .map_err(|error| error.code),
                    ),
                    ControlFile::Dictionary(id) => self
                        .control_jobs
                        .dictionary(id, result.as_ref().map(|_| ()).map_err(|error| error.code)),
                    ControlFile::Rename(id) => self
                        .control_jobs
                        .renamed(id, result.as_ref().map(|_| ()).map_err(|error| error.code)),
                    ControlFile::Delete(id) => self
                        .control_jobs
                        .deleted(id, result.as_ref().map(|_| ()).map_err(|error| error.code)),
                    ControlFile::Mkdir(id) => self.control_jobs.created_directory(
                        id,
                        result.as_ref().map(|_| ()).map_err(|error| error.code),
                    ),
                    ControlFile::Copy(id) => self
                        .control_jobs
                        .copied(id, result.as_ref().map(|_| ()).map_err(|error| error.code)),
                };
                if let Err(detail) = outcome {
                    job_error = Some(detail);
                }
                self.frames.invalidate(true);
            }
            self.menu = None;
            if self.ui.editor().active().and_then(|tab| {
                self.ui
                    .editor()
                    .document(tab)
                    .ok()
                    .map(|doc| (tab, doc.revision()))
            }) != active
            {
                self.client.cancel_repeat();
            }
            let succeeded = result.is_ok();
            if let Some(dictionary) = self
                .files
                .as_mut()
                .and_then(|files| files.take_dictionary())
            {
                self.spelling.install(dictionary);
                self.frames.invalidate(true);
            }
            let mut notice = match result {
                Ok(notice) => notice,
                Err(error) => format!("File operation failed: {}", error.detail),
            };
            if let Some(detail) = job_error {
                notice.push_str(&format!("; File job outcome unavailable: {detail}"));
            }
            self.notify(notice);
            if self.closing_save {
                self.closing_save = false;
                if succeeded {
                    let _ = self.advance_close();
                } else {
                    self.close_failed();
                }
            }
            self.reloading = None;
            if let Some(target) = self.files.as_mut().and_then(|files| files.take_conflict()) {
                self.client.cancel_repeat();
                let prepared = self
                    .last_dialog_id
                    .checked_add(1)
                    .ok_or(crate::Error::Exhausted)
                    .and_then(|id| {
                        Conflict::new(self.ui.editor(), target).map(|conflict| (id, conflict))
                    });
                match prepared {
                    Ok((id, conflict)) => {
                        self.stop_pointer();
                        self.last_dialog_id = id;
                        self.conflict = Some(conflict);
                    }
                    Err(detail) => self.notify(format!("Conflict question unavailable: {detail}")),
                }
            }
        }
        let before = self.ui.generation();
        self.ui.dispatch(Event::Tick(now)).map_err(error)?;
        self.frames.invalidate_caret(self.ui.generation() != before);
        self.clock = now;
        let before = self.ui.generation();
        self.clipboard_tick(now, repeat)?;
        self.frames.invalidate(self.ui.generation() != before);
        if repeat {
            match self.client.repeat(now) {
                Ok(Some(stroke)) => {
                    // A repeat that stops moving the open list stops;
                    // one held at an end answers Kept.
                    let moved = if self.key_list.is_open() {
                        self.list_key(&stroke.chord) == Step::Moved
                    } else {
                        self.chord(&stroke.chord, true)?
                    };
                    if !moved {
                        self.client.cancel_repeat();
                    }
                }
                Ok(None) => {}
                Err(detail) => {
                    self.client.cancel_repeat();
                    self.notify(detail);
                }
            }
        }
        let pending = self.clipboard.incoming.is_some()
            || self.clipboard.outgoing.is_some()
            || self
                .path_completion
                .as_ref()
                .is_some_and(|worker| worker.pending());
        let wait = input_wait(self.client.wait_ms(now), pending);
        self.client.connection().set_wait(wait);
        self.cancel_stale_paste();
        self.searches.observe(self.ui.editor());
        self.frames
            .invalidate(self.spelling.observe(self.ui.editor()));
        self.sync_prompt_layout()?;
        Ok(())
    }

    fn end_turn(&mut self, now: u64, repeat: bool) -> Result<()> {
        self.control_input_health()?;
        self.tick(now, repeat)?;
        match self.spelling.step(self.ui.editor()) {
            Ok(changed) => self.frames.invalidate(changed),
            Err(detail) => self.notify(format!("Spelling cancelled: {detail}")),
        }
        if self.spelling.running() {
            let connection = self.client.connection();
            connection.set_wait(spelling_wait(connection.wait()));
        }
        self.observe_control_jobs();
        self.control_tick();
        self.control_input_health()?;
        self.frames.generation().map_err(error)?;
        Ok(())
    }

    fn control_tick(&mut self) {
        if self.client.closed() || self.control_input_error.is_some() {
            return;
        }
        if self.control.is_some() {
            let connection = self.client.connection();
            connection.set_wait(poll_wait(connection.wait()));
        }
        let mut budget = ControlTurn::default();
        // Inspect each held job once. Replies share the ordinary admission budget.
        for _ in 0..self.frame_waiters.len() {
            let Some(job) = self.frame_waiters.pop_front() else {
                break;
            };
            if !job.is_live() {
                continue;
            }
            let ready = match job.request().operation {
                crate::control::Operation::WaitFrame(target) => {
                    self.frames.wait(target) != Ok(None)
                }
                // Only waits are queued; unexpected jobs still use ordinary admission.
                _ => true,
            };
            if ready && budget.admit() {
                if let Err(detail) = job.respond_with(|request| self.control_response(request)) {
                    self.notify(format!("Control response refused: {detail}"));
                }
            } else {
                self.frame_waiters.push_back(job);
            }
        }
        // One outer turn, not every decoded Wayland event, budgets UI work.
        for _ in 0..CONTROL_JOBS_PER_TURN {
            if budget.full() || self.control_input_error.is_some() {
                break;
            }
            let Some(worker) = self.control.as_ref() else {
                break;
            };
            let job = match worker.try_request() {
                Ok(Some(job)) => job,
                Ok(None) => break,
                Err(detail) => {
                    self.disable_control(&detail.to_string());
                    break;
                }
            };
            if !job.is_live() {
                continue;
            }
            if !budget.admit() {
                break;
            }
            if let crate::control::Operation::WaitFrame(target) = job.request().operation {
                if self.frames.wait(target) == Ok(None) {
                    if self.frame_waiters.len() < td_ui::control_worker::CONNECTIONS {
                        self.frame_waiters.push_back(job);
                    } else if let Err(detail) = job.respond_with(|request| {
                        crate::control::Refusal {
                            id: request.id,
                            error: crate::Error::Limit,
                        }
                        .response()
                    }) {
                        self.notify(format!("Control response refused: {detail}"));
                    }
                    continue;
                }
            }
            if let Err(detail) = job.respond_with(|request| self.control_response(request)) {
                self.notify(format!("Control response refused: {detail}"));
            }
        }
    }

    fn control_response(&mut self, request: &crate::control::Request) -> String {
        if self.control_input_error.is_some() {
            return crate::control::Refusal {
                id: request.id,
                error: crate::Error::Unavailable,
            }
            .response();
        }
        if let Err(error) = self.frames.generation() {
            return crate::control::Refusal {
                id: request.id,
                error,
            }
            .response();
        }
        if !request.is_mutating() {
            return self.control_query(request);
        }
        if !matches!(
            request.operation,
            crate::control::Operation::PromptAnswer { .. }
                | crate::control::Operation::Pointer { .. }
                | crate::control::Operation::Wheel { .. }
                | crate::control::Operation::Key { .. }
                | crate::control::Operation::DialogAnswer { .. }
        ) && (self.client.closed() || self.pointer_modal() || self.menu.is_some())
        {
            return crate::control::Refusal {
                id: request.id,
                error: crate::Error::Unavailable,
            }
            .response();
        }
        let response = match request.mutation(String::new(), || self.control_command(request)) {
            Ok(response) => response,
            Err(refusal) => return refusal,
        };
        if let Err(detail) = self.sync_prompt_layout() {
            self.control_input_error = Some(detail);
            return crate::control::Refusal {
                id: request.id,
                error: crate::Error::Unavailable,
            }
            .response_in(response);
        }
        response
    }

    fn control_query(&self, request: &crate::control::Request) -> String {
        if matches!(request.operation, crate::control::Operation::PromptState) {
            return request.answer(String::new(), |out| self.control_prompt_state(out));
        }
        if matches!(request.operation, crate::control::Operation::ClipboardState) {
            return request.answer(String::new(), |out| self.control_clipboard_state(out));
        }
        if let crate::control::Operation::WaitFrame(target) = request.operation {
            return request.answer(String::new(), |out| {
                // Only the scheduler can hold a pending wait.
                let stamp = self.frames.wait(target)?.ok_or(crate::Error::Unavailable)?;
                write!(out, "{stamp}")?;
                Ok(())
            });
        }
        if matches!(
            request.operation,
            crate::control::Operation::SpellingResults { .. }
        ) {
            return request.spelling_response(&self.ui, &self.spelling);
        }
        if request.operation == crate::control::Operation::State {
            return request.answer(String::new(), |out| self.native_state(out));
        }
        request.response(&self.ui)
    }

    fn control_command(
        &mut self,
        request: &crate::control::Request,
    ) -> crate::Result<ControlAnswer> {
        if matches!(
            request.operation,
            crate::control::Operation::PromptAnswer { .. }
        ) {
            self.control_prompt_answer(&request.operation)?;
            return Ok(ControlAnswer::Done);
        }
        if matches!(request.operation, crate::control::Operation::Pointer { .. }) {
            self.control_pointer_event(&request.operation)?;
            return Ok(ControlAnswer::Done);
        }
        if matches!(request.operation, crate::control::Operation::Wheel { .. }) {
            self.control_wheel(&request.operation)?;
            return Ok(ControlAnswer::Done);
        }
        if let crate::control::Operation::Key {
            tab,
            revision,
            generation,
            chord,
        } = &request.operation
        {
            self.control_key(
                Target {
                    tab: *tab,
                    revision: *revision,
                },
                *generation,
                chord,
            )?;
            return Ok(ControlAnswer::Done);
        }
        if let crate::control::Operation::DialogAnswer {
            dialog,
            tab,
            revision,
            answer,
        } = &request.operation
        {
            return self.control_dialog_answer(
                *dialog,
                Target {
                    tab: *tab,
                    revision: *revision,
                },
                answer,
            );
        }
        if matches!(
            request.operation,
            crate::control::Operation::CloseTab { .. } | crate::control::Operation::Quit
        ) {
            if self.files.is_none() || self.files.as_ref().is_some_and(|files| files.busy()) {
                return Err(crate::Error::Unavailable);
            }
            let scope = match request.operation {
                crate::control::Operation::CloseTab { tab, revision } => {
                    self.ui.editor().revision_point(tab, revision)?;
                    if self.ui.editor().active() != Some(tab) {
                        return Err(crate::Error::InvalidArgument);
                    }
                    Scope::Tab { tab, revision }
                }
                crate::control::Operation::Quit => Scope::Window,
                _ => return Err(crate::Error::InvalidArgument),
            };
            // Native start_close also checks this, after its input cleanup.
            self.last_dialog_id
                .checked_add(1)
                .ok_or(crate::Error::Exhausted)?;
            // Pointer cancellation, clean-tab completion and prompt layout.
            self.ui
                .generation()
                .checked_add(3)
                .ok_or(crate::Error::Exhausted)?;
            self.start_close(scope)?;
            self.control_mutation_accepted();
            return Ok(if self.closing.is_some() {
                ControlAnswer::Dialog(self.last_dialog_id)
            } else {
                ControlAnswer::Closed
            });
        }
        if let crate::control::Operation::Save {
            tab,
            revision,
            path,
        } = &request.operation
        {
            if self.files.is_none()
                || self.files.as_ref().is_some_and(|files| files.busy())
                || self.control_file_job.is_some()
            {
                return Err(crate::Error::Unavailable);
            }
            self.ui.editor().revision_point(*tab, *revision)?;
            if self.ui.editor().active() != Some(*tab)
                || (path.is_none()
                    && !self
                        .files
                        .as_ref()
                        .is_some_and(|files| files.associated(*tab)))
            {
                return Err(crate::Error::InvalidArgument);
            }
            return self
                .control_save_job(
                    Target {
                        tab: *tab,
                        revision: *revision,
                    },
                    path.clone(),
                )
                .map(ControlAnswer::Job);
        }
        if let crate::control::Operation::Open(path) = &request.operation {
            return self.control_open_job(path.clone()).map(ControlAnswer::Job);
        }
        if matches!(request.operation, crate::control::Operation::New) {
            let outcome = self.ui.dispatch(Event::New)?;
            self.control_mutation_accepted();
            return match outcome {
                Outcome::Created(tab) => Ok(ControlAnswer::Number(tab)),
                _ => Err(crate::Error::Unavailable),
            };
        }
        if let crate::control::Operation::CheckSpelling { tab, revision } = request.operation {
            self.ui.editor().revision_point(tab, revision)?;
            if self.ui.editor().active() != Some(tab) {
                return Err(crate::Error::InvalidArgument);
            }
            let id = self.control_jobs.begin(tab, revision)?;
            let started = self.spelling_request(tab, revision);
            // No intervening admission: this fresh pending row cannot be evicted.
            self.control_jobs.started(id, started)?;
            self.observe_control_jobs();
            self.frames.invalidate(true);
            return Ok(ControlAnswer::Job(id));
        }
        request.execute(&mut self.ui)?;
        self.control_mutation_accepted();
        Ok(ControlAnswer::Done)
    }

    fn control_input_health(&self) -> Result<()> {
        match &self.control_input_error {
            Some(detail) => Err(detail.clone()),
            None => Ok(()),
        }
    }

    fn control_pointer_available(&self) -> bool {
        !self.client.closed()
            && self.control_input_error.is_none()
            && !self.pointer_modal()
            && self.client.configured()
            && self.client.pointer().is_some()
            && self.client.entered().is_some()
            && self.activation_serial.is_none()
    }

    fn control_wheel_available(&self) -> bool {
        self.control_pointer_available() && self.menu.is_none()
    }

    fn control_wheel(&mut self, operation: &crate::control::Operation) -> crate::Result<()> {
        let crate::control::Operation::Wheel {
            tab,
            revision,
            generation,
            rows,
            columns,
        } = *operation
        else {
            return Err(crate::Error::InvalidArgument);
        };
        if !self.control_wheel_available() {
            return Err(crate::Error::Unavailable);
        }
        if generation == 0 {
            return Err(crate::Error::InvalidArgument);
        }
        if generation != self.frames.input_generation()? {
            return Err(crate::Error::StaleRevision);
        }
        self.ui.editor().revision_point(tab, revision)?;
        if self.ui.editor().active() != Some(tab) {
            return Err(crate::Error::InvalidArgument);
        }
        let rows = crate::control::wheel_delta(rows)?;
        let columns = crate::control::wheel_delta(columns)?;
        self.ui
            .generation()
            .checked_add(8)
            .ok_or(crate::Error::Exhausted)?;
        self.stop_pointer();
        self.control_mutation_accepted();
        self.decoded_scroll(tab, revision, rows, columns);
        self.searches.observe(self.ui.editor());
        self.spelling.observe(self.ui.editor());
        self.observe_control_jobs();
        // Delivery burns a token even if native scroll invalidation was a no-op.
        self.frames.invalidate(true);
        Ok(())
    }

    fn control_pointer_event(
        &mut self,
        operation: &crate::control::Operation,
    ) -> crate::Result<()> {
        use td_ui::editor::PointerPhase;
        let crate::control::Operation::Pointer {
            tab,
            revision,
            generation,
            phase,
            x,
            y,
            extend,
        } = *operation
        else {
            return Err(crate::Error::InvalidArgument);
        };
        if !self.control_pointer_available() {
            return Err(crate::Error::Unavailable);
        }
        if generation == 0 {
            return Err(crate::Error::InvalidArgument);
        }
        if generation != self.frames.input_generation()? {
            return Err(crate::Error::StaleRevision);
        }
        let point = self.ui.editor().revision_point(tab, revision)?;
        if self.ui.editor().active() != Some(tab) {
            return Err(crate::Error::InvalidArgument);
        }
        let fixed_x = crate::control::pointer_fixed(x)?;
        let fixed_y = crate::control::pointer_fixed(y)?;
        let continuing = phase != PointerPhase::Press && self.control_pointer.is_some();
        if continuing {
            let gesture = self
                .control_pointer
                .as_ref()
                .ok_or(crate::Error::Unavailable)?;
            self.ui.editor().check_revision(gesture)?;
            if gesture.tab() != tab || self.ui.pointer_drag() != Some(tab) {
                return Err(crate::Error::Unavailable);
            }
        }
        self.ui
            .generation()
            .checked_add(8)
            .ok_or(crate::Error::Exhausted)?;
        if !continuing {
            self.stop_pointer();
        }
        self.control_mutation_accepted();
        let result = if phase == PointerPhase::Move && self.menu_hover(fixed_x, fixed_y) {
            Ok(())
        } else if phase == PointerPhase::Press || continuing {
            self.decoded_pointer_action(phase, fixed_x, fixed_y, extend)
        } else {
            Ok(()) // Never continue an unowned physical gesture.
        };
        if result.is_ok()
            && self.ui.pointer_drag() == Some(tab)
            && self.ui.editor().active() == Some(tab)
        {
            self.control_pointer = Some(point);
        }
        self.searches.observe(self.ui.editor());
        self.spelling.observe(self.ui.editor());
        self.observe_control_jobs();
        self.frames.invalidate(true);
        if let Err(detail) = result {
            self.control_input_error = Some(detail);
            return Err(crate::Error::Unavailable);
        }
        Ok(())
    }

    fn control_prompt_answer(
        &mut self,
        operation: &crate::control::Operation,
    ) -> crate::Result<()> {
        use crate::control::{Operation, PromptAnswer, PromptKind};
        let Operation::PromptAnswer {
            tab,
            revision,
            generation,
            kind,
            answer,
        } = operation
        else {
            return Err(crate::Error::InvalidArgument);
        };
        if self.client.closed()
            || self.control_input_error.is_some()
            || self.quitting
            || self.prompt.is_some()
            || self.closing.is_some()
            || self.conflict.is_some()
            || self.reloading.is_some()
            || self.menu.is_some()
            || self.activation_serial.is_some()
        {
            return Err(crate::Error::Unavailable);
        }
        if *generation == 0 {
            return Err(crate::Error::InvalidArgument);
        }
        if *generation != self.frames.input_generation()? {
            return Err(crate::Error::StaleRevision);
        }
        let actual = match kind {
            PromptKind::FindForward | PromptKind::FindBackward => self
                .search
                .as_ref()
                .filter(|prompt| prompt.backward == (*kind == PromptKind::FindBackward))
                .ok_or(crate::Error::Unavailable)?
                .target(self.ui.editor())?,
            PromptKind::Replace => self
                .replace
                .as_ref()
                .ok_or(crate::Error::Unavailable)?
                .target(self.ui.editor())?,
            PromptKind::GoToLine | PromptKind::FillColumn => self
                .number
                .as_ref()
                .filter(|prompt| {
                    matches!(
                        (kind, prompt.kind()),
                        (PromptKind::GoToLine, crate::number::Kind::Line)
                            | (PromptKind::FillColumn, crate::number::Kind::FillColumn)
                    )
                })
                .ok_or(crate::Error::Unavailable)?
                .target(self.ui.editor())?,
            PromptKind::Command => self
                .command
                .as_ref()
                .ok_or(crate::Error::Unavailable)?
                .target(self.ui.editor())?,
        };
        if actual != (*tab, *revision) {
            return Err(crate::Error::StaleRevision);
        }
        let chord = answer.validate_and_chord(*kind)?;
        self.ui
            .generation()
            .checked_add(8)
            .ok_or(crate::Error::Exhausted)?;
        self.stop_pointer();
        self.control_mutation_accepted();
        // Only the already pinned prompt handler; never the global key router.
        let result = if let Some(chord) = chord {
            match kind {
                PromptKind::FindForward | PromptKind::FindBackward => {
                    self.search_chord(chord, false)
                }
                PromptKind::Replace => self.replace_chord(chord, false),
                PromptKind::GoToLine | PromptKind::FillColumn => self.number_chord(chord, false),
                PromptKind::Command => self.command_chord(chord, false),
            }
        } else if let PromptAnswer::Entry(text) = answer {
            self.control_prompt_entry(*kind, text).map_err(error)
        } else {
            // Fail closed if validation and the enum ever diverge; never panic.
            Err("Invalid admitted prompt answer".into())
        };
        self.searches.observe(self.ui.editor());
        self.spelling.observe(self.ui.editor());
        self.observe_control_jobs();
        self.frames.invalidate(true);
        if let Err(detail) = result {
            self.control_input_error = Some(detail);
            return Err(crate::Error::Unavailable);
        }
        Ok(())
    }

    fn control_prompt_entry(
        &mut self,
        kind: crate::control::PromptKind,
        text: &str,
    ) -> crate::Result<()> {
        use crate::control::PromptKind;
        // Bounds/alphabet were checked before cleanup. Native C-u clears the
        // entire field. These entry methods do not search the document or
        // dispatch/redraw per character; the bounded work is linear in entry.
        fn replace(text: &str, mut type_chord: impl FnMut(&str)) {
            type_chord("C-u");
            let mut scalar = [0; 4];
            for c in text.chars() {
                type_chord(c.encode_utf8(&mut scalar));
            }
        }
        match kind {
            PromptKind::FindForward | PromptKind::FindBackward => {
                let prompt = self.search.as_mut().ok_or(crate::Error::Unavailable)?;
                replace(text, |chord| prompt.type_chord(chord));
            }
            PromptKind::Replace => {
                let prompt = self.replace.as_mut().ok_or(crate::Error::Unavailable)?;
                replace(text, |chord| prompt.type_chord(chord, &mut self.searches));
            }
            PromptKind::GoToLine | PromptKind::FillColumn => {
                let prompt = self.number.as_mut().ok_or(crate::Error::Unavailable)?;
                replace(text, |chord| prompt.type_chord(chord));
            }
            PromptKind::Command => {
                let prompt = self.command.as_mut().ok_or(crate::Error::Unavailable)?;
                replace(text, |chord| prompt.type_chord(chord));
            }
        }
        Ok(())
    }

    fn control_key_available(&self) -> bool {
        !self.client.closed()
            && self.control_input_error.is_none()
            && !self.quitting
            && self.prompt.is_none()
            && self.closing.is_none()
            && self.conflict.is_none()
            && self.reloading.is_none()
            && self.client.configured()
            && self.client.keyboard().is_some()
            && self.client.input().map.is_some()
            && self.client.input().focused
            && self.client.input().synchronized
            && self.activation_serial.is_none()
    }

    fn control_key(&mut self, target: Target, generation: u64, chord: &str) -> crate::Result<()> {
        // File/close answers require their live dialog token, never a key.
        if !self.control_key_available() {
            return Err(crate::Error::Unavailable);
        }
        if generation == 0 {
            return Err(crate::Error::InvalidArgument);
        }
        if generation != self.frames.input_generation()? {
            return Err(crate::Error::StaleRevision);
        }
        self.ui
            .editor()
            .revision_point(target.tab, target.revision)?;
        if self.ui.editor().active() != Some(target.tab) {
            return Err(crate::Error::InvalidArgument);
        }
        crate::control::validate_chord(chord)?;
        // Conservatively cover cleanup plus nested native prompt/close dispatch.
        self.ui
            .generation()
            .checked_add(8)
            .ok_or(crate::Error::Exhausted)?;
        self.stop_pointer();
        self.control_mutation_accepted();
        let result = self.chord(chord, false);
        self.searches.observe(self.ui.editor());
        self.spelling.observe(self.ui.editor());
        self.observe_control_jobs();
        self.frames.invalidate(true);
        if let Err(detail) = result {
            // A partially sent Wayland message requires fail-stop dispatch.
            self.control_input_error = Some(detail);
            return Err(crate::Error::Unavailable);
        }
        Ok(())
    }

    fn control_open_job(&mut self, path: PathBuf) -> crate::Result<u64> {
        if self.files.is_none()
            || self.files.as_ref().is_some_and(|files| files.busy())
            || self.control_file_job.is_some()
        {
            return Err(crate::Error::Unavailable);
        }
        self.ui
            .generation()
            .checked_add(1)
            .ok_or(crate::Error::Exhausted)?;
        let files = self.files.as_mut().ok_or(crate::Error::Unavailable)?;
        let id = self.control_jobs.begin_open()?;
        match files.open(path) {
            Ok(()) => self.control_file_job = Some(ControlFile::Open(id)),
            Err(detail) => {
                self.control_jobs
                    .opened(id, Err(crate::Error::Unavailable))?;
                self.notify(format!("Open failed: {detail}"));
            }
        }
        self.stop_pointer();
        self.control_mutation_accepted();
        Ok(id)
    }

    fn control_dictionary_job(&mut self, path: PathBuf) -> crate::Result<u64> {
        if self.files.is_none()
            || self.files.as_ref().is_some_and(|files| files.busy())
            || self.control_file_job.is_some()
        {
            return Err(crate::Error::Unavailable);
        }
        self.ui
            .generation()
            .checked_add(1)
            .ok_or(crate::Error::Exhausted)?;
        let files = self.files.as_mut().ok_or(crate::Error::Unavailable)?;
        let id = self.control_jobs.begin_dictionary()?;
        match files.dictionary(path) {
            Ok(()) => self.control_file_job = Some(ControlFile::Dictionary(id)),
            Err(detail) => {
                self.control_jobs
                    .dictionary(id, Err(crate::Error::Unavailable))?;
                self.notify(format!("Dictionary failed: {detail}"));
            }
        }
        self.stop_pointer();
        self.control_mutation_accepted();
        Ok(id)
    }

    fn control_save_job(&mut self, target: Target, path: Option<PathBuf>) -> crate::Result<u64> {
        if self.files.is_none()
            || self.files.as_ref().is_some_and(|files| files.busy())
            || self.control_file_job.is_some()
        {
            return Err(crate::Error::Unavailable);
        }
        self.ui
            .editor()
            .revision_point(target.tab, target.revision)?;
        self.ui
            .generation()
            .checked_add(1)
            .ok_or(crate::Error::Exhausted)?;
        let files = self.files.as_mut().ok_or(crate::Error::Unavailable)?;
        let id = self
            .control_jobs
            .begin_save(target.tab, target.revision, path.is_some())?;
        match files.queue_save(&self.ui, target.tab, target.revision, path) {
            Ok(()) => self.control_file_job = Some(ControlFile::Save(id)),
            Err(detail) => {
                self.control_jobs
                    .saved(id, Err(crate::Error::Unavailable))?;
                self.notify(format!("Save failed: {detail}"));
            }
        }
        self.stop_pointer();
        self.control_mutation_accepted();
        Ok(id)
    }

    fn control_copy_job(
        &mut self,
        target: Target,
        source: crate::files::RenameSource,
        name: std::ffi::OsString,
    ) -> crate::Result<u64> {
        if self.files.as_ref().is_none_or(|files| files.busy()) || self.control_file_job.is_some() {
            return Err(crate::Error::Unavailable);
        }
        self.ui
            .editor()
            .revision_point(target.tab, target.revision)?;
        self.ui
            .generation()
            .checked_add(2)
            .ok_or(crate::Error::Exhausted)?;
        let files = self.files.as_mut().ok_or(crate::Error::Unavailable)?;
        let id = self.control_jobs.begin_copy(target.tab, target.revision)?;
        let notice = match files.copy(&self.ui, target.tab, target.revision, source, name) {
            Ok(()) => {
                self.control_file_job = Some(ControlFile::Copy(id));
                "Copy pending; unsaved buffers are not copied".into()
            }
            Err(detail) => {
                self.control_jobs
                    .copied(id, Err(crate::Error::Unavailable))?;
                format!("Copy refused: {detail}")
            }
        };
        self.stop_pointer();
        self.control_mutation_accepted();
        self.notify(notice);
        Ok(id)
    }

    fn control_mkdir_job(
        &mut self,
        target: Target,
        source: crate::files::DirectorySource,
        name: std::ffi::OsString,
    ) -> crate::Result<u64> {
        if self.files.as_ref().is_none_or(|files| files.busy()) || self.control_file_job.is_some() {
            return Err(crate::Error::Unavailable);
        }
        self.ui
            .editor()
            .revision_point(target.tab, target.revision)?;
        self.ui
            .generation()
            .checked_add(2)
            .ok_or(crate::Error::Exhausted)?;
        let files = self.files.as_mut().ok_or(crate::Error::Unavailable)?;
        let id = self.control_jobs.begin_mkdir(target.tab, target.revision)?;
        let notice =
            match files.create_directory(&self.ui, target.tab, target.revision, source, name) {
                Ok(()) => {
                    self.control_file_job = Some(ControlFile::Mkdir(id));
                    "Directory creation pending".into()
                }
                Err(detail) => {
                    self.control_jobs
                        .created_directory(id, Err(crate::Error::Unavailable))?;
                    format!("Directory creation refused: {detail}")
                }
            };
        self.stop_pointer();
        self.control_mutation_accepted();
        self.notify(notice);
        Ok(id)
    }

    fn control_delete_job(
        &mut self,
        target: Target,
        plan: crate::files::DeletePlan,
    ) -> crate::Result<u64> {
        if self.files.as_ref().is_none_or(|files| files.busy()) || self.control_file_job.is_some() {
            return Err(crate::Error::Unavailable);
        }
        self.ui
            .editor()
            .revision_point(target.tab, target.revision)?;
        self.ui
            .generation()
            .checked_add(2)
            .ok_or(crate::Error::Exhausted)?;
        let files = self.files.as_mut().ok_or(crate::Error::Unavailable)?;
        let id = self
            .control_jobs
            .begin_delete(target.tab, target.revision)?;
        let notice = match files.delete(&self.ui, target.tab, target.revision, plan) {
            Ok(()) => {
                self.control_file_job = Some(ControlFile::Delete(id));
                "Deletion submitted; cannot cancel or undo".into()
            }
            Err(detail) => {
                self.control_jobs
                    .deleted(id, Err(crate::Error::Unavailable))?;
                format!("Deletion refused: {detail}")
            }
        };
        self.stop_pointer();
        self.control_mutation_accepted();
        self.notify(notice);
        Ok(id)
    }

    fn control_rename_job(
        &mut self,
        target: Target,
        source: crate::files::RenameSource,
        name: std::ffi::OsString,
    ) -> crate::Result<u64> {
        if self.files.is_none()
            || self.files.as_ref().is_some_and(|files| files.busy())
            || self.control_file_job.is_some()
        {
            return Err(crate::Error::Unavailable);
        }
        self.ui
            .editor()
            .revision_point(target.tab, target.revision)?;
        self.ui
            .generation()
            .checked_add(2)
            .ok_or(crate::Error::Exhausted)?;
        let files = self.files.as_mut().ok_or(crate::Error::Unavailable)?;
        let id = self
            .control_jobs
            .begin_rename(target.tab, target.revision)?;
        let notice = match files.rename(&self.ui, target.tab, target.revision, source, name) {
            Ok(()) => {
                self.control_file_job = Some(ControlFile::Rename(id));
                "Rename pending; open tabs will follow the new path".into()
            }
            Err(detail) => {
                self.control_jobs
                    .renamed(id, Err(crate::Error::Unavailable))?;
                format!("Rename refused: {detail}")
            }
        };
        self.stop_pointer();
        self.control_mutation_accepted();
        self.notify(notice);
        Ok(id)
    }

    fn control_dialog_answer(
        &mut self,
        dialog: u64,
        target: Target,
        answer: &crate::control::DialogAnswer,
    ) -> crate::Result<ControlAnswer> {
        if self.client.closed() || self.files.is_none() {
            return Err(crate::Error::Unavailable);
        }
        let Some(close) = self.closing.as_ref() else {
            if self.conflict.is_none() && self.reloading.is_none() {
                return self.control_path_answer(dialog, target, answer);
            }
            return self.control_conflict_answer(dialog, target, answer);
        };
        if dialog == 0 || dialog != self.last_dialog_id {
            return Err(crate::Error::InvalidArgument);
        }
        let current = close
            .next(self.ui.editor())?
            .ok_or(crate::Error::Unavailable)?;
        if current.tab != target.tab {
            return Err(crate::Error::InvalidArgument);
        }
        if current.revision != target.revision {
            return Err(crate::Error::StaleRevision);
        }
        // Reserve existing cleanup/completion plus the admitted layout change.
        self.ui
            .generation()
            .checked_add(2)
            .ok_or(crate::Error::Exhausted)?;
        match answer {
            crate::control::DialogAnswer::Cancel => self.cancel_close(),
            crate::control::DialogAnswer::Discard => {
                if self.closing_save
                    || self.prompt.is_some()
                    || self.files.as_ref().is_some_and(|files| files.busy())
                    || self.control_file_job.is_some()
                {
                    return Err(crate::Error::Unavailable);
                }
                self.ui
                    .generation()
                    .checked_add(1)
                    .ok_or(crate::Error::Exhausted)?;
                self.discard_close(target)?;
            }
            crate::control::DialogAnswer::Save => {
                if self.closing_save
                    || self.prompt.is_some()
                    || self.files.as_ref().is_some_and(|files| files.busy())
                    || self.control_file_job.is_some()
                {
                    return Err(crate::Error::Unavailable);
                }
                if self
                    .files
                    .as_ref()
                    .is_some_and(|files| files.associated(target.tab))
                {
                    return self.control_close_save_job(target, None);
                }
                self.ui
                    .generation()
                    .checked_add(1)
                    .ok_or(crate::Error::Exhausted)?;
                // The ordinary close Save flow asks for a path for untitled tabs.
                if !self.file_request("save", target.tab, target.revision) {
                    self.close_failed();
                    return Err(crate::Error::Unavailable);
                }
                self.control_mutation_accepted();
                return Ok(ControlAnswer::Dialog(dialog));
            }
            crate::control::DialogAnswer::Path(path) => {
                if self.closing_save
                    || !self.prompt.as_ref().is_some_and(|prompt| {
                        matches!(prompt.action, PathAction::Save { tab, revision }
                        if tab == target.tab && revision == target.revision)
                    })
                {
                    return Err(crate::Error::Unavailable);
                }
                return self.control_close_save_job(target, Some(path.clone()));
            }
            crate::control::DialogAnswer::Reload
            | crate::control::DialogAnswer::DiscardReload
            | crate::control::DialogAnswer::SaveAs(_) => return Err(crate::Error::Unavailable),
        }
        self.control_mutation_accepted();
        Ok(ControlAnswer::Done)
    }

    fn control_path_answer(
        &mut self,
        dialog: u64,
        target: Target,
        answer: &crate::control::DialogAnswer,
    ) -> crate::Result<ControlAnswer> {
        let prompt = self.prompt.as_ref().ok_or(crate::Error::Unavailable)?;
        let identity = prompt.identity.as_ref().ok_or(crate::Error::Unavailable)?;
        if dialog == 0 || dialog != identity.id || target.tab != identity.point.tab() {
            return Err(crate::Error::InvalidArgument);
        }
        if target.revision != identity.point.revision() {
            return Err(crate::Error::StaleRevision);
        }
        self.ui.editor().check_revision(&identity.point)?;
        // A job may cancel a drag before retiring this prompt's inset.
        self.ui
            .generation()
            .checked_add(2)
            .ok_or(crate::Error::Exhausted)?;
        let path = match answer {
            crate::control::DialogAnswer::Cancel => {
                self.prompt = None;
                self.control_mutation_accepted();
                return Ok(ControlAnswer::Done);
            }
            crate::control::DialogAnswer::Path(path) => path.clone(),
            _ => return Err(crate::Error::Unavailable),
        };
        let id = match &prompt.action {
            PathAction::Open => self.control_open_job(path)?,
            PathAction::Dictionary => self.control_dictionary_job(path)?,
            PathAction::Save { .. } => self.control_save_job(target, Some(path))?,
            PathAction::Rename(source) => {
                self.control_rename_job(target, source.clone(), path.into_os_string())?
            }
            PathAction::Mkdir(source) => {
                self.control_mkdir_job(target, source.clone(), path.into_os_string())?
            }
            PathAction::Copy(source) => {
                self.control_copy_job(target, source.clone(), path.into_os_string())?
            }
            PathAction::Delete(review) => {
                if path.as_os_str().as_encoded_bytes() != b"DELETE" {
                    return Err(crate::Error::InvalidArgument);
                }
                self.control_delete_job(target, review.plan.clone())?
            }
        };
        self.prompt = None;
        Ok(ControlAnswer::Job(id))
    }

    fn control_conflict_answer(
        &mut self,
        dialog: u64,
        target: Target,
        answer: &crate::control::DialogAnswer,
    ) -> crate::Result<ControlAnswer> {
        if self.reloading.is_none() && self.conflict.is_none() {
            return Err(crate::Error::Unavailable);
        }
        if dialog == 0 || dialog != self.last_dialog_id {
            return Err(crate::Error::InvalidArgument);
        }
        let current = if let Some(current) = self.reloading {
            self.ui
                .editor()
                .revision_point(current.tab, current.revision)?;
            current
        } else {
            self.conflict
                .as_ref()
                .ok_or(crate::Error::Unavailable)?
                .target(self.ui.editor())?
        };
        if current.tab != target.tab {
            return Err(crate::Error::InvalidArgument);
        }
        if current.revision != target.revision {
            return Err(crate::Error::StaleRevision);
        }
        self.ui
            .generation()
            .checked_add(2)
            .ok_or(crate::Error::Exhausted)?;
        if matches!(answer, crate::control::DialogAnswer::Cancel) {
            self.cancel_conflict()?;
            self.control_mutation_accepted();
            return Ok(ControlAnswer::Done);
        }
        if self.reloading.is_some()
            || self.files.as_ref().is_some_and(|files| files.busy())
            || self.control_file_job.is_some()
            || self.prompt.is_some()
        {
            return Err(crate::Error::Unavailable);
        }
        let conflict = self.conflict.as_ref().ok_or(crate::Error::Unavailable)?;
        match answer {
            crate::control::DialogAnswer::SaveAs(path) if !conflict.needs_discard() => {
                let id = self.control_save_job(target, Some(path.clone()))?;
                self.conflict = None;
                return Ok(ControlAnswer::Job(id));
            }
            crate::control::DialogAnswer::Reload if !conflict.needs_discard() => {}
            crate::control::DialogAnswer::DiscardReload if conflict.needs_discard() => {}
            _ => return Err(crate::Error::Unavailable),
        }
        let discard = matches!(answer, crate::control::DialogAnswer::DiscardReload);
        if !discard && self.ui.editor().document(target.tab)?.dirty() {
            let conflict = self.conflict.as_mut().ok_or(crate::Error::Unavailable)?;
            if conflict.answer(self.ui.editor(), false)?.is_some() {
                return Err(crate::Error::Protocol);
            }
            self.control_mutation_accepted();
            return Ok(ControlAnswer::Dialog(dialog));
        }
        self.ui
            .generation()
            .checked_add(1)
            .ok_or(crate::Error::Exhausted)?;
        let id = self
            .control_jobs
            .begin_reload(target.tab, target.revision)?;
        let permit = self
            .conflict
            .as_mut()
            .ok_or(crate::Error::Unavailable)?
            .answer(self.ui.editor(), discard);
        match permit {
            Ok(Some(permit)) => {
                if self.start_reload(target, permit) {
                    self.control_file_job = Some(ControlFile::Reload(id));
                } else {
                    self.control_jobs
                        .reloaded(id, Err(crate::Error::Unavailable))?;
                }
            }
            other => {
                let code = other.err().unwrap_or(crate::Error::Protocol);
                self.control_jobs.reloaded(id, Err(code))?;
                self.conflict = None;
                self.notify(format!("Reload refused: {code}; text retained"));
            }
        }
        self.stop_pointer();
        self.control_mutation_accepted();
        Ok(ControlAnswer::Job(id))
    }

    fn control_close_save_job(
        &mut self,
        target: Target,
        path: Option<PathBuf>,
    ) -> crate::Result<ControlAnswer> {
        let id = self.control_save_job(target, path)?;
        self.prompt = None;
        self.closing_save = self.files.as_ref().is_some_and(|files| files.busy());
        if !self.closing_save {
            self.close_failed();
        }
        Ok(ControlAnswer::Job(id))
    }

    fn write_control_dialog(&self, fields: &mut crate::control::Reply<'_>) -> crate::Result<()> {
        write!(fields, "dialog-last={}\tdialog=", self.last_dialog_id)?;
        let Some(close) = self.closing.as_ref() else {
            if let Some(target) = self.reloading {
                if self
                    .ui
                    .editor()
                    .revision_point(target.tab, target.revision)
                    .is_ok()
                {
                    write!(
                        fields,
                        "{},conflict,reloading,{},{},cancel",
                        self.last_dialog_id, target.tab, target.revision
                    )?;
                } else {
                    write!(fields, "{},conflict,invalid,-,-,-", self.last_dialog_id)?;
                }
            } else if let Some(conflict) = &self.conflict {
                match conflict.target(self.ui.editor()) {
                    Ok(target) => {
                        let (phase, answers) = if conflict.needs_discard() {
                            ("discard", "cancel+discard-reload")
                        } else {
                            ("question", "cancel+reload+save-as")
                        };
                        write!(
                            fields,
                            "{},conflict,{phase},{},{},{answers}",
                            self.last_dialog_id, target.tab, target.revision
                        )?;
                    }
                    Err(_) => write!(fields, "{},conflict,invalid,-,-,-", self.last_dialog_id)?,
                }
            } else if let Some(prompt) = &self.prompt {
                if let Some(identity) = &prompt.identity {
                    let scope = match prompt.action {
                        PathAction::Open => "path-open",
                        PathAction::Dictionary => "path-dictionary",
                        PathAction::Save { .. } => "path-save-as",
                        PathAction::Rename(_) => "path-rename",
                        PathAction::Delete(_) => "path-delete",
                        PathAction::Mkdir(_) => "path-mkdir",
                        PathAction::Copy(_) => "path-copy",
                    };
                    if self.ui.editor().check_revision(&identity.point).is_ok() {
                        write!(
                            fields,
                            "{},{scope},path,{},{},cancel+path",
                            identity.id,
                            identity.point.tab(),
                            identity.point.revision()
                        )?;
                    } else {
                        write!(fields, "{},{scope},invalid,-,-,-", identity.id)?;
                    }
                } else {
                    write!(fields, "-")?;
                }
            } else {
                write!(fields, "-")?;
            }
            return Ok(());
        };
        let scope = match close.scope() {
            Scope::Tab { .. } => "close-tab",
            Scope::Window => "close-window",
        };
        let (phase, answers) = if self.closing_save {
            ("saving", "cancel")
        } else if self.prompt.is_some() {
            ("path", "cancel+path")
        } else {
            ("question", "cancel+discard+save")
        };
        match close.next(self.ui.editor()) {
            Ok(Some(target)) => write!(
                fields,
                "{},{scope},{phase},{},{},{answers}",
                self.last_dialog_id, target.tab, target.revision
            )?,
            _ => write!(fields, "{},{scope},invalid,-,-,-", self.last_dialog_id)?,
        }
        Ok(())
    }

    fn control_mutation_accepted(&mut self) {
        self.client.cancel_repeat();
        // Controller admission already cancelled its own drag.
        self.clear_pointer_gesture();
        if self.clipboard.incoming.take().is_some() {
            self.notify("Paste cancelled: remote control command accepted.");
        }
        self.clipboard.incoming_target = None;
        self.searches.observe(self.ui.editor());
        self.spelling.observe(self.ui.editor());
        self.observe_control_jobs();
        self.frames.invalidate(true);
    }

    fn control_clipboard_state(&self, out: &mut crate::control::Reply<'_>) -> crate::Result<()> {
        let selection = match self.client.selection() {
            None => "none",
            Some(_) => match self.client.selection_mime() {
                Some(mime) if mime.eq_ignore_ascii_case(UTF8) => "utf8",
                Some(mime) if mime.eq_ignore_ascii_case(PLAIN) => "plain",
                _ => "unsupported",
            },
        };
        let source = crate::control::Optional(self.clipboard.text.as_ref().map(|text| text.len()));
        write!(out,
            "input-generation={}\tdevice={}\tfocus={}\tselection={selection}\tsource-bytes={source}\tincoming={}\toutgoing={}",
            self.frames.input_generation()?,
            u8::from(self.client.clipboard()),
            u8::from(self.client.input().focused),
            u8::from(self.clipboard.incoming.is_some()),
            u8::from(self.clipboard.outgoing.is_some()),
        )?;
        Ok(())
    }

    fn control_prompt_state(&self, fields: &mut crate::control::Reply<'_>) -> crate::Result<()> {
        let mut snapshot = crate::control::PromptState::empty();
        if let Some(prompt) = &self.prompt {
            snapshot.kind = match prompt.action {
                PathAction::Open => "path-open",
                PathAction::Dictionary => "path-dictionary",
                PathAction::Save { .. } if prompt.identity.is_none() => "close-save-as",
                PathAction::Save { .. } => "path-save-as",
                PathAction::Rename(_) => "path-rename",
                PathAction::Delete(_) => "path-delete",
                PathAction::Mkdir(_) => "path-mkdir",
                PathAction::Copy(_) => "path-copy",
            };
            snapshot.field = "text";
            snapshot.text = prompt.text.text();
            snapshot.target = Some(if let Some(identity) = &prompt.identity {
                self.ui
                    .editor()
                    .check_revision(&identity.point)
                    .map(|()| (identity.point.tab(), identity.point.revision()))
            } else {
                self.closing
                    .as_ref()
                    .ok_or(crate::Error::Unavailable)
                    .and_then(|closing| closing.next(self.ui.editor()))
                    .and_then(|target| target.ok_or(crate::Error::Unavailable))
                    .map(|target| (target.tab, target.revision))
            });
        } else if let Some(prompt) = &self.search {
            snapshot.kind = if prompt.backward {
                "find-backward"
            } else {
                "find-forward"
            };
            snapshot.target = Some(prompt.target(self.ui.editor()));
            snapshot.field = "text";
            snapshot.text = prompt.text();
        } else if let Some(prompt) = &self.replace {
            let (query, replacement, with, status) = prompt.entry();
            snapshot.kind = "replace";
            snapshot.target = Some(prompt.target(self.ui.editor()));
            snapshot.field = if with { "replacement" } else { "text" };
            snapshot.text = query;
            snapshot.replacement = replacement;
            snapshot.status = status;
        } else if let Some(prompt) = &self.number {
            let (text, refused) = prompt.entry();
            snapshot.kind = match prompt.kind() {
                crate::number::Kind::Line => "go-to-line",
                crate::number::Kind::FillColumn => "fill-column",
            };
            snapshot.target = Some(prompt.target(self.ui.editor()));
            snapshot.field = "text";
            snapshot.text = text;
            snapshot.refused = Some(refused);
        } else if let Some(prompt) = &self.command {
            let (text, refused) = prompt.entry();
            snapshot.kind = "command";
            snapshot.target = Some(prompt.target(self.ui.editor()));
            snapshot.field = "text";
            snapshot.text = text;
            snapshot.refused = Some(refused);
        }
        snapshot.write_fields(
            self.frames.input_generation()?,
            self.notice.as_deref().unwrap_or(""),
            fields,
        )?;
        write!(
            fields,
            "\tkey-ready={}\t",
            u8::from(self.control_key_available())
        )?;
        self.write_control_dialog(fields)?;
        write!(fields, "\t")?;
        let completion = self
            .prompt
            .as_ref()
            .map_or(&crate::path_completion::State::Idle, |prompt| {
                &prompt.completion
            });
        completion.write_fields(self.completion_rows(), fields)?;
        if let Some(PathPrompt {
            action: PathAction::Delete(review),
            ..
        }) = &self.prompt
        {
            write!(
                fields,
                "\tdelete-count={}\tdelete-page={}",
                review.plan.len(),
                review.page
            )?;
            for (index, path) in review.plan.paths().enumerate() {
                write!(
                    fields,
                    "\tdelete-entry={index},{}",
                    crate::control::HexField(path.as_os_str().as_encoded_bytes())
                )?;
            }
        }
        Ok(())
    }

    fn native_state(&self, out: &mut crate::control::Reply<'_>) -> crate::Result<()> {
        use crate::control::{EntryPath, HexField, Optional, Target};
        crate::control::write_state(&self.ui, out)?;
        if let Some(files) = &self.files {
            for (tab, _) in self.ui.editor().tabs() {
                if let Some(directory) = files.directory(tab) {
                    write!(
                        out,
                        "\tdirectory={tab},{},{}",
                        directory.len(),
                        HexField(directory.path.as_os_str().as_encoded_bytes())
                    )?;
                    write!(
                        out,
                        "\tdirectory-sort={tab},{},{}",
                        directory.sort.label(),
                        u8::from(directory.reverse)
                    )?;
                    write!(out, "\tdirectory-marks={tab},{}", directory.marked())?;
                    if let Some(name) = (self.ui.editor().active() == Some(tab))
                        .then(|| {
                            self.directory_row(tab)
                                .and_then(|row| directory.entry_name(row))
                        })
                        .flatten()
                    {
                        write!(
                            out,
                            "\tdirectory-entry={tab},{}",
                            EntryPath(
                                directory.path.as_os_str().as_encoded_bytes(),
                                name.as_encoded_bytes()
                            )
                        )?;
                    }
                }
            }
        }
        let flag = u8::from;
        write!(out,
                concat!(
                    "\tadapter=native-prompt-answer\tkey-ready={}\tpointer-ready={}\twheel-ready={}\tpointer-drag={}\tnative={},{},{},{}",
                    "\tmodal={},{},{},{},{},{},{},{},{}\tspelling={},{}",
                ),
                flag(self.control_key_available()),
                flag(self.control_pointer_available()),
                flag(self.control_wheel_available()),
                Optional(self.control_pointer.as_ref().filter(|point| {
                    self.ui.pointer_drag() == Some(point.tab())
                        && self.ui.editor().active() == Some(point.tab())
                        && self.ui.editor().check_revision(point).is_ok()
                }).map(|point| Target(point.tab(), point.revision()))),
                flag(self.client.configured()),
                flag(self.files.is_some()),
                flag(self.files.as_ref().is_some_and(|files| files.busy())),
                flag(self.quitting),
                flag(self.prompt.is_some()),
                flag(self.closing.is_some()),
                flag(self.conflict.is_some()),
                flag(self.reloading.is_some()),
                flag(self.menu.is_some()),
                flag(self.search.is_some()),
                flag(self.number.is_some()),
                flag(self.command.is_some()),
                flag(self.replace.is_some()),
                Optional(self.spelling.dictionary_entries()),
                flag(self.spelling.running()),
            )?;
        write!(out, "\t")?;
        self.control_jobs.write_fields(out)?;
        write!(out, "\t")?;
        self.write_control_dialog(out)?;
        write!(out, "\t")?;
        self.frames.write_fields(out)?;
        Ok(())
    }

    fn stop_control(&mut self) {
        self.frame_waiters.clear();
        if let Some(worker) = self.control.take() {
            if let Err(error) = worker.close() {
                self.control_cleanup_error = Some(error.to_string());
            }
        }
    }

    fn disable_control(&mut self, detail: &str) {
        self.stop_control();
        let suffix = self
            .control_cleanup_error
            .as_ref()
            .map_or_else(String::new, |error| format!("; shutdown: {error}"));
        self.notify(format!("Control disabled: {detail}{suffix}"));
    }

    fn finish_control(&mut self, result: Result<()>) -> Result<()> {
        self.stop_control();
        match self.control_cleanup_error.take() {
            Some(detail) => Err(match result {
                Ok(()) => format!("Control shutdown failed: {detail}"),
                Err(previous) => format!("{previous}; control shutdown failed: {detail}"),
            }),
            None => result,
        }
    }

    fn completion_rows(&self) -> usize {
        let geometry = self.ui.geometry();
        let scale = geometry.scale().value();
        let available = geometry.dimensions().1.saturating_sub(72 * scale) / (16 * scale);
        (available.saturating_sub(3) / 2).clamp(1, crate::path_completion::PAGE_ROWS)
    }

    fn sync_prompt_layout(&mut self) -> Result<()> {
        let rows = if let Some(PathPrompt {
            completion: crate::path_completion::State::Ready(matches),
            ..
        }) = &self.prompt
        {
            3 + matches.count().min(self.completion_rows())
        } else if self.pointer_modal() {
            6
        } else {
            0
        };
        if self.ui.geometry().prompt_rows() == rows {
            return Ok(());
        }
        let before = self.ui.generation();
        self.ui.dispatch(Event::PromptRows(rows)).map_err(error)?;
        self.frames.invalidate(before != self.ui.generation());
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        self.sync_prompt_layout()?;
        // A remote command or a timer may have opened what takes the press.
        self.underline_link();
        self.control_input_health()?;
        self.frames.generation().map_err(error)?;
        if !self.frames.is_dirty() || !self.client.can_present() {
            return Ok(());
        }
        let geometry = self.ui.geometry();
        let stamp = self.frames.capture(&self.ui).map_err(error)?;
        let (width, height) = geometry.dimensions();
        let labels: Vec<_> = self
            .labels
            .iter()
            .map(|(tab, title)| Label { tab: *tab, title })
            .chain(
                self.files
                    .iter()
                    .flat_map(|files| files.labels())
                    .map(|(tab, title)| Label { tab, title }),
            )
            .collect();
        let close_notice = self.close_notice();
        let path_notice = self.path_notice();
        let selected = self.path_selection(path_notice.as_deref());
        // Find shows up to 160 four-byte scalars plus instructions.
        let mut entry_storage = [0; 1024];
        let closing_notice = self.closing_notice();
        let conflict_notice = self.conflict_notice();
        let prompt = if self.quitting {
            Some(close_notice)
        } else if path_notice.is_some() {
            path_notice.as_deref()
        } else if closing_notice.is_some() {
            closing_notice.as_deref()
        } else if conflict_notice.is_some() {
            conflict_notice.as_deref()
        } else {
            self.entry_notice(&mut entry_storage)
        };
        let status_notice = if prompt.is_none() {
            self.notice.as_deref()
        } else {
            None
        };
        let Window {
            client,
            ui,
            font,
            typeface,
            theme,
            spelling,
            menu,
            key_list,
            ..
        } = self;
        let (spelling_status, spelling_marks) = spelling.view(ui.editor());
        let presented = client.present(width, height, &mut |pixels| {
            let mut raster = Raster::new(pixels, font, geometry.surface(), width * 4)
                .map_err(error)?
                .with_typeface(typeface.as_mut())
                .with_theme(theme.theme());
            raster
                .paint(
                    &ui.scene(&labels)
                        .map_err(error)?
                        .spelling(&spelling_status, spelling_marks)
                        .notice(status_notice),
                    geometry.bounds(),
                )
                .map_err(error)?;
            if let Some(prompt) = prompt {
                paint_prompt(&mut raster, geometry, prompt, selected.start..selected.end);
            }
            if let Some(menu) = menu {
                menu.paint(&mut raster, geometry);
            }
            let surface = geometry.surface();
            key_list.emit(surface, surface.bounds(), &mut |draw| raster.draw(draw));
            Ok(())
        })?;
        if presented {
            self.frames.submit(stamp).map_err(error)?;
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

    fn descriptor_wait(&mut self) {}

    fn tick(&mut self, now: u64) -> Result<()> {
        Window::tick(self, now, false)
    }

    fn event(&mut self, message: Message) -> Result<()> {
        Window::event(self, message)
    }

    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        Window::end_turn(self, now, idle)
    }

    fn draw(&mut self) -> Result<()> {
        Window::draw(self)
    }
}

impl Window {
    fn open_menu(&mut self, group: crate::menu::Group) -> Result<()> {
        if self.pointer_modal() {
            return Ok(());
        }
        let Some(data) = self.menu_data()? else {
            return Ok(());
        };
        let menu = match crate::menu::Menu::new(data, group, self.ui.geometry()) {
            Ok(menu) => menu,
            Err(td_ui::menus::Error::NoRoom) => {
                self.menu = None;
                self.notify("Enlarge the window to show the complete menu. Keyboard commands remain available.");
                return Ok(());
            }
            Err(e) => {
                self.menu = None;
                self.notify(format!("Menu refused: {e}"));
                return Ok(());
            }
        };
        if let Err(e) = self.ui.dispatch(Event::CancelInput) {
            self.notify(format!("Menu refused: {e}"));
            return Ok(());
        }
        self.stop_pointer();
        self.client.cancel_repeat();
        self.menu = Some(menu);
        self.frames.invalidate(true);
        Ok(())
    }

    /// The application availability a menu captures, for the active tab;
    /// none without one.
    fn menu_data(&self) -> Result<Option<crate::menu::Data>> {
        let Some(tab) = self.ui.editor().active() else {
            return Ok(None);
        };
        let doc = self.ui.editor().document(tab).map_err(error)?;
        let (undo, redo) = doc.history_depth();
        let can_copy = self.client.input().focused
            && self.client.clipboard()
            && self.clipboard.outgoing.is_none()
            && td_ui::editor_clipboard::capture_range(doc).is_ok_and(|range| !range.is_empty());
        Ok(Some(crate::menu::Data {
            target: Target {
                tab,
                revision: doc.revision(),
            },
            profile: self.ui.keys().profile(),
            file_window: self.files.is_some(),
            directory: doc.directory(),
            directory_entry: self.directory_entry_path(tab).is_some(),
            directory_sort: self
                .files
                .as_ref()
                .and_then(|f| f.directory(tab))
                .map_or(crate::directory::Sort::Name, |d| d.sort),
            directory_reverse: self
                .files
                .as_ref()
                .and_then(|f| f.directory(tab))
                .is_some_and(|d| d.reverse),
            undo: undo != 0,
            redo: redo != 0,
            auto_fill: doc.auto_fill(),
            wrap: self.ui.tab_view(tab).map_err(error)?.soft_wrap,
            line_numbers: self.ui.line_numbers(),
            cut: !doc.viewing() && can_copy,
            copy: can_copy,
            copy_path: self.client.input().focused
                && self.client.clipboard()
                && self.clipboard.outgoing.is_none()
                && self
                    .files
                    .as_ref()
                    .is_some_and(|files| files.path(tab).is_some()),
            paste: self.client.input().focused
                && self.client.clipboard()
                && self.clipboard.incoming.is_none()
                && self.client.selection_mime().is_some(),
        }))
    }

    /// A selection change, the echo of the editor's own copy included,
    /// does not dismiss an open menu: it recaptures the menu's
    /// availability in place, so Paste follows the selection. A menu
    /// already stale for its document or key profile is left to dismiss
    /// visibly on its next input.
    fn refresh_menu(&mut self) {
        if self.menu.is_none() {
            return;
        }
        let refreshed = self
            .menu_data()
            .and_then(|data| match (data, &mut self.menu) {
                (Some(data), Some(menu)) => menu.refresh(data).map_err(error),
                _ => Ok(true),
            });
        match refreshed {
            Ok(true) => {}
            Ok(false) => self.menu = None,
            Err(e) => {
                self.menu = None;
                self.notify(format!("Menu cancelled: {e}"));
            }
        }
    }

    fn menu_stamp(&self) -> Option<crate::menu::Stamp> {
        let tab = self.ui.editor().active()?;
        let doc = self.ui.editor().document(tab).ok()?;
        Some((
            Target {
                tab,
                revision: doc.revision(),
            },
            self.ui.keys().profile(),
        ))
    }

    fn menu_event(&mut self, event: td_ui::menus::Event) -> Result<()> {
        use td_ui::menus::{Event as MenuEvent, Key, Outcome};
        let mut stamp = self.menu_stamp();
        let Some(menu) = &mut self.menu else {
            return Ok(());
        };
        // Cancellation needs no live document; it cannot execute an action.
        if matches!(
            event,
            MenuEvent::Key {
                key: Key::Dismiss | Key::Escape,
                ..
            }
        ) {
            stamp = Some(menu.stamp());
        } else if !menu.valid(stamp, self.ui.geometry()) {
            stamp = None;
        }
        let previous_group = menu.header_group();
        let target = menu.target;
        let wrap = menu.wrap;
        let auto_fill = menu.auto_fill;
        match menu.event(stamp, event) {
            Ok(Outcome::Activated(item)) => self.activate_item(item, target, wrap, auto_fill)?,
            Ok(Outcome::Dismissed) => {
                self.menu = None;
                self.frames.invalidate(true);
            }
            Ok(Outcome::Stale) => {
                self.menu = None;
                self.notify("Menu cancelled: document changed. Open the menu again.");
            }
            Ok(Outcome::Changed) => {
                if let Some(group) = menu
                    .header_group()
                    .filter(|group| Some(*group) != previous_group)
                {
                    // Header navigation refreshes application availability, as at opening.
                    self.open_menu(group)?;
                } else {
                    self.frames.invalidate(true);
                }
            }
            Ok(Outcome::Ignored | Outcome::Consumed) => {}
            Err(td_ui::menus::Error::NoRoom) => {
                self.menu = None;
                self.notify("Enlarge the window to show the complete menu. Keyboard commands remain available.");
            }
            Err(e) => {
                self.menu = None;
                self.notify(format!("Menu cancelled: {e}"));
            }
        }
        Ok(())
    }

    fn menu_pointer(&mut self, x: i64, y: i64) -> Result<bool> {
        if self.menu.is_none() {
            let Some(group) = crate::menu::header(self.ui.geometry(), x, y) else {
                return Ok(false);
            };
            self.open_menu(group)?;
        } else {
            self.menu_event(td_ui::menus::Event::Press { x, y })?;
        }
        Ok(true)
    }

    fn menu_chord(&mut self, chord: &str, repeated: bool) -> Result<()> {
        use td_ui::menus::{Event, Key};
        if repeated {
            return Ok(());
        }
        let key = match chord {
            "Escape" | "C-g" => {
                self.notice = None;
                Some(Key::Dismiss)
            }
            "F10" => Some(Key::Dismiss),
            "Up" => Some(Key::Up),
            "Down" => Some(Key::Down),
            "Left" => Some(Key::Left),
            "Right" => Some(Key::Right),
            // The keymap spells an unmodified space as itself.
            "Return" | "Space" | " " => Some(Key::Activate),
            _ => None,
        };
        self.menu_event(key.map_or(Event::Other, |key| Event::Key { key, repeated }))
    }

    fn activate_item(
        &mut self,
        item: crate::menu::Item,
        Target { tab, revision }: Target,
        wrap: bool,
        auto_fill: bool,
    ) -> Result<()> {
        use crate::menu::Item;
        self.menu = None;
        self.stop_pointer();
        self.client.cancel_repeat();
        self.frames.invalidate(true);
        let event = match item {
            Item::Command => {
                self.command_request(tab, revision)?;
                return Ok(());
            }
            Item::New => Event::New,
            Item::Open | Item::Save | Item::SaveAs => {
                self.file_request(
                    match item {
                        Item::Open => "open",
                        Item::Save => "save",
                        _ => "save-as",
                    },
                    tab,
                    revision,
                );
                return Ok(());
            }
            Item::Close => {
                self.close_tab(tab, revision);
                return Ok(());
            }
            Item::Quit => {
                self.close();
                return Ok(());
            }
            Item::SortName | Item::SortSize | Item::SortModified | Item::SortReverse => {
                if let Some(directory) = self.files.as_ref().and_then(|f| f.directory(tab)) {
                    let sort = match item {
                        Item::SortName => crate::directory::Sort::Name,
                        Item::SortSize => crate::directory::Sort::Size,
                        Item::SortModified => crate::directory::Sort::Modified,
                        _ => directory.sort,
                    };
                    let reverse = if item == Item::SortReverse {
                        !directory.reverse
                    } else {
                        directory.reverse
                    };
                    self.sort_directory(tab, revision, sort, reverse);
                }
                return Ok(());
            }
            Item::RenameEntry => {
                self.rename_request(tab, revision);
                return Ok(());
            }
            Item::NewDirectory => {
                self.mkdir_request(tab, revision);
                return Ok(());
            }
            Item::CopyFile => {
                self.copy_request(tab, revision);
                return Ok(());
            }
            Item::MarkDelete | Item::UnmarkDelete => {
                self.mark_directory(tab, revision, item == Item::MarkDelete);
                return Ok(());
            }
            Item::DeleteMarked => {
                self.delete_request(tab, revision);
                return Ok(());
            }
            Item::Cut | Item::Copy | Item::CopyPath | Item::CopyEntryPath | Item::Paste => {
                self.clipboard_request(
                    match item {
                        Item::Cut => "cut",
                        Item::Copy => "copy",
                        Item::CopyPath => "copy-path",
                        Item::CopyEntryPath => "copy-entry-path",
                        Item::Paste => "paste",
                        _ => return Err("non-clipboard menu item".into()),
                    },
                    tab,
                    revision,
                )?;
                return Ok(());
            }
            Item::Undo => Event::Edit {
                tab,
                revision,
                command: td_ui::editor_model::Command::Undo,
            },
            Item::Redo => Event::Edit {
                tab,
                revision,
                command: td_ui::editor_model::Command::Redo,
            },
            Item::SelectAll => Event::Edit {
                tab,
                revision,
                command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection {
                    anchor: 0,
                    caret: self.ui.editor().document(tab).map_err(error)?.text().len(),
                }),
            },
            Item::Windows => Event::Profile(Profile::Windows),
            Item::Emacs => Event::Profile(Profile::Emacs),
            Item::LineNumbers => Event::LineNumbers(!self.ui.line_numbers()),
            Item::Wrap => Event::Wrap {
                tab,
                revision,
                enabled: !wrap,
            },
            Item::AutoFill => Event::Edit {
                tab,
                revision,
                command: td_ui::editor_model::Command::AutoFill(!auto_fill),
            },
            Item::Fill => Event::Edit {
                tab,
                revision,
                command: td_ui::editor_model::Command::FillParagraph,
            },
            Item::Keys => {
                // Only a physical key or pointer press opens the list, as
                // F1 does: the control socket's keys and pointer carry no
                // press serial.
                if self.activation_serial.is_some() {
                    self.show_keys();
                } else {
                    self.notify("The key list opens from the keyboard or pointer: press F1.");
                }
                return Ok(());
            }
            Item::About => {
                self.notify("td-editor: experimental Wayland text editor. Pure std Rust; bitmap Unifont, warm palette. UTF-8 clipboard needs data-device v3. F7 checks spelling with an explicit local word list. No crash recovery or mail integration. F10 opens menus.");
                return Ok(());
            }
            Item::Spell => {
                // The shared action already renders startup feedback.
                let _ = self.spelling_request(tab, revision);
                return Ok(());
            }
            Item::Dictionary => {
                self.file_request("dictionary", tab, revision);
                return Ok(());
            }
            Item::NextMisspelling | Item::PreviousMisspelling => {
                self.spelling_selection(item == Item::PreviousMisspelling)?;
                return Ok(());
            }
            Item::GoToLine => {
                self.number_request(tab, revision, crate::number::Kind::Line)?;
                return Ok(());
            }
            Item::Replace => {
                self.replace_request(tab, revision)?;
                return Ok(());
            }
            Item::FillColumn => {
                self.number_request(tab, revision, crate::number::Kind::FillColumn)?;
                return Ok(());
            }
            Item::Find | Item::FindNext | Item::FindPrevious => {
                self.search_request(
                    match item {
                        Item::Find => "find",
                        Item::FindNext => "find-next",
                        _ => "find-previous",
                    },
                    tab,
                    revision,
                )?;
                return Ok(());
            }
        };
        if let Err(detail) = self.ui.dispatch(event) {
            self.notify(format!("Menu command refused: {detail}"));
        }
        Ok(())
    }

    fn close_tab(&mut self, tab: td_ui::editor_model::TabId, revision: u64) {
        if self.files.is_some() {
            let _ = self.start_close(Scope::Tab { tab, revision });
            return;
        }
        match self.ui.dispatch(Event::Close { tab, revision }) {
            Ok(_) => {
                self.labels.retain(|(id, _)| *id != tab);
                if self.ui.editor().active().is_none() {
                    self.client.close();
                }
                self.frames.invalidate(true);
            }
            Err(crate::Error::Dirty) => self.notify(
                "Tab has unsaved scratch text. Undo to clean, or close the window to discard all.",
            ),
            Err(detail) => self.notify(detail.to_string()),
        }
    }

    fn start_close(&mut self, scope: Scope) -> crate::Result<()> {
        self.menu = None;
        self.stop_pointer();
        self.client.cancel_repeat();
        if self.closing.is_some() {
            return Ok(());
        }
        if self.files.as_mut().is_some_and(|f| f.cancel_scan()) {
            self.notify("Cancelling large file scan. Close again when it stops.");
            return Err(crate::Error::Unavailable);
        }
        if self.reloading.is_some() || self.files.as_ref().is_some_and(|files| files.busy()) {
            self.notify(match scope {
                Scope::Tab { .. } => "File operation pending; wait before closing tabs.",
                Scope::Window => "File operation pending. Wait for completion, then close again; quitting does not cancel a write.",
            });
            return Err(crate::Error::Unavailable);
        }
        let prepared = (|| {
            let id = self
                .last_dialog_id
                .checked_add(1)
                .ok_or(crate::Error::Exhausted)?;
            Ok((id, Close::new(self.ui.editor(), scope)?))
        })();
        match prepared {
            Ok((id, close)) => {
                self.prompt = None;
                self.conflict = None;
                self.notice = None;
                self.closing = Some(close);
                self.last_dialog_id = id;
                self.advance_close()
            }
            Err(detail) => {
                self.notify(format!("Close refused: {detail}"));
                Err(detail)
            }
        }
    }

    fn advance_close(&mut self) -> crate::Result<()> {
        if self.files.as_ref().is_some_and(|files| files.busy()) {
            return Ok(());
        }
        self.frames.invalidate(true);
        let Some(close) = self.closing.as_ref() else {
            return Ok(());
        };
        match close.next(self.ui.editor()) {
            Ok(Some(_)) => return Ok(()),
            Err(detail) => {
                self.closing = None;
                self.notify(format!(
                    "Close cancelled: documents changed ({detail}); all remaining tabs retained."
                ));
                return Err(detail);
            }
            Ok(None) => {}
        }
        let Some(close) = self.closing.take() else {
            return Ok(());
        };
        match close.complete(&mut self.ui) {
            Ok(Closed::Window) => self.client.close(),
            Ok(Closed::Tab(tab)) => {
                self.labels.retain(|(id, _)| *id != tab);
                if let Some(files) = &mut self.files {
                    files.forget(tab);
                }
                if self.ui.editor().active().is_none() {
                    self.client.close();
                }
            }
            Err(detail) => {
                self.notify(format!("Close cancelled: {detail}"));
                return Err(detail);
            }
        }
        Ok(())
    }

    fn cancel_close(&mut self) {
        self.closing = None;
        self.closing_save = false;
        self.prompt = None;
        self.notify(if self.files.as_ref().is_some_and(|f| f.busy()) {
            "Close cancelled; the pending Save will still finish."
        } else {
            "Close cancelled; tabs retained. Completed saves are not reverted."
        });
    }

    fn discard_close(&mut self, target: Target) -> crate::Result<()> {
        self.closing
            .as_mut()
            .ok_or(crate::Error::Unavailable)?
            .discard(self.ui.editor(), target)?;
        self.advance_close()
    }

    fn close_chord(&mut self, chord: &str, repeated: bool) {
        if repeated {
            return;
        }
        if matches!(chord, "Escape" | "C-g") {
            self.cancel_close();
            return;
        }
        if self.closing_save || !self.close_answer_visible() {
            return;
        }
        let Some(close) = &mut self.closing else {
            return;
        };
        let target = match close.next(self.ui.editor()) {
            Ok(Some(target)) => target,
            _ => {
                let _ = self.advance_close();
                return;
            }
        };
        match chord {
            "C-d" => {
                if let Err(detail) = self.discard_close(target) {
                    // Completion already consumes the coordinator and reports
                    // its own error. Only an approval failure needs cleanup.
                    if self.closing.take().is_some() {
                        self.notify(format!("Discard refused: {detail}"));
                    }
                }
            }
            "C-s" => {
                if !self.file_request("save", target.tab, target.revision) {
                    self.close_failed();
                } else {
                    self.closing_save = self.files.as_ref().is_some_and(|f| f.busy());
                }
            }
            _ => {}
        }
    }

    fn close_failed(&mut self) {
        self.closing = None;
        let detail = self.notice.take().unwrap_or_default();
        self.notify(format!("Close cancelled; tabs retained. {detail}"));
    }

    fn conflict_chord(&mut self, chord: &str, repeated: bool) {
        if repeated {
            return;
        }
        if matches!(chord, "Escape" | "C-g") {
            if let Err(detail) = self.cancel_conflict() {
                self.notify(format!("Reload cancellation outcome unavailable: {detail}"));
            }
            return;
        }
        if self.reloading.is_some() || !self.close_answer_visible() {
            return;
        }
        let Some(conflict) = self.conflict.as_mut() else {
            return;
        };
        let target = match conflict.target(self.ui.editor()) {
            Ok(target) => target,
            Err(detail) => {
                self.conflict = None;
                self.notify(format!(
                    "Conflict question cancelled: {detail}; text retained. Retry Save."
                ));
                return;
            }
        };
        if chord == "C-s" && !conflict.needs_discard() {
            self.conflict = None;
            self.file_request("save-as", target.tab, target.revision);
            return;
        }
        let discard = match chord {
            "C-r" => false,
            "C-d" if conflict.needs_discard() => true,
            _ => return,
        };
        match conflict.answer(self.ui.editor(), discard) {
            Ok(Some(permit)) => {
                self.start_reload(target, permit);
            }
            Ok(None) => self.frames.invalidate(true),
            Err(detail) => {
                self.conflict = None;
                self.notify(format!("Reload refused: {detail}; text retained"));
            }
        }
    }

    fn start_reload(&mut self, target: Target, permit: td_ui::editor_dialog::Reload) -> bool {
        self.conflict = None;
        let result = self
            .files
            .as_mut()
            .ok_or_else(|| "File session unavailable".to_string())
            .and_then(|files| files.reload(&self.ui, permit));
        match result {
            Ok(()) => {
                self.reloading = Some(target);
                self.frames.invalidate(true);
                true
            }
            Err(detail) => {
                self.notify(format!("Reload refused: {detail}; text retained"));
                false
            }
        }
    }

    fn cancel_conflict(&mut self) -> crate::Result<()> {
        self.conflict = None;
        let outcome = if let Some(ControlFile::Reload(id)) = self.control_file_job.as_ref() {
            let result = self
                .control_jobs
                .reloaded(*id, Ok(ReloadOutcome::Cancelled));
            self.control_file_job = None;
            result
        } else {
            Ok(())
        };
        if self.reloading.take().is_some() {
            if let Some(files) = self.files.as_mut() {
                files.cancel_reload();
            }
            self.notify(
                "Reload cancelled; pending read will finish without replacing text or baseline.",
            );
        } else {
            // Keep the original file diagnostic available after dismissal.
            self.frames.invalidate(true);
        }
        outcome
    }

    fn conflict_notice(&self) -> Option<String> {
        if let Some(target) = self.reloading {
            return Some(format!("Tab {}\nReading Reload candidate...\nEscape/Ctrl+G cancels Reload.\nOld text kept until accepted.\nWait before closing the window.", target.tab));
        }
        let conflict = self.conflict.as_ref()?;
        let target = match conflict.target(self.ui.editor()) {
            Ok(target) => target,
            Err(detail) => {
                return Some(format!(
                    "Conflict question changed.\n{detail}\nEscape/Ctrl+G cancels.\nRetry Save."
                ));
            }
        };
        let identity = format!("Tab {}", target.tab);
        if self.client.keyboard().is_none() || self.client.input().map.is_none() {
            return Some(format!(
                "{identity}\nInput unavailable.\nRestore the seat/keymap."
            ));
        }
        if !self.client.input().focused || !self.client.input().synchronized {
            return Some(format!("{identity}\nFocus editor.\nTap and release Shift."));
        }
        if !self.close_answer_visible() {
            return Some(format!(
                "{identity}\nEnlarge window to answer.\nEscape/Ctrl+G cancels."
            ));
        }
        let title = self
            .files
            .as_ref()
            .and_then(|files| {
                files
                    .labels()
                    .find(|(tab, _)| *tab == target.tab)
                    .map(|(_, title)| title)
            })
            .unwrap_or("Untitled");
        let short: String = title.chars().take(27).collect();
        let suffix = if short.len() < title.len() { "..." } else { "" };
        if conflict.needs_discard() {
            Some(format!("{identity}\n{short}{suffix}\nReload discards unsaved text.\nUndo history will be cleared.\nCtrl+D: Discard and reload\nEsc/Ctrl+G: Cancel entire Reload"))
        } else {
            let failure = if self
                .notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with("Close cancelled;"))
            {
                "Close cancelled; Save failed."
            } else {
                "Disk conflict; Save failed."
            };
            Some(format!("{identity}\n{short}{suffix}\n{failure}\nCtrl+R: Reload\nCtrl+S: Save As (new path)\nEsc/Ctrl+G: Cancel, show error"))
        }
    }

    fn close_answer_visible(&self) -> bool {
        let (width, height) = self.ui.geometry().dimensions();
        let scale = self.ui.geometry().scale().value();
        width >= 272 * scale
            && height >= 168 * scale
            && self.client.keyboard().is_some()
            && self.client.input().map.is_some()
            && self.client.input().focused
            && self.client.input().synchronized
    }

    fn closing_notice(&self) -> Option<String> {
        let close = self.closing.as_ref()?;
        let readiness = if self.client.keyboard().is_none() || self.client.input().map.is_none() {
            "Input unavailable: restore the seat/keymap to resolve close.\n"
        } else if !self.client.input().focused || !self.client.input().synchronized {
            "Input pending: focus the editor; tap and release Shift.\n"
        } else {
            ""
        };
        if self.closing_save {
            return Some(format!(
                "{readiness}Saving before close...\nEscape/Ctrl+G: Cancel closing (the Save still finishes)\nOther commands wait; no pending write is discarded."
            ));
        }
        match close.next(self.ui.editor()) {
            Ok(Some(target)) => {
                let title = self
                    .files
                    .as_ref()
                    .and_then(|f| {
                        f.labels()
                            .find(|(tab, _)| *tab == target.tab)
                            .map(|(_, label)| label)
                    })
                    .unwrap_or("Untitled");
                let identity = format!("Tab {}", target.tab);
                if !readiness.is_empty() {
                    return Some(format!("{identity}\n{readiness}"));
                }
                if !self.close_answer_visible() {
                    return Some(format!(
                        "{identity}\nEnlarge window to answer close.\nEscape/Ctrl+G cancels closing."
                    ));
                }
                let short: String = title.chars().take(27).collect();
                let suffix = if short.len() < title.len() { "..." } else { "" };
                Some(format!(
                    "{identity}\n{short}{suffix}\nCtrl+S: Save\nCtrl+D: Discard this tab\nEsc/Ctrl+G: Cancel closing\ncompleted saves stay saved"
                ))
            }
            Ok(None) => None,
            Err(detail) => Some(format!(
                "Close request changed ({detail}); Escape/Ctrl+G cancels.\nNo unapproved edits will be discarded."
            )),
        }
    }

    /// The path question's text, its entry last where a selection may show.
    fn path_notice(&self) -> Option<String> {
        let prompt = self.prompt.as_ref()?;
        if let PathAction::Delete(review) = &prompt.action {
            if !self.deletion_question_visible() {
                return Some(
                    "Deletion paused: enlarge window.\nEscape cancels; files unchanged.".into(),
                );
            }
            return Some(review.notice(prompt.text.text(), self.path_columns()));
        }
        if !matches!(prompt.completion, crate::path_completion::State::Idle) {
            let paused = if self.client.keyboard().is_none() || self.client.input().map.is_none() {
                "Path entry paused: restore keyboard/keymap"
            } else if !self.client.input().focused || !self.client.input().synchronized {
                "Path entry paused: focus editor; tap/release Shift"
            } else {
                ""
            };
            return Some(
                prompt.completion_notice(
                    self.ui
                        .geometry()
                        .dimensions()
                        .0
                        .saturating_sub(16 * self.ui.geometry().scale().value())
                        / (8 * self.ui.geometry().scale().value()),
                    self.completion_rows(),
                    paused,
                    self.closing.is_some(),
                ),
            );
        }
        let readiness = if self.client.keyboard().is_none() || self.client.input().map.is_none() {
            "Path entry paused: keyboard unavailable; restore the seat/keymap.\n"
        } else if !self.client.input().focused || !self.client.input().synchronized {
            "Path entry paused: focus the editor; tap and release Shift.\n"
        } else {
            ""
        };
        let closing = if self.closing.is_some() {
            "Save before close: Escape/Ctrl+G cancels ALL closing.\n"
        } else {
            ""
        };
        if let (Some(said), "") = (&self.notice, readiness) {
            // What the last key was answered, over the text it was about.
            let shown = crate::path_entry::Shown::of(&prompt.text);
            let admission = td_alloc::Alloc::UNLIMITED;
            return td_alloc::format_in(&admission, format_args!("{closing}{said}\n{shown}")).ok();
        }
        Some(format!("{readiness}{closing}{}", prompt.notice()))
    }

    /// Where the path question's selection stands in its `notice`: a
    /// completion and a deletion have none.
    fn path_selection(&self, notice: Option<&str>) -> std::ops::Range<usize> {
        let (Some(notice), Some(prompt)) = (notice, &self.prompt) else {
            return 0..0;
        };
        if prompt.text.selection().is_none()
            || matches!(prompt.action, PathAction::Delete(_))
            || !matches!(prompt.completion, crate::path_completion::State::Idle)
        {
            return 0..0;
        }
        let shown = crate::path_entry::Shown::of(&prompt.text);
        let lead = notice.chars().count().saturating_sub(shown.len());
        lead + shown.selected.start..lead + shown.selected.end
    }

    fn spelling_request(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
    ) -> crate::Result<Option<u64>> {
        if self.ui.editor().document(tab)?.directory() {
            self.notify("Directory listings cannot be spell checked.");
            return Err(crate::Error::Unavailable);
        }
        self.menu = None;
        self.stop_pointer();
        self.client.cancel_repeat();
        self.clipboard.incoming = None;
        self.searches.cancel_wrap();
        if let Err(detail) = self.ui.dispatch(Event::CancelInput) {
            self.notify(format!("Spelling request refused: {detail}"));
            return Err(detail);
        }
        self.frames.invalidate(true);
        let result = self.spelling.start(self.ui.editor(), tab, revision);
        match result {
            Ok(Some(_)) => self.notice = None,
            Ok(None) => self.notify(if self.files.is_some() {
                "Spelling: no dictionary. Use Format > Dictionary to load a local English word list."
            } else {
                "Spelling: no dictionary. Scratch preview cannot load dictionaries; use --window."
            }),
            Err(detail) => self.notify(format!("Spelling request refused: {detail}")),
        }
        self.observe_control_jobs();
        result
    }

    fn observe_control_jobs(&mut self) {
        self.frames
            .invalidate(self.control_jobs.observe(self.ui.editor(), &self.spelling));
    }

    fn spelling_selection(&mut self, previous: bool) -> Result<()> {
        if self.spelling.checking_active(self.ui.editor()) {
            self.notify("Spelling is still checking this document. Wait for results, or Escape/Ctrl+G to cancel.");
            return Ok(());
        }
        let Some(range) = self
            .spelling
            .select(self.ui.editor(), previous)
            .map_err(error)?
        else {
            self.notify("No stored misspelling in that direction. Check Spelling with F7; navigation does not wrap.");
            return Ok(());
        };
        let tab = self.ui.editor().active().ok_or("no document")?;
        let revision = self.ui.editor().document(tab).map_err(error)?.revision();
        self.ui
            .dispatch(Event::Edit {
                tab,
                revision,
                command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection {
                    anchor: range.start,
                    caret: range.end,
                }),
            })
            .map_err(error)?;
        self.frames.invalidate(true);
        self.cancel_stale_paste();
        Ok(())
    }

    fn directory_entry_path(&self, tab: td_ui::editor_model::TabId) -> Option<PathBuf> {
        let row = self.directory_row(tab)?;
        self.files.as_ref()?.directory(tab)?.entry(row)
    }

    fn directory_row(&self, tab: td_ui::editor_model::TabId) -> Option<usize> {
        let doc = self.ui.editor().document(tab).ok()?;
        Some(
            doc.text()
                .get(..doc.selection().caret)?
                .bytes()
                .filter(|b| *b == b'\n')
                .count(),
        )
    }

    fn mark_directory(&mut self, tab: td_ui::editor_model::TabId, revision: u64, delete: bool) {
        let result = self
            .files
            .as_mut()
            .ok_or_else(|| "Not a file window".to_string())
            .and_then(|files| files.mark_directory(&mut self.ui, tab, revision, delete));
        match result {
            Ok(()) => {
                self.menu = None;
                self.stop_pointer();
                self.control_mutation_accepted();
                self.notify(if delete {
                    "Marked for deletion; x reviews, u unmarks"
                } else {
                    "Deletion mark removed"
                });
            }
            Err(detail) => self.notify(format!("Mark refused: {detail}")),
        }
    }

    fn delete_request(&mut self, tab: td_ui::editor_model::TabId, revision: u64) {
        let prepared = (|| -> Result<(crate::files::DeletePlan, PathIdentity)> {
            let files = self.files.as_ref().ok_or("Not a file window")?;
            if files.busy() {
                return Err("File operation pending; wait before deletion".into());
            }
            let plan = files
                .directory(tab)
                .ok_or("Not a directory tab")?
                .delete_plan()?;
            let point = self
                .ui
                .editor()
                .revision_point(tab, revision)
                .map_err(error)?;
            let id = self
                .last_dialog_id
                .checked_add(1)
                .ok_or("Dialog counter exhausted")?;
            Ok((plan, PathIdentity { id, point }))
        })();
        match prepared {
            Ok((plan, identity)) => {
                self.last_dialog_id = identity.id;
                self.menu = None;
                self.notice = None;
                self.stop_pointer();
                self.client.cancel_repeat();
                self.ask_path(
                    PathAction::Delete(DeletePrompt { plan, page: 0 }),
                    Some(identity),
                );
            }
            Err(detail) => self.notify(format!("Deletion refused: {detail}")),
        }
    }

    fn copy_request(&mut self, tab: td_ui::editor_model::TabId, revision: u64) {
        let prepared = (|| -> Result<(crate::files::RenameSource, PathIdentity)> {
            let files = self.files.as_ref().ok_or("Not a file window")?;
            if files.busy() {
                return Err("File operation pending; wait before copying".into());
            }
            let doc = self.ui.editor().document(tab).map_err(error)?;
            let row = doc
                .text()
                .get(..doc.selection().caret)
                .ok_or("Invalid directory selection")?
                .bytes()
                .filter(|b| *b == b'\n')
                .count();
            let source = files
                .directory(tab)
                .and_then(|directory| directory.copy_source(row))
                .ok_or("Select a regular file; directories and links are not copied")?;
            let id = self
                .last_dialog_id
                .checked_add(1)
                .ok_or("Dialog counter exhausted")?;
            let point = self
                .ui
                .editor()
                .revision_point(tab, revision)
                .map_err(error)?;
            Ok((source, PathIdentity { id, point }))
        })();
        match prepared {
            Ok((source, identity)) => {
                self.last_dialog_id = identity.id;
                self.menu = None;
                self.notice = None;
                self.stop_pointer();
                self.client.cancel_repeat();
                self.ask_path(PathAction::Copy(source), Some(identity));
            }
            Err(detail) => self.notify(format!("Copy refused: {detail}")),
        }
    }

    fn mkdir_request(&mut self, tab: td_ui::editor_model::TabId, revision: u64) {
        let prepared = (|| -> Result<(crate::files::DirectorySource, PathIdentity)> {
            let files = self.files.as_ref().ok_or("Not a file window")?;
            if files.busy() {
                return Err("File operation pending; wait before creating a directory".into());
            }
            let source = files
                .directory(tab)
                .ok_or("Not a directory tab")?
                .creation_source();
            let id = self
                .last_dialog_id
                .checked_add(1)
                .ok_or("Dialog counter exhausted")?;
            let point = self
                .ui
                .editor()
                .revision_point(tab, revision)
                .map_err(error)?;
            Ok((source, PathIdentity { id, point }))
        })();
        match prepared {
            Ok((source, identity)) => {
                self.last_dialog_id = identity.id;
                self.menu = None;
                self.notice = None;
                self.stop_pointer();
                self.client.cancel_repeat();
                self.ask_path(PathAction::Mkdir(source), Some(identity));
            }
            Err(detail) => self.notify(format!("Directory creation refused: {detail}")),
        }
    }

    fn rename_request(&mut self, tab: td_ui::editor_model::TabId, revision: u64) {
        let prepared = (|| -> Result<(crate::files::RenameSource, PathIdentity)> {
            let files = self.files.as_ref().ok_or("Not a file window")?;
            if files.busy() {
                return Err("File operation pending; wait before renaming".into());
            }
            let doc = self.ui.editor().document(tab).map_err(error)?;
            let row = doc
                .text()
                .get(..doc.selection().caret)
                .ok_or("Invalid directory selection")?
                .bytes()
                .filter(|b| *b == b'\n')
                .count();
            let source = files
                .directory(tab)
                .and_then(|directory| directory.rename_source(row))
                .ok_or("No directory entry selected")?;
            let id = self
                .last_dialog_id
                .checked_add(1)
                .ok_or("Dialog counter exhausted")?;
            let point = self
                .ui
                .editor()
                .revision_point(tab, revision)
                .map_err(error)?;
            Ok((source, PathIdentity { id, point }))
        })();
        match prepared {
            Ok((source, identity)) => {
                self.last_dialog_id = identity.id;
                self.menu = None;
                self.notice = None;
                self.stop_pointer();
                self.client.cancel_repeat();
                self.ask_path(PathAction::Rename(source), Some(identity));
            }
            Err(detail) => self.notify(format!("Rename refused: {detail}")),
        }
    }

    fn sort_directory(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
        sort: crate::directory::Sort,
        reverse: bool,
    ) {
        let result = self
            .files
            .as_mut()
            .ok_or_else(|| "Not a file window".to_string())
            .and_then(|files| files.sort_directory(&mut self.ui, tab, revision, sort, reverse));
        match result {
            Ok(()) => {
                self.stop_pointer();
                self.client.cancel_repeat();
                self.notify(format!(
                    "Directory sort: {}{}; directories first; dates UTC",
                    sort.label(),
                    if reverse { " (reversed)" } else { "" }
                ));
            }
            Err(detail) => self.notify(format!("Sort refused: {detail}")),
        }
    }

    fn browse_directory(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
        path: std::path::PathBuf,
        new_tab: bool,
    ) {
        self.stop_pointer();
        self.client.cancel_repeat();
        let result = self
            .files
            .as_mut()
            .ok_or_else(|| "Directory worker unavailable".to_string())
            .and_then(|files| files.browse(&self.ui, tab, revision, path, new_tab));
        self.notify(match result {
            Ok(()) => "Opening path...".into(),
            Err(detail) => detail,
        });
    }

    fn file_request(&mut self, name: &str, tab: td_ui::editor_model::TabId, revision: u64) -> bool {
        if matches!(name, "save" | "save-as")
            && self.files.as_ref().and_then(|f| f.span(tab)).is_some()
        {
            self.notify("Large files are read-only.");
            return false;
        }
        if matches!(name, "save" | "save-as")
            && self
                .ui
                .editor()
                .document(tab)
                .is_ok_and(|doc| doc.directory())
        {
            self.notify("Directory listings are read-only; nothing written.");
            return false;
        }
        self.menu = None;
        self.stop_pointer();
        let Some(files) = &mut self.files else {
            return false;
        };
        self.client.cancel_repeat();
        if files.busy() {
            self.notify("File operation pending; wait before trying again.");
            false
        } else if name == "save" && files.associated(tab) {
            let result = files.save(&self.ui, tab, revision, None);
            let accepted = result.is_ok();
            self.notify(match result {
                Ok(()) => "Saving snapshot; newer edits will remain unsaved.".into(),
                Err(detail) => detail,
            });
            accepted
        } else {
            let identity = if self.closing.is_some() {
                None
            } else {
                let prepared = self
                    .last_dialog_id
                    .checked_add(1)
                    .ok_or(crate::Error::Exhausted)
                    .and_then(|id| {
                        self.ui
                            .editor()
                            .revision_point(tab, revision)
                            .map(|point| PathIdentity { id, point })
                    });
                match prepared {
                    Ok(identity) => {
                        self.last_dialog_id = identity.id;
                        Some(identity)
                    }
                    Err(detail) => {
                        self.notify(format!("Path question refused: {detail}; text retained"));
                        return false;
                    }
                }
            };
            self.notice = None;
            let action = if name == "open" {
                PathAction::Open
            } else if name == "dictionary" {
                PathAction::Dictionary
            } else {
                PathAction::Save { tab, revision }
            };
            self.ask_path(action, identity)
        }
    }

    /// Shows the question for `action`; whether it is shown.
    fn ask_path(&mut self, action: PathAction, identity: Option<PathIdentity>) -> bool {
        match PathPrompt::new(action, identity) {
            Some(prompt) => self.prompt = Some(prompt),
            None => self.notify("Path question refused: not enough memory; text retained"),
        }
        self.frames.invalidate(true);
        self.prompt.is_some()
    }

    fn deletion_question_visible(&self) -> bool {
        self.path_columns() >= 32
            && self.ui.geometry().dimensions().1 >= 168 * self.ui.geometry().scale().value()
    }

    fn path_columns(&self) -> usize {
        let scale = self.ui.geometry().scale().value();
        (self.ui.geometry().dimensions().0.saturating_sub(16 * scale) / (8 * scale)).clamp(1, 64)
    }

    fn path_chord(&mut self, chord: &str, repeated: bool) {
        if repeated {
            return;
        }
        if self.clipboard.incoming.is_none() {
            self.notice = None;
        }
        let Some(mut prompt) = self.prompt.take() else {
            return;
        };
        self.frames.invalidate(true);
        match chord {
            "Escape" | "C-g" => {
                if self.closing.take().is_some() {
                    self.notify(
                        "Close cancelled; tabs retained. Completed saves are not reverted.",
                    );
                }
                self.closing_save = false;
                return;
            }
            // The text is not whole until the paste asked for is in it.
            "Return" if prompt.pasting && self.clipboard.incoming.is_some() => {}
            "Return" => {
                if prompt.text.text().is_empty() {
                    self.prompt = Some(prompt);
                    return;
                }
                if let PathAction::Delete(review) = &prompt.action {
                    if prompt.text.text() != "DELETE" || !self.deletion_question_visible() {
                        self.prompt = Some(prompt);
                        return;
                    }
                    let result = prompt
                        .identity
                        .as_ref()
                        .ok_or(crate::Error::Unavailable)
                        .and_then(|identity| {
                            self.ui.editor().check_revision(&identity.point)?;
                            self.control_delete_job(
                                Target {
                                    tab: identity.point.tab(),
                                    revision: identity.point.revision(),
                                },
                                review.plan.clone(),
                            )
                        });
                    if let Err(detail) = result {
                        self.notify(format!("Deletion refused: {detail}"));
                    }
                    return;
                }
                if let PathAction::Copy(source) = &prompt.action {
                    if let Err(detail) =
                        source.copy_destination(std::ffi::OsStr::new(prompt.text.text()))
                    {
                        self.prompt = Some(prompt);
                        self.notify(format!("Copy refused: {detail}; name retained"));
                        return;
                    }
                    if self.files.as_ref().is_some_and(|files| files.busy())
                        || self.control_file_job.is_some()
                    {
                        self.prompt = Some(prompt);
                        self.notify(
                            "File operation pending; copy name retained. Try Return again.",
                        );
                        return;
                    }
                    let result = prompt
                        .identity
                        .as_ref()
                        .ok_or(crate::Error::Unavailable)
                        .and_then(|identity| {
                            self.ui.editor().check_revision(&identity.point)?;
                            self.control_copy_job(
                                Target {
                                    tab: identity.point.tab(),
                                    revision: identity.point.revision(),
                                },
                                source.clone(),
                                std::ffi::OsString::from(prompt.text.text()),
                            )
                        });
                    if let Err(detail) = result {
                        self.notify(format!("Copy refused: {detail}"));
                    }
                    return;
                }
                if let PathAction::Mkdir(source) = &prompt.action {
                    let result = prompt
                        .identity
                        .as_ref()
                        .ok_or(crate::Error::Unavailable)
                        .and_then(|identity| {
                            self.ui.editor().check_revision(&identity.point)?;
                            self.control_mkdir_job(
                                Target {
                                    tab: identity.point.tab(),
                                    revision: identity.point.revision(),
                                },
                                source.clone(),
                                std::ffi::OsString::from(prompt.text.text()),
                            )
                        });
                    if let Err(detail) = result {
                        self.notify(format!("Directory creation refused: {detail}"));
                    }
                    return;
                }
                if let PathAction::Rename(source) = &prompt.action {
                    if let Err(detail) =
                        source.copy_destination(std::ffi::OsStr::new(prompt.text.text()))
                    {
                        self.prompt = Some(prompt);
                        self.notify(format!("Rename refused: {detail}; name retained"));
                        return;
                    }
                    if self.files.as_ref().is_some_and(|files| files.busy())
                        || self.control_file_job.is_some()
                    {
                        self.prompt = Some(prompt);
                        self.notify(
                            "File operation pending; move name retained. Try Return again.",
                        );
                        return;
                    }
                    let result = prompt
                        .identity
                        .as_ref()
                        .ok_or(crate::Error::Unavailable)
                        .and_then(|identity| {
                            self.ui.editor().check_revision(&identity.point)?;
                            self.control_rename_job(
                                Target {
                                    tab: identity.point.tab(),
                                    revision: identity.point.revision(),
                                },
                                source.clone(),
                                std::ffi::OsString::from(prompt.text.text()),
                            )
                        });
                    if let Err(detail) = result {
                        self.notify(format!("Rename refused: {detail}"));
                    }
                    return;
                }
                let Some(files) = &mut self.files else {
                    return;
                };
                let path = PathBuf::from(prompt.text.text());
                let result = match prompt.action {
                    PathAction::Open => files.open(path),
                    PathAction::Dictionary => files.dictionary(path),
                    PathAction::Save { tab, revision } => {
                        files.save(&self.ui, tab, revision, Some(path))
                    }
                    // Path mutations return above through pinned job helpers.
                    PathAction::Rename(_) => Err("Rename requires a pinned source".into()),
                    PathAction::Delete(_) => Err("Deletion requires a confirmed plan".into()),
                    PathAction::Mkdir(_) => Err("Creation requires a pinned directory".into()),
                    PathAction::Copy(_) => Err("Copy requires a pinned source".into()),
                };
                let close_failed = self.closing.is_some() && result.is_err();
                if self.closing.is_some() {
                    self.closing_save = result.is_ok();
                }
                self.notify(match result {
                    Ok(()) => "File operation pending...".into(),
                    Err(detail) => detail,
                });
                if close_failed {
                    self.close_failed();
                }
                return;
            }
            "Tab" | "S-Tab" | "Up" | "Down" | "PageUp" | "PageDown" => {
                if let PathAction::Delete(review) = &mut prompt.action {
                    review.page(
                        matches!(chord, "S-Tab" | "Up" | "PageUp"),
                        self.path_columns(),
                    );
                    self.prompt = Some(prompt);
                    return;
                }
                if matches!(prompt.action, PathAction::Mkdir(_)) {
                    self.prompt = Some(prompt);
                    return;
                }
                let backward = matches!(chord, "S-Tab" | "Up");
                match &mut prompt.completion {
                    crate::path_completion::State::Pending(_) => {}
                    crate::path_completion::State::Ready(matches)
                        if chord != "Tab" || !matches.descend(prompt.text.text()) =>
                    {
                        let path = if matches!(chord, "PageUp" | "PageDown") {
                            matches.page_by(chord == "PageUp", self.completion_rows())
                        } else {
                            matches.cycle(backward)
                        };
                        if let Some(path) = path {
                            if prompt.text.set_text(path).is_err() {
                                prompt.completion =
                                    crate::path_completion::State::Failed(UNTYPED.into());
                            }
                        }
                    }
                    _ if matches!(chord, "Tab" | "S-Tab") => {
                        // The whole path is completed, so the caret goes to
                        // its end.
                        prompt.text.put(usize::MAX, false);
                        if let Err(detail) = self.request_path_completion(&mut prompt) {
                            prompt.completion = crate::path_completion::State::Failed(detail);
                        }
                    }
                    _ => {}
                }
            }
            _ => {
                use crate::path_entry::Key;
                let confirming = matches!(prompt.action, PathAction::Delete(_));
                let key = crate::path_entry::key(self.ui.keys().profile(), chord, confirming);
                if key.is_some() {
                    prompt.completion = crate::path_completion::State::Idle;
                }
                let edited = match key {
                    None => Ok(()),
                    Some(Key::Edit(action)) => prompt.text.act(action).map(drop),
                    Some(Key::Clear) => {
                        prompt.text.clear();
                        Ok(())
                    }
                    Some(Key::Paste) => {
                        prompt.pasting = self.prompt_paste();
                        Ok(())
                    }
                };
                if edited.is_err() {
                    self.notify("Not entered: a path has at most 4096 bytes.");
                }
            }
        }
        self.prompt = Some(prompt);
    }

    /// Asks for the clipboard's text for the path question; whether it is
    /// on its way.
    fn prompt_paste(&mut self) -> bool {
        let target = self.ui.editor().active().and_then(|tab| {
            let document = self.ui.editor().document(tab).ok()?;
            Some((tab, document.revision()))
        });
        let Some((tab, revision)) =
            target.filter(|_| self.client.input().focused && self.client.clipboard())
        else {
            self.notify("Clipboard unavailable: focus the window and require data-device v3.");
            return false;
        };
        if self.receive_paste(tab, revision, true).is_err() {
            self.notify("Paste refused: the display connection failed.");
        }
        self.clipboard.incoming.is_some()
    }

    /// The clipboard's text, for the path question that asked for it. The
    /// line end a copied path often has is no part of the path.
    fn prompt_pasted(&mut self, paste: Result<td_ui::editor_clipboard::Paste>) {
        let inserted = paste.and_then(|paste| paste.finish(self.ui.editor()).map_err(error));
        self.notice = None;
        self.frames.invalidate(true);
        let Some(prompt) = &mut self.prompt else {
            return;
        };
        prompt.pasting = false;
        let refused = match inserted {
            Ok(Some((_, _, td_ui::editor_model::Command::Insert(text)))) => {
                prompt.completion = crate::path_completion::State::Idle;
                match prompt.text.paste(text.trim_end_matches(['\r', '\n'])) {
                    Ok(_) => return,
                    Err(refusal) => refusal.to_string(),
                }
            }
            Ok(_) => "the clipboard is empty".into(),
            Err(detail) => detail,
        };
        let admission = td_alloc::Alloc::UNLIMITED;
        let said = td_alloc::format_in(&admission, format_args!("Paste refused: {refused}"));
        self.notify(said.unwrap_or_default());
    }

    fn request_path_completion(&mut self, prompt: &mut PathPrompt) -> Result<()> {
        let text = match &prompt.action {
            PathAction::Copy(source) | PathAction::Rename(source) => source
                .path()
                .parent()
                .ok_or("Source has no parent")?
                .join(prompt.text.text())
                .into_os_string()
                .into_string()
                .map_err(|_| "Completion needs a UTF-8 parent; literal names still work")?,
            _ => prompt.text.text().to_string(),
        };
        let id = self
            .last_completion
            .checked_add(1)
            .ok_or("completion counter exhausted")?;
        if self.path_completion.is_none() {
            let remote = self.files.as_ref().and_then(|files| files.remote());
            self.path_completion = Some(crate::path_completion::Worker::start_for(remote)?);
        }
        self.path_completion
            .as_mut()
            .ok_or("completion worker unavailable")?
            .request(id, text, matches!(prompt.action, PathAction::Dictionary))?;
        self.last_completion = id;
        prompt.completion = crate::path_completion::State::Pending(id);
        Ok(())
    }

    fn completed_path(&mut self, id: u64, result: Result<crate::path_completion::Matches>) {
        let Some(prompt) = &mut self.prompt else {
            return;
        };
        if !matches!(prompt.completion, crate::path_completion::State::Pending(pending) if pending == id)
        {
            return;
        }
        let current = if let Some(identity) = &prompt.identity {
            self.ui.editor().check_revision(&identity.point).is_ok()
        } else {
            self.closing
                .as_ref()
                .is_some_and(|closing| matches!(closing.next(self.ui.editor()), Ok(Some(_))))
        };
        prompt.completion = match result {
            Ok(matches) if current => {
                if prompt.text.set_text(matches.prefix()).is_ok() {
                    crate::path_completion::State::Ready(matches)
                } else {
                    crate::path_completion::State::Failed(UNTYPED.into())
                }
            }
            Ok(_) => crate::path_completion::State::Failed(
                "document changed; reopen the path prompt".into(),
            ),
            Err(detail) => crate::path_completion::State::Failed(detail),
        };
        self.frames.invalidate(true);
    }

    fn close_notice(&self) -> &'static str {
        if self.client.keyboard().is_none() || self.client.input().map.is_none() {
            "Cannot confirm discard: keyboard unavailable.\nScratch text is retained in memory.\nRestore keyboard/map to cancel or discard.\nTerminating this process loses ALL scratch text."
        } else if !self.client.input().focused || !self.client.input().synchronized {
            "Discard pending; input not ready.\nFocus the editor; tap and release Shift.\nThen Ctrl+D: Discard ALL; Escape/Ctrl+G: Cancel.\nSave is unavailable in this scratch preview."
        } else {
            "Discard ALL unsaved scratch text?\nSave is unavailable in this preview.\nCtrl+D: Discard and quit\nEscape / Ctrl+G: Cancel"
        }
    }
}

impl Window {
    fn entry_notice<'a>(&self, storage: &'a mut [u8]) -> Option<&'a str> {
        let input = self.client.input();
        let missing = self.client.keyboard().is_none() || input.map.is_none();
        let unfocused = !input.focused || !input.synchronized;
        if let Some(prompt) = &self.number {
            let paused = if missing {
                "keyboard unavailable; restore the seat/keymap.\n"
            } else if unfocused {
                "focus the editor; tap and release Shift.\n"
            } else {
                ""
            };
            return Some(
                prompt
                    .notice(paused, storage)
                    .unwrap_or("Number unavailable"),
            );
        }
        if let Some(prompt) = &self.command {
            let paused = if missing {
                "Command paused: keyboard unavailable; restore the seat/keymap.\n"
            } else if unfocused {
                "Command paused: focus the editor; tap and release Shift.\n"
            } else {
                ""
            };
            return Some(
                prompt
                    .notice(paused, storage)
                    .unwrap_or("Command unavailable"),
            );
        }
        if let Some(prompt) = &self.search {
            let paused = if missing {
                "Find paused: keyboard unavailable; restore the seat/keymap.\n"
            } else if unfocused {
                "Find paused: focus the editor; tap and release Shift.\n"
            } else {
                ""
            };
            return Some(prompt.notice(paused, storage).unwrap_or("Find unavailable"));
        }
        if let Some(prompt) = &self.replace {
            let paused = if missing {
                Some("Replace paused: restore seat/keymap.")
            } else if unfocused {
                Some("Replace paused: focus; tap Shift.")
            } else {
                None
            };
            return Some(
                prompt
                    .notice(paused, storage)
                    .unwrap_or("Replace unavailable"),
            );
        }
        None
    }

    fn replace_request(&mut self, tab: td_ui::editor_model::TabId, revision: u64) -> Result<()> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let prompt = match crate::replace::Prompt::new(
            self.ui.editor(),
            tab,
            revision,
            &self.searches,
            &admission,
        ) {
            Err(crate::Error::Limit) => {
                self.notify_limit("Replace refused: limit");
                return Ok(());
            }
            Ok(prompt) => prompt,
            Err(detail) => {
                self.notify(format!("Replace refused: {detail}"));
                return Ok(());
            }
        };
        self.ui.dispatch(Event::CancelInput).map_err(error)?;
        self.stop_pointer();
        self.client.cancel_repeat();
        self.clipboard.incoming = None;
        self.searches.cancel_wrap();
        self.menu = None;
        self.search = None;
        self.number = None;
        self.command = None;
        self.replace = Some(prompt);
        self.notice = None;
        self.frames.invalidate(true);
        Ok(())
    }

    fn replace_chord(&mut self, chord: &str, repeated: bool) -> Result<()> {
        if repeated {
            return Ok(());
        }
        let Some(mut prompt) = self.replace.take() else {
            return Ok(());
        };
        self.frames.invalidate(true);
        if matches!(chord, "Escape" | "C-g") {
            self.searches.cancel_wrap();
            self.notice = None;
            self.ui.dispatch(Event::CancelInput).map_err(error)?;
            return Ok(());
        }
        let admission = td_alloc::Alloc::UNLIMITED;
        if let Err(detail) = prompt.input(&mut self.ui, &mut self.searches, chord, &admission) {
            self.searches.cancel_wrap();
            self.notify(format!(
                "Replace cancelled: target changed or action refused ({detail})."
            ));
            return Ok(());
        }
        self.replace = Some(prompt);
        Ok(())
    }

    fn command_request(&mut self, tab: td_ui::editor_model::TabId, revision: u64) -> Result<()> {
        let prompt = match crate::command::Prompt::new(self.ui.editor(), tab, revision) {
            Ok(prompt) => prompt,
            Err(detail) => {
                self.notify(format!("Command prompt refused: {detail}"));
                return Ok(());
            }
        };
        self.ui.dispatch(Event::CancelInput).map_err(error)?;
        self.stop_pointer();
        self.client.cancel_repeat();
        self.clipboard.incoming = None;
        self.searches.cancel_wrap();
        self.menu = None;
        self.search = None;
        self.number = None;
        self.command = Some(prompt);
        self.replace = None;
        self.notice = None;
        self.frames.invalidate(true);
        Ok(())
    }

    fn command_chord(&mut self, chord: &str, repeated: bool) -> Result<()> {
        if repeated {
            return Ok(());
        }
        let Some(mut prompt) = self.command.take() else {
            return Ok(());
        };
        self.frames.invalidate(true);
        if matches!(chord, "Escape" | "C-g") {
            self.notice = None;
            self.ui.dispatch(Event::CancelInput).map_err(error)?;
            return Ok(());
        }
        if chord == "Return" {
            match prompt.submit(self.ui.editor()) {
                Ok(Some((tab, revision, item))) => {
                    let auto_fill = self.ui.editor().document(tab).map_err(error)?.auto_fill();
                    let wrap = self.ui.tab_view(tab).map_err(error)?.soft_wrap;
                    return self.activate_item(item, Target { tab, revision }, wrap, auto_fill);
                }
                Ok(None) => {}
                Err(detail) => {
                    self.notify(format!(
                        "Command cancelled: document or selection changed ({detail})."
                    ));
                    return Ok(());
                }
            }
        } else {
            prompt.type_chord(chord);
        }
        self.command = Some(prompt);
        Ok(())
    }

    fn number_request(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
        kind: crate::number::Kind,
    ) -> Result<()> {
        self.menu = None;
        self.stop_pointer();
        self.client.cancel_repeat();
        let prompt = match crate::number::Prompt::new(self.ui.editor(), tab, revision, kind) {
            Ok(prompt) => prompt,
            Err(e) => {
                self.notify(format!("{} refused: {e}", kind.label()));
                return Ok(());
            }
        };
        self.ui.dispatch(Event::CancelInput).map_err(error)?;
        self.searches.cancel_wrap();
        self.number = Some(prompt);
        self.search = None;
        self.command = None;
        self.replace = None;
        self.clipboard.incoming = None;
        self.notice = None;
        self.frames.invalidate(true);
        Ok(())
    }

    fn number_chord(&mut self, chord: &str, repeated: bool) -> Result<()> {
        if repeated {
            return Ok(());
        }
        let Some(mut prompt) = self.number.take() else {
            return Ok(());
        };
        self.frames.invalidate(true);
        if matches!(chord, "Escape" | "C-g") {
            self.notice = None;
            self.ui.dispatch(Event::CancelInput).map_err(error)?;
            return Ok(());
        }
        if chord == "Return" {
            use crate::number::Submission;
            if let (Ok((tab, revision)), Ok(td_ui::editor_model::Command::GoToLine(line))) =
                (prompt.target(self.ui.editor()), prompt.command())
            {
                if self.files.as_ref().and_then(|f| f.span(tab)).is_some() {
                    self.large_request(tab, revision, crate::large::Request::Line(line));
                    return Ok(());
                }
            }
            match prompt.submit(&mut self.ui) {
                Submission::Applied => {
                    self.notify(prompt.kind().success());
                    return Ok(());
                }
                Submission::Retry => {}
                Submission::ChangedTarget(e) => {
                    self.notify(format!(
                        "{} cancelled: {} ({e}).",
                        prompt.kind().label(),
                        prompt.kind().changed()
                    ));
                    return Ok(());
                }
                Submission::Refused(e) => {
                    self.notify(format!("{} refused: {e}", prompt.kind().label()));
                    return Ok(());
                }
            }
        } else {
            prompt.type_chord(chord);
        }
        self.number = Some(prompt);
        Ok(())
    }

    fn search_request(
        &mut self,
        name: &str,
        tab: td_ui::editor_model::TabId,
        revision: u64,
    ) -> Result<()> {
        self.menu = None;
        self.stop_pointer();
        self.client.cancel_repeat();
        let backward = matches!(name, "find-backward" | "find-previous");
        if matches!(name, "find-next" | "find-previous") && !self.searches.query().is_empty() {
            let query = self.searches.query().to_owned();
            self.find(tab, revision, &query, backward);
            return Ok(());
        }
        let admission = td_alloc::Alloc::UNLIMITED;
        let prompt = match crate::search::Prompt::new(
            self.ui.editor(),
            tab,
            revision,
            &self.searches,
            backward,
            &admission,
        ) {
            Err(crate::Error::Limit) => {
                self.notify_limit("Find refused: limit");
                return Ok(());
            }
            Ok(prompt) => prompt,
            Err(e) => {
                self.notify(format!("Find refused: {e}"));
                return Ok(());
            }
        };
        if let Err(e) = self.ui.dispatch(Event::CancelInput) {
            self.notify(format!("Find refused: {e}"));
            return Ok(());
        }
        self.search = Some(prompt);
        self.clipboard.incoming = None;
        self.number = None;
        self.command = None;
        self.replace = None;
        self.notice = None;
        self.frames.invalidate(true);
        Ok(())
    }

    fn find(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
        query: &str,
        backward: bool,
    ) {
        use td_ui::editor_search::Found;
        let span = self.files.as_ref().and_then(|f| f.span(tab));
        if span.is_some() {
            self.searches.cancel_wrap();
        }
        let result = self
            .searches
            .find(&mut self.ui, tab, revision, query, backward);
        if let (Some(span), Ok(Found::End)) = (span, &result) {
            self.searches.cancel_wrap();
            if let Ok(doc) = self.ui.editor().document(tab) {
                let range = doc.selection().range();
                let pos = if backward { range.start } else { range.end };
                let lines = doc
                    .text()
                    .get(..pos)
                    .unwrap_or_default()
                    .bytes()
                    .filter(|&b| b == b'\n')
                    .count();
                let Ok(offset) = td_ui::editor_text::encoded_len(pos, lines, doc.format()) else {
                    return;
                };
                let admission = td_alloc::Alloc::UNLIMITED;
                let Ok(query) = td_alloc::string_in(&admission, query) else {
                    self.notify_limit("Find refused: limit");
                    return;
                };
                self.large_request(
                    tab,
                    revision,
                    crate::large::Request::Find {
                        from: span.start + offset as u64,
                        query,
                        backward,
                    },
                );
                return;
            }
        }
        self.notify(match result {
            Ok(Found::Match) => "Match found.".into(),
            Ok(Found::Wrapped) => "Search wrapped; match found.".into(),
            Ok(Found::End) => format!(
                "Reached {}; repeat this search to wrap.",
                if backward { "start" } else { "end" }
            ),
            Ok(Found::Missing) => "No matches in this document.".into(),
            Err(e) => format!("Find refused: {e}"),
        });
    }

    fn search_chord(&mut self, chord: &str, repeated: bool) -> Result<()> {
        if repeated {
            return Ok(());
        }
        let Some(mut prompt) = self.search.take() else {
            return Ok(());
        };
        self.frames.invalidate(true);
        if matches!(chord, "Escape" | "C-g") {
            self.searches.cancel_wrap();
            self.notice = None;
            if let Err(e) = self.ui.dispatch(Event::CancelInput) {
                self.notify(format!("Find cancellation refused: {e}"));
            }
            return Ok(());
        }
        match prompt.input(self.ui.editor(), self.ui.keys().profile(), chord) {
            Ok(Some((tab, revision))) => self.find(tab, revision, prompt.text(), prompt.backward),
            Ok(None) => self.search = Some(prompt),
            Err(e) => self.notify(format!(
                "Find cancelled: document or selection changed ({e})."
            )),
        }
        Ok(())
    }

    /// Focus loss: the client retired the selection; a paste in flight
    /// is cancelled.
    fn clipboard_focus_lost(&mut self) {
        if self.clipboard.incoming.take().is_some() {
            self.notify("Paste cancelled: clipboard focus lost.");
        }
    }

    /// The client released the data device, with its seat or its
    /// manager: the transfers end, the text behind the source is dropped
    /// and the menu closes.
    fn release_clipboard(&mut self) {
        self.clipboard_focus_lost();
        if let Some(transfer) = self.clipboard.outgoing.take() {
            if let Err(e) = transfer.cancel() {
                self.notify(format!("Clipboard close: {e}"));
            }
        }
        self.clipboard.text = None;
        self.menu = None;
        self.frames.invalidate(true);
    }

    fn clipboard_request(
        &mut self,
        name: &str,
        tab: td_ui::editor_model::TabId,
        revision: u64,
    ) -> Result<()> {
        if !self.client.input().focused || self.pointer_modal() || !self.client.clipboard() {
            self.notify("Clipboard unavailable: focus the window and require data-device v3.");
            return Ok(());
        }
        if name == "paste" {
            return self.receive_paste(tab, revision, false);
        }
        let Some(serial) = self.activation_serial else {
            self.notify("Clipboard action requires a current physical key or pointer press.");
            return Ok(());
        };
        if self.clipboard.outgoing.is_some() {
            self.notify("Clipboard is being sent; retry the clipboard action after it completes.");
            return Ok(());
        }
        if matches!(name, "copy-path" | "copy-entry-path") {
            if self.ui.editor().active() != Some(tab)
                || self.ui.editor().revision_point(tab, revision).is_err()
            {
                self.notify("Copy path refused: document changed.");
                return Ok(());
            }
            let entry = if name == "copy-entry-path" {
                self.directory_entry_path(tab)
            } else {
                None
            };
            let path = if name == "copy-entry-path" {
                entry.as_deref()
            } else {
                self.files.as_ref().and_then(|files| files.path(tab))
            };
            let Some(path) = path else {
                self.notify(if name == "copy-entry-path" {
                    "Copy entry path unavailable: no directory entry selected."
                } else {
                    "Copy path unavailable: this tab has no file path."
                });
                return Ok(());
            };
            let Some(text) = path
                .to_str()
                .filter(|text| text.len() <= td_ui::editor_clipboard::MAX_BYTES)
            else {
                self.notify("Copy path refused: path is not bounded UTF-8 clipboard text.");
                return Ok(());
            };
            self.offer_clipboard(std::sync::Arc::from(text), serial)?;
            self.notify("Full file path offered to clipboard.");
            return Ok(());
        }
        if name == "cut"
            && self.ui.editor().revision_point(tab, revision).is_ok()
            && self
                .ui
                .editor()
                .document(tab)
                .is_ok_and(|doc| doc.viewing())
        {
            self.notify("Cut unavailable in this view.");
            return Ok(());
        }
        let snapshot =
            match td_ui::editor_clipboard::Snapshot::capture(self.ui.editor(), tab, revision) {
                Ok(Some(snapshot)) => snapshot,
                Ok(None) => {
                    self.notify(if name == "cut" {
                        "Nothing to cut."
                    } else {
                        "Nothing to copy."
                    });
                    return Ok(());
                }
                Err(e) => {
                    self.notify(format!(
                        "{} refused: {e}",
                        if name == "cut" { "Cut" } else { "Copy" }
                    ));
                    return Ok(());
                }
            };
        self.offer_clipboard(snapshot.text(), serial)?;
        if name == "cut" {
            match self.ui.dispatch(Event::Cut(snapshot)) {
                Ok(_) => self.notify("Cut offered to clipboard; Undo restores the text."),
                Err(e) => self.notify(format!("Copied, but Cut refused: {e}")),
            }
        } else {
            self.notify(if snapshot.whole_line() {
                "Line offered to clipboard."
            } else {
                "Selection offered to clipboard."
            });
        }
        Ok(())
    }

    /// Asks for the clipboard's text, for the document or, for a `prompt`,
    /// the path question over it. A refusal is a notice.
    fn receive_paste(
        &mut self,
        tab: td_ui::editor_model::TabId,
        revision: u64,
        prompt: bool,
    ) -> Result<()> {
        if self.clipboard.incoming.is_some() {
            self.notify("Paste already in progress; Escape cancels.");
            return Ok(());
        }
        if self.client.selection_mime().is_none() {
            self.notify("Clipboard has no supported UTF-8 text offer.");
            return Ok(());
        }
        let (transfer, peer) =
            match crate::transfer::Incoming::begin(self.ui.editor(), tab, revision, self.clock) {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::OutOfMemory => {
                    self.notify_limit("Paste refused: limit");
                    return Ok(());
                }
                Err(e) => {
                    self.notify(format!("Paste refused: {e}"));
                    return Ok(());
                }
            };
        self.client.receive(&peer)?;
        drop(peer);
        self.clipboard.incoming = Some(transfer);
        self.clipboard.incoming_prompt = prompt;
        self.clipboard.incoming_target = Some((
            tab,
            revision,
            self.ui.editor().document(tab).map_err(error)?.selection(),
        ));
        self.notify("Pasting UTF-8 text; Escape cancels.");
        Ok(())
    }

    /// A fresh source becomes the selection at `serial`; the text behind
    /// it is retained for the sends, and a paste in flight is dropped.
    fn offer_clipboard(&mut self, text: std::sync::Arc<str>, serial: u32) -> Result<()> {
        self.client.offer_selection(serial)?;
        self.clipboard.text = Some(text);
        self.clipboard.incoming = None;
        Ok(())
    }

    fn clipboard_tick(&mut self, now: u64, admit: bool) -> Result<()> {
        self.cancel_stale_paste();
        let incoming = if self
            .clipboard
            .incoming
            .as_ref()
            .is_some_and(|transfer| admit || transfer.expired(now))
        {
            self.clipboard.incoming.take()
        } else {
            None
        };
        if let Some(mut transfer) = incoming {
            match transfer.step(self.ui.editor(), now) {
                Ok(false) => self.clipboard.incoming = Some(transfer),
                Ok(true) if self.clipboard.incoming_prompt => {
                    self.prompt_pasted(transfer.finish().map_err(error));
                }
                Ok(true) => {
                    self.menu = None;
                    match transfer
                        .finish()
                        .map_err(error)
                        .and_then(|paste| self.ui.dispatch(Event::Paste(paste)).map_err(error))
                    {
                        Ok(Outcome::Ignored) => {
                            self.notify("Clipboard text was empty; selection retained.")
                        }
                        Ok(_) => self.notify("Paste complete."),
                        Err(e) => self.notify(format!("Paste refused: {e}")),
                    }
                }
                Err(e) => self.notify(format!("Paste cancelled: {e}")),
            }
        }
        let outgoing = if self
            .clipboard
            .outgoing
            .as_ref()
            .is_some_and(|transfer| admit || transfer.expired(now))
        {
            self.clipboard.outgoing.take()
        } else {
            None
        };
        if let Some(mut transfer) = outgoing {
            match transfer.step(now) {
                Ok(false) => self.clipboard.outgoing = Some(transfer),
                Ok(true) => {}
                Err(e) => self.notify(format!("Clipboard send failed: {e}")),
            }
        }
        Ok(())
    }

    fn cancel_stale_paste(&mut self) {
        // The question a paste is for is still the one asked, or none is.
        let misplaced = if self.clipboard.incoming_prompt {
            !self.prompt.as_ref().is_some_and(|prompt| prompt.pasting)
        } else {
            self.pointer_modal()
        };
        if self.clipboard.incoming.is_some()
            && (misplaced
                || !self.client.input().focused
                || !self
                    .clipboard
                    .incoming_target
                    .is_some_and(|(tab, revision, selection)| {
                        self.ui.editor().active() == Some(tab)
                            && self.ui.editor().document(tab).is_ok_and(|doc| {
                                doc.revision() == revision && doc.selection() == selection
                            })
                    }))
        {
            self.clipboard.incoming = None;
            self.notify("Paste cancelled: focus, document or selection changed.");
        }
        if self.clipboard.incoming.is_none() {
            self.clipboard.incoming_target = None;
        }
    }
}

/// A completed path the entry does not take.
const UNTYPED: &str = "a name with control characters; open it from its directory";

fn paint_prompt(
    raster: &mut Raster<'_, '_>,
    geometry: Geometry,
    text: &str,
    selected: std::ops::Range<usize>,
) {
    let prompt = geometry.prompt();
    let rows =
        prompt.height as usize / (td_ui::editor_layout::CELL_HEIGHT * geometry.scale().value());
    if let Some(block) = td_ui::chrome::Block::new(geometry.surface(), prompt.y, rows) {
        block.emit_selected(text, selected, geometry.bounds(), &mut |draw| {
            raster.draw(draw)
        });
    }
}

/// Run the scratch fixture using the normal Wayland environment.
pub fn preview() -> io::Result<()> {
    preview_with_profile(Profile::Windows)
}

pub fn preview_with_profile(profile: Profile) -> io::Result<()> {
    let work = || -> Result<()> {
        let endpoint = endpoint(
            std::env::var_os("WAYLAND_SOCKET"),
            std::env::var_os("WAYLAND_DISPLAY"),
            std::env::var_os("XDG_RUNTIME_DIR"),
        )?;
        let stream = connect(endpoint)?;
        let mut window = Window::new(stream, std::env::temp_dir())?;
        window.typeface = td_ui::pinned_face::load_or_note(
            "td-editor",
            std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
        );
        (window.theme, window.theme_notice) = td_ui::theme_file::Kept::host("td-editor");
        window.ui.dispatch(Event::Profile(profile)).map_err(error)?;
        run(&mut window)
    };
    work().map_err(io::Error::other)
}

fn prepare_files(
    profile: Profile,
    paths: Vec<PathBuf>,
    dictionary: Option<PathBuf>,
    remote: Option<crate::remote::Remote>,
) -> Result<(
    Controller,
    crate::session::Session,
    crate::spelling::WindowState,
)> {
    if paths.len() > 64 {
        return Err("at most 64 input paths".into());
    }
    let mut files = match remote {
        Some(remote) => crate::session::Session::start_remote(remote)?,
        None => crate::session::Session::start()?,
    };
    let mut ui = Controller::default();
    for path in paths {
        files.initial_open(&mut ui, path)?;
    }
    if let Some(path) = dictionary {
        files.initial_dictionary(&mut ui, path)?;
    }
    if ui.editor().active().is_none() {
        ui.dispatch(Event::New).map_err(error)?;
    }
    ui.dispatch(Event::Profile(profile)).map_err(error)?;
    ui.dispatch(Event::Focus(false)).map_err(error)?;
    let mut spelling = crate::spelling::WindowState::default();
    if let Some(dictionary) = files.take_dictionary() {
        spelling.install(dictionary);
    }
    Ok((ui, files, spelling))
}

/// Literal startup inputs; control grants read access to every open document.
pub struct FileWindowOptions {
    pub profile: Profile,
    pub paths: Vec<PathBuf>,
    pub dictionary: Option<PathBuf>,
    pub control: Option<PathBuf>,
    /// The machine this window's files are on, when not this one. `paths`
    /// are its paths; `dictionary` is still this machine's.
    pub remote: Option<crate::remote::Remote>,
}

/// Foreground file window; caller integration does not imply mail submission.
pub fn file_window(options: FileWindowOptions) -> io::Result<()> {
    let FileWindowOptions {
        profile,
        paths,
        dictionary,
        control,
        remote,
    } = options;
    let work = || -> Result<()> {
        let socket = control
            .map(|path| td_ui::control_socket::Socket::bind(&path))
            .transpose()
            .map_err(error)?;
        let (ui, files, spelling) = prepare_files(profile, paths, dictionary, remote)?;
        let endpoint = endpoint(
            std::env::var_os("WAYLAND_SOCKET"),
            std::env::var_os("WAYLAND_DISPLAY"),
            std::env::var_os("XDG_RUNTIME_DIR"),
        )?;
        let mut window = Window::new(connect(endpoint)?, std::env::temp_dir())?;
        window.typeface = td_ui::pinned_face::load_or_note(
            "td-editor",
            std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
        );
        (window.theme, window.theme_notice) = td_ui::theme_file::Kept::host("td-editor");
        window.ui = ui;
        window.labels.clear();
        let dictionary_notice = spelling.dictionary_entries().map_or_else(
            || "No dictionary selected. ".into(),
            |count| format!("Dictionary loaded: {count} entries. "),
        );
        window.spelling = spelling;
        window.files = Some(files);
        window.control = socket
            .map(crate::control::Worker::start)
            .transpose()
            .map_err(error)?;
        window.notify(format!("{dictionary_notice}UTF-8 clipboard needs data-device v3. F7 checks spelling; Format > Dictionary selects a local word list. Experimental software rendering; no crash recovery."));
        let result = run(&mut window);
        match window.finish_control(result) {
            Err(detail) if window.files.as_ref().is_some_and(|files| files.busy()) => Err(format!(
                "{detail}; file operation was pending and may have published. Verify the destination; unsaved edits are not recovered."
            )),
            result => result,
        }
    };
    work().map_err(io::Error::other)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    fn control_jobs_fields(value: &crate::control_jobs::Jobs) -> crate::Result<String> {
        let mut out = String::new();
        value.write_fields(&mut crate::control::Reply::new(&mut out))?;
        Ok(out)
    }
    fn frames_fields(value: &crate::control_frame::Frames) -> crate::Result<String> {
        let mut out = String::new();
        value.write_fields(&mut crate::control::Reply::new(&mut out))?;
        Ok(out)
    }
    trait SelectMenuRow {
        fn select(&mut self, index: usize);
    }
    impl SelectMenuRow for crate::menu::Menu {
        fn select(&mut self, index: usize) {
            let row = self.row(index).unwrap();
            self.event(
                Some(self.stamp()),
                td_ui::menus::Event::Move { x: row.x, y: row.y },
            )
            .unwrap();
        }
    }
    impl super::Window {
        fn control_dialog_fields(&self) -> String {
            let mut out = String::new();
            self.write_control_dialog(&mut crate::control::Reply::new(&mut out))
                .unwrap();
            out
        }

        fn activate_menu(&mut self, index: usize) -> Result<()> {
            let Some(row) = self.menu.as_ref().and_then(|menu| menu.row(index)) else {
                return Ok(());
            };
            self.menu_event(td_ui::menus::Event::Press { x: row.x, y: row.y })
        }
    }
    use super::*;
    type Kind = td_ui::client::Kind<Object>;
    use crate::wire::{self, Builder, Cursor};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::FileExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    use td_ui::client::{
        COMPOSITOR, DISPLAY, INITIAL_DEADLINE, REGISTRY, SHM, SURFACE, SYNC, TOPLEVEL, WM,
        XDG_SURFACE,
    };
    use td_ui::data::Board;
    use td_ui::editor_layout::CELL_WIDTH;
    use td_ui::wayland::{backing_file, Connection, Endpoint};

    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

    fn message(object: u32, opcode: u16, words: &[u32]) -> Message {
        let mut b = Builder::new();
        for w in words {
            b.u32(*w);
        }
        wire::take(&mut b.message(object, opcode).unwrap())
            .unwrap()
            .unwrap()
    }

    fn global(id: u32, name: &str, version: u32) -> Message {
        let mut b = Builder::new();
        b.u32(id);
        b.string(name).unwrap();
        b.u32(version);
        wire::take(&mut b.message(REGISTRY, 0).unwrap())
            .unwrap()
            .unwrap()
    }

    fn fixture() -> (Window, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        let mut window = Window::new(a, shm()).unwrap();
        for event in [
            global(30, "wl_compositor", 6),
            global(20, "wl_shm", 1),
            global(90, "xdg_wm_base", 5),
            global(70, "ignored_optional", 42),
        ] {
            window.event(event).unwrap();
        }
        window.event(message(SYNC, 0, &[123])).unwrap();
        window.event(message(DISPLAY, 1, &[SYNC])).unwrap();
        window.event(message(SHM, 0, &[1])).unwrap();
        (window, b)
    }

    fn configure(w: &mut Window, width: u32, height: u32) {
        w.event(message(TOPLEVEL, 0, &[width, height, 0])).unwrap();
        w.event(message(XDG_SURFACE, 0, &[77])).unwrap();
    }

    fn drain(peer: &UnixStream) -> (Vec<Message>, Vec<File>) {
        td_ui::wayland::peer::drain(peer).unwrap()
    }

    fn done(w: &mut Window) {
        let id = w.client.frame_callback().unwrap();
        w.event(message(id, 0, &[0])).unwrap();
        w.event(message(DISPLAY, 1, &[id])).unwrap();
    }

    fn seat_fixture() -> (Window, UnixStream, u32) {
        let (a, b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        let mut w = Window::new(a, shm()).unwrap();
        for event in [
            global(1, "wl_compositor", 4),
            global(2, "wl_shm", 1),
            global(3, "xdg_wm_base", 1),
            global(4, "wl_seat", 10),
        ] {
            w.event(event).unwrap();
        }
        w.event(message(SYNC, 0, &[0])).unwrap();
        let seat = w.client.seat().unwrap();
        let (binds, _) = drain(&b);
        let binding = binds
            .iter()
            .find(|m| {
                m.object == REGISTRY && {
                    let mut c = Cursor::new(&m.payload);
                    c.u32().unwrap() == 4
                }
            })
            .unwrap();
        let mut c = Cursor::new(&binding.payload);
        assert_eq!(c.u32().unwrap(), 4);
        assert_eq!(c.string().unwrap(), "wl_seat");
        assert_eq!(c.u32().unwrap(), 7);
        assert_eq!(c.u32().unwrap(), seat);
        assert!(w.client.keyboard().is_none());
        w.event(message(seat, 0, &[3])).unwrap();
        let device = w.client.keyboard().unwrap();
        assert_eq!(
            drain(&b).0,
            [
                message(seat, 0, &[w.client.pointer().unwrap()]),
                message(seat, 1, &[device])
            ]
        );
        (w, b, device)
    }

    /// Pool and keymap files live on tmpfs: creating or releasing one on
    /// a loaded disk filesystem can stall a turn for seconds, past the
    /// control socket's five-second conversation deadline.
    fn shm() -> PathBuf {
        let path = PathBuf::from("/dev/shm");
        assert!(path.is_dir(), "the tests need a tmpfs /dev/shm");
        path
    }

    fn map_file() -> File {
        let source = include_str!("../../td-ui/tests/fixtures/us.xkb");
        let file = backing_file(&shm(), source.len() + 1).unwrap();
        file.write_all_at(source.as_bytes(), 0).unwrap();
        file
    }

    fn pointer_move(w: &mut Window, x: i64, y: i64) {
        let pointer = w.client.pointer().unwrap();
        w.event(message(
            pointer,
            2,
            &[0, (x * 256) as u32, (y * 256) as u32],
        ))
        .unwrap();
    }
    fn pointer_button(w: &mut Window, pressed: bool) {
        let pointer = w.client.pointer().unwrap();
        w.event(message(pointer, 3, &[1, 0, 0x110, u32::from(pressed)]))
            .unwrap();
    }
    fn pointer_enter(w: &mut Window) {
        let pointer = w.client.pointer().unwrap();
        w.event(message(pointer, 0, &[19, SURFACE, 0, 0])).unwrap();
    }

    /// A Control-press over a link opens it through the opener and is no
    /// press of the controller's: caret, selection and generation stay,
    /// the release and a drag after it change nothing, and the next plain
    /// press on the same spot is a first click. Control off a link, and a
    /// press without Control on it, are plain presses.
    #[test]
    fn control_press_follows_a_link_and_is_otherwise_a_plain_press() {
        let (mut w, _peer, keyboard, _device) = clipboard_fixture();
        // A browser that cannot start: the test opens nothing.
        let browser = "/nonexistent/td-editor-browser";
        w.browser = Some(browser.to_string());
        w.ui = Controller::default();
        w.ui.dispatch(Event::Load(b"see https://e.example/x now\n"))
            .unwrap();
        let tab = w.ui.editor().active().unwrap();
        let area = w.ui.geometry().document();
        let s = w.ui.geometry().scale().value() as i64;
        let glyph = |column: i64| (area.x + (column * 8 + 3) * s, area.y + 8 * s);
        let caret = |w: &Window| w.ui.editor().document(tab).unwrap().selection();
        pointer_enter(&mut w);
        // A plain click inside the link, then Control on the same spot.
        let (x, y) = glyph(15);
        pointer_move(&mut w, x, y);
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        let placed = caret(&w);
        assert_eq!(placed.caret, 15);
        w.event(message(keyboard, 4, &[3, 4, 0, 0, 0])).unwrap();
        w.notice = None;
        let generation = w.ui.generation();
        pointer_button(&mut w, true);
        let notice = w.notice.clone().unwrap_or_default();
        assert!(
            notice.starts_with(&format!("Link not opened: {browser}: ")),
            "{notice}"
        );
        assert!(!w.pointer.held);
        pointer_move(&mut w, glyph(14).0, y);
        pointer_button(&mut w, false);
        assert_eq!(caret(&w), placed);
        assert_eq!(w.ui.generation(), generation);
        // Control off the link is a plain press.
        w.notice = None;
        let (x, y) = glyph(1);
        pointer_move(&mut w, x, y);
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        assert_eq!(caret(&w).caret, 1);
        assert!(w.notice.is_none());
        // Without Control a press on the link is the controller's, and a
        // first click: the followed press between left no pair.
        w.event(message(keyboard, 4, &[4, 0, 0, 0, 0])).unwrap();
        w.ui.dispatch(Event::Tick(1000)).unwrap();
        let (x, y) = glyph(15);
        pointer_move(&mut w, x, y);
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        w.event(message(keyboard, 4, &[5, 4, 0, 0, 0])).unwrap();
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        w.event(message(keyboard, 4, &[6, 0, 0, 0, 0])).unwrap();
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        assert_eq!(
            caret(&w),
            td_ui::editor_model::Selection {
                anchor: 15,
                caret: 15
            },
            "a first click, not a word"
        );
    }

    /// The link a Control-press would follow is underlined while Control
    /// is held over it, and not once Control, the pointer or the focus
    /// goes, or a menu or a prompt takes the press. A change of the
    /// underline is the window's input change, as other native ones are;
    /// motion over the same link is none.
    #[test]
    fn control_held_over_a_link_underlines_it_where_a_press_would_follow() {
        let (mut w, _peer, keyboard, _device) = clipboard_fixture();
        w.ui = Controller::default();
        // A link on every line: a prompt that moves the text down still
        // leaves one under the point.
        w.ui.dispatch(Event::Load(
            "see https://e.example/x now\n".repeat(12).as_bytes(),
        ))
        .unwrap();
        let area = w.ui.geometry().document();
        let s = w.ui.geometry().scale().value() as i64;
        let glyph = |column: i64| (area.x + (column * 8 + 3) * s, area.y + 8 * s);
        let link = Some(4..23);
        pointer_enter(&mut w);
        let (x, y) = glyph(15);
        pointer_move(&mut w, x, y);
        assert_eq!(w.ui.hovered_link(), None, "Control is not held");
        let generation = w.ui.generation();
        let input = w.frames.input_generation().unwrap();
        w.event(message(keyboard, 4, &[3, 4, 0, 0, 0])).unwrap();
        assert_eq!(w.ui.hovered_link(), link);
        assert!(w.frames.is_dirty());
        let input = {
            let after = w.frames.input_generation().unwrap();
            assert!(after > input, "the underline moved the input generation");
            after
        };
        pointer_move(&mut w, glyph(16).0, y);
        assert_eq!(w.frames.input_generation().unwrap(), input, "the same link");
        pointer_move(&mut w, glyph(1).0, y);
        assert_eq!(w.ui.hovered_link(), None);
        pointer_move(&mut w, glyph(10).0, y);
        assert_eq!(w.ui.hovered_link(), link);
        // A menu takes the press, so nothing is underlined under it.
        w.open_menu(crate::menu::Group::Edit).unwrap();
        pointer_move(&mut w, glyph(11).0, y);
        assert_eq!(w.ui.hovered_link(), None);
        w.menu = None;
        pointer_move(&mut w, glyph(12).0, y);
        assert_eq!(w.ui.hovered_link(), link);
        // Underlining is not an edit of the controller's.
        assert_eq!(w.ui.generation(), generation);
        // A prompt opened by a key takes the press; the draw that follows
        // finds it without another Wayland event, and its end restores.
        let low = Some(10 * 28 + 4..10 * 28 + 23);
        pointer_move(&mut w, x, area.y + (10 * 16 + 8) * s);
        assert_eq!(w.ui.hovered_link(), low);
        w.chord("C-f", false).unwrap();
        assert!(w.search.is_some());
        w.draw().unwrap();
        assert_eq!(w.ui.hovered_link(), None);
        w.chord("Escape", false).unwrap();
        assert!(w.search.is_none());
        w.draw().unwrap();
        assert_eq!(w.ui.hovered_link(), low);
        pointer_move(&mut w, x, y);
        // Control let go, the pointer leaving and focus lost each end it.
        w.event(message(keyboard, 4, &[4, 0, 0, 0, 0])).unwrap();
        assert_eq!(w.ui.hovered_link(), None);
        w.event(message(keyboard, 4, &[5, 4, 0, 0, 0])).unwrap();
        assert_eq!(w.ui.hovered_link(), link);
        let pointer = w.client.pointer().unwrap();
        w.event(message(pointer, 1, &[20, SURFACE])).unwrap();
        assert_eq!(w.ui.hovered_link(), None);
        pointer_enter(&mut w);
        pointer_move(&mut w, x, y);
        assert_eq!(w.ui.hovered_link(), link);
        w.event(message(keyboard, 2, &[6, SURFACE])).unwrap();
        assert_eq!(w.ui.hovered_link(), None);
    }

    #[test]
    fn pointer_selects_scalars_drags_and_leaves_without_keyboard_focus() {
        let (mut w, _peer, _) = seat_fixture();
        w.ui = Controller::default();
        w.ui.dispatch(Event::Load("abé中z\nnext".as_bytes()))
            .unwrap();
        w.ui.dispatch(Event::Focus(false)).unwrap();
        let tab = w.ui.editor().active().unwrap();
        let area = w.ui.geometry().document();
        pointer_enter(&mut w);
        let pointer = w.client.pointer().unwrap();
        // Exact midpoint chooses the preceding boundary; one 24.8 unit past
        // it chooses the following boundary without waiting for keyboard focus.
        w.event(message(
            pointer,
            2,
            &[0, ((area.x + 4) * 256) as u32, (area.y * 256) as u32],
        ))
        .unwrap();
        pointer_button(&mut w, true);
        assert_eq!(w.ui.editor().document(tab).unwrap().selection().caret, 0);
        pointer_button(&mut w, false);
        w.ui.dispatch(Event::Tick(501)).unwrap();
        w.event(message(
            pointer,
            2,
            &[0, ((area.x + 4) * 256 + 1) as u32, (area.y * 256) as u32],
        ))
        .unwrap();
        pointer_button(&mut w, true);
        assert_eq!(w.ui.editor().document(tab).unwrap().selection().anchor, 1);
        pointer_move(&mut w, area.x + 24, area.y);
        assert_eq!(
            w.ui.editor().document(tab).unwrap().selection(),
            td_ui::editor_model::Selection {
                anchor: 1,
                caret: 4
            }
        );
        // Implicit grabs can report signed out-of-surface motion without leave.
        w.event(message(pointer, 2, &[0, i32::MIN as u32, i32::MIN as u32]))
            .unwrap();
        assert_eq!(
            w.ui.editor().document(tab).unwrap().selection(),
            td_ui::editor_model::Selection {
                anchor: 1,
                caret: 0
            }
        );
        w.event(message(pointer, 2, &[0, i32::MAX as u32, i32::MAX as u32]))
            .unwrap();
        assert_eq!(
            w.ui.editor().document(tab).unwrap().selection().caret,
            w.ui.editor().document(tab).unwrap().text().len()
        );
        w.event(message(pointer, 1, &[20, SURFACE])).unwrap();
        let selection = w.ui.editor().document(tab).unwrap().selection();
        pointer_move(&mut w, area.x, area.y + 16);
        pointer_button(&mut w, false);
        assert_eq!(w.ui.editor().document(tab).unwrap().selection(), selection);
        assert!(!w.ui.focused());
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "abé中z\nnext");
    }

    #[test]
    fn fractional_pointer_word_selection_uses_the_containing_cell() {
        let (mut w, _peer, _) = seat_fixture();
        w.ui = Controller::default();
        w.ui.dispatch(Event::Resize {
            width: 801,
            height: 576,
            scale: 1,
        })
        .unwrap();
        let columns = w.ui.geometry().grid().0;
        let text = format!("{}a", " ".repeat(columns.saturating_sub(1)));
        w.ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        let tab = w.ui.editor().active().unwrap();
        let area = w.ui.geometry().document();
        pointer_enter(&mut w);
        let pointer = w.client.pointer().unwrap();
        let x = ((area.x + (columns * CELL_WIDTH) as i64) * 256 - 1) as u32;
        let y = (area.y * 256) as u32;
        w.event(message(pointer, 2, &[0, x, y])).unwrap();
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        pointer_button(&mut w, true);
        assert_eq!(
            w.ui.editor().document(tab).unwrap().selection(),
            td_ui::editor_model::Selection {
                anchor: text.len().saturating_sub(1),
                caret: text.len()
            }
        );
    }

    #[test]
    fn pointer_wheel_is_framed_and_does_not_retarget_across_tabs() {
        let (mut w, _peer, _) = seat_fixture();
        w.ui = Controller::default();
        let text = "abcdefghijklmnopqrstuvwxyz\n".repeat(100);
        w.ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        let first = w.ui.editor().active().unwrap();
        w.ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        let second = w.ui.editor().active().unwrap();
        w.ui.dispatch(Event::Resize {
            width: 280,
            height: 160,
            scale: 1,
        })
        .unwrap();
        pointer_enter(&mut w);
        let pointer = w.client.pointer().unwrap();
        w.event(message(pointer, 8, &[0, 1])).unwrap();
        w.event(message(pointer, 4, &[0, 0, 10000])).unwrap();
        assert_eq!(w.ui.tab_view(second).unwrap().viewport.origin().row, 0);
        w.event(message(pointer, 5, &[])).unwrap();
        assert_eq!(w.ui.tab_view(second).unwrap().viewport.origin().row, 3);
        w.event(message(pointer, 4, &[0, 0, 15 * 256])).unwrap();
        w.event(message(pointer, 5, &[])).unwrap();
        w.ui.dispatch(Event::SelectTab(first)).unwrap();
        w.event(message(pointer, 4, &[0, 0, 256])).unwrap();
        w.event(message(pointer, 5, &[])).unwrap();
        assert_eq!(w.ui.tab_view(first).unwrap().viewport.origin().row, 0);
        w.event(message(pointer, 4, &[0, 0, 16 * 256])).unwrap();
        w.ui.dispatch(Event::SelectTab(second)).unwrap();
        w.event(message(pointer, 5, &[])).unwrap();
        assert_eq!(w.ui.tab_view(second).unwrap().viewport.origin().row, 3);
        assert_eq!(w.ui.tab_view(first).unwrap().viewport.origin().row, 0);
    }

    #[test]
    fn pointer_shift_selection_and_capability_replacement_are_independent_of_keyboard() {
        let (mut w, peer, device) = seat_fixture();
        send_map(&mut w, &peer, device, &map_file());
        focus(&mut w, device);
        w.ui = Controller::default();
        w.ui.dispatch(Event::Load(b"abcdef")).unwrap();
        let tab = w.ui.editor().active().unwrap();
        let area = w.ui.geometry().document();
        pointer_enter(&mut w);
        pointer_move(&mut w, area.x + 8, area.y);
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        w.event(message(device, 4, &[22, 1, 0, 0, 0])).unwrap();
        pointer_move(&mut w, area.x + 32, area.y);
        pointer_button(&mut w, true);
        assert_eq!(
            w.ui.editor().document(tab).unwrap().selection(),
            td_ui::editor_model::Selection {
                anchor: 1,
                caret: 4
            }
        );
        let old = w.client.pointer().unwrap();
        let seat = w.client.seat().unwrap();
        w.event(message(seat, 0, &[2])).unwrap();
        assert!(w.client.pointer().is_none());
        assert!(w.ui.focused());
        assert!(w.client.input().focused && w.client.input().synchronized);
        let selection = w.ui.editor().document(tab).unwrap().selection();
        w.event(message(old, 2, &[0, 0, 0])).unwrap();
        assert_eq!(w.ui.editor().document(tab).unwrap().selection(), selection);
        assert!(w.event(message(old, 3, &[0, 0, 0x110, 2])).is_err());
        w.event(message(seat, 0, &[3])).unwrap();
        assert_ne!(w.client.pointer(), Some(old));
        w.event(message(DISPLAY, 1, &[old])).unwrap();
        assert_eq!(w.client.kind(old).unwrap(), Kind::Free);
        assert!(drain(&peer).0.iter().any(|m| *m == message(old, 1, &[])));
        pointer_enter(&mut w);
        w.client.input_mut().synchronized = false;
        pointer_move(&mut w, area.x + 16, area.y);
        pointer_button(&mut w, true);
        assert_eq!(
            w.ui.editor().document(tab).unwrap().selection(),
            td_ui::editor_model::Selection {
                anchor: 2,
                caret: 2
            }
        );
    }

    #[test]
    fn pointer_tab_close_is_revision_bound_and_modal_clicks_never_confirm() {
        let (mut w, _peer) = file_dialog_fixture();
        w.ui.dispatch(Event::New).unwrap();
        let active = w.ui.editor().active().unwrap();
        w.ui.dispatch(Event::Edit {
            tab: active,
            revision: 0,
            command: td_ui::editor_model::Command::Insert("keep".into()),
        })
        .unwrap();
        pointer_enter(&mut w);
        let close = w.ui.geometry().tab_close(1, 1, 2).unwrap();
        pointer_move(&mut w, close.x, close.y);
        pointer_button(&mut w, true);
        assert!(w.closing.is_some());
        let before = format!("{:?}", w.ui.editor());
        for _ in 0..2 {
            pointer_button(&mut w, false);
            pointer_button(&mut w, true);
        }
        let area = w.ui.geometry().document();
        pointer_move(&mut w, area.x, area.y);
        pointer_button(&mut w, false);
        pointer_button(&mut w, true);
        assert_eq!(format!("{:?}", w.ui.editor()), before);
        assert!(!w.client.closed());
        w.chord("Escape", false).unwrap();
        pointer_move(&mut w, 799, 599);
        assert_eq!(format!("{:?}", w.ui.editor()), before);
    }

    #[test]
    fn opening_a_dialog_cancels_controller_drag_before_another_pointer_event() {
        let (mut w, _peer) = file_dialog_fixture();
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        pointer_move(&mut w, area.x, area.y);
        pointer_button(&mut w, true);
        w.close();
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        assert_eq!(
            w.ui.dispatch(Event::Pointer {
                tab,
                revision,
                phase: td_ui::editor::PointerPhase::Move,
                x: 799,
                cell_x: 799,
                y: 599,
                extend: false,
            })
            .unwrap(),
            Outcome::Ignored
        );
    }

    #[test]
    fn pointer_clicks_switch_tabs_and_close_an_inactive_dirty_tab_without_selecting_it() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, _peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            let first = w.ui.editor().active().unwrap();
            w.chord("x", false).unwrap();
            w.ui.dispatch(Event::New).unwrap();
            let second = w.ui.editor().active().unwrap();
            pointer_enter(&mut w);
            let rect = w.ui.geometry().tab(0, 1, 2).unwrap();
            pointer_move(&mut w, rect.x, rect.y);
            pointer_button(&mut w, true);
            pointer_button(&mut w, false);
            assert_eq!(w.ui.editor().active(), Some(first));
            let rect = w.ui.geometry().tab(1, 0, 2).unwrap();
            pointer_move(&mut w, rect.x, rect.y);
            pointer_button(&mut w, true);
            pointer_button(&mut w, false);
            assert_eq!(w.ui.editor().active(), Some(second));
            let rect = w.ui.geometry().tab_close(0, 1, 2).unwrap();
            pointer_move(&mut w, rect.x, rect.y);
            pointer_button(&mut w, true);
            assert_eq!(w.ui.editor().active(), Some(second));
            assert_eq!(
                w.closing.as_ref().unwrap().next(w.ui.editor()).unwrap(),
                Some(Target {
                    tab: first,
                    revision: 1
                })
            );
            w.chord("C-d", false).unwrap();
            assert_eq!(w.ui.editor().active(), Some(second));
            assert!(w.ui.editor().document(first).is_err());
            assert!(!w.client.closed());
        }
    }

    fn send_map(w: &mut Window, peer: &UnixStream, device: u32, file: &File) {
        let mut sender = Connection::new(peer.try_clone().unwrap()).unwrap();
        let mut body = Builder::new();
        body.u32(1);
        body.u32(file.metadata().unwrap().len() as u32);
        sender.send(device, 0, body, Some(file)).unwrap();
        w.client.connection().read_more().unwrap();
        while let Some(event) = w.client.connection().take().unwrap() {
            w.event(event).unwrap();
        }
    }

    fn focus(w: &mut Window, device: u32) {
        w.event(message(device, 1, &[1, SURFACE, 0])).unwrap();
        w.event(message(device, 4, &[2, 0, 0, 0, 0])).unwrap();
        w.event(message(device, 5, &[25, 600])).unwrap();
    }

    fn key(w: &mut Window, device: u32, code: u32) {
        w.event(message(device, 3, &[1, u32::MAX, code, 1]))
            .unwrap();
        w.event(message(device, 3, &[2, 0, code, 0])).unwrap();
    }

    fn text_event(object: u32, opcode: u16, text: &str) -> Message {
        let mut body = Builder::new();
        body.string(text).unwrap();
        wire::take(&mut body.message(object, opcode).unwrap())
            .unwrap()
            .unwrap()
    }

    fn find_fixture(profile: Profile) -> (Window, UnixStream, u32) {
        let (mut w, peer, keyboard) = seat_fixture();
        w.ui = Controller::default();
        w.labels.clear();
        w.ui.dispatch(Event::Load(b"one two one")).unwrap();
        w.ui.dispatch(Event::Profile(profile)).unwrap();
        send_map(&mut w, &peer, keyboard, &map_file());
        focus(&mut w, keyboard);
        w.notice = None;
        (w, peer, keyboard)
    }

    /// F12 is the toolkit's theme chord: the window moves its theme and
    /// paints the whole frame again, the editor never hearing it; a
    /// modified F12 is the editor's, as any other chord.
    #[test]
    fn f12_moves_the_window_theme_and_reaches_no_editor_key() {
        let (mut w, _peer, keyboard) = find_fixture(Profile::Windows);
        let before = w.ui.editor().document(1).unwrap().selection().range();
        let input = w.frames.input_generation().unwrap();
        key(&mut w, keyboard, 88);
        assert_eq!(w.theme.theme(), &td_ui::theme::HARBOR);
        // The whole frame is asked for again, as any input asks it.
        assert!(w.frames.input_generation().unwrap() > input);
        assert!(w.search.is_none() && w.notice.is_none());
        assert_eq!(
            w.ui.editor().document(1).unwrap().selection().range(),
            before
        );
        w.event(message(keyboard, 4, &[0, 1, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 88);
        assert_eq!(w.theme.theme(), &td_ui::theme::HARBOR, "S-F12 is no theme");
        w.event(message(keyboard, 4, &[0, 0, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 88);
        assert_eq!(w.theme.theme(), &td_ui::theme::MOSS);
    }

    /// F1 opens the key list over the frame, the menu under it included;
    /// while it is open the keyboard's keys and the wheel are the list's,
    /// the editor and its menu hearing nothing, F12 still the window's; a
    /// press, and Escape, close the list alone. Each step asks for the
    /// frame again.
    #[test]
    fn f1_shows_the_key_list_and_keeps_every_key_from_the_editor() {
        let (mut w, _peer, keyboard) = find_fixture(Profile::Windows);
        let doc = |w: &Window| {
            let doc = w.ui.editor().document(1).unwrap();
            (doc.text().to_string(), doc.selection().range(), doc.dirty())
        };
        let before = doc(&w);
        key(&mut w, keyboard, 68); // F10
        assert!(w.menu.is_some());
        let mut input = w.frames.input_generation().unwrap();
        let mut asked = |w: &Window| {
            let now = w.frames.input_generation().unwrap();
            let advanced = now > input;
            input = now;
            advanced
        };
        key(&mut w, keyboard, 59); // F1
        assert!(w.key_list.is_open() && w.menu.is_some());
        assert!(asked(&w));
        let first = w.key_list.lines().first().map(|line| line.text.clone());
        assert_eq!(first.as_deref(), Some("File"));
        assert!(w
            .key_list
            .lines()
            .iter()
            .any(|line| line.text.contains("Ctrl+S")));
        // `x` would type and Escape would close the menu; F10 would too.
        key(&mut w, keyboard, 45);
        w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 30); // Ctrl+A
        w.event(message(keyboard, 4, &[0, 0, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 68);
        assert!(w.key_list.is_open() && w.menu.is_some());
        assert_eq!(doc(&w), before);
        assert_eq!(w.key_list.help().first(), 0);
        key(&mut w, keyboard, 36); // j
        assert_eq!(w.key_list.help().first(), 1);
        assert!(asked(&w));
        // A press closes the list and reaches neither the menu nor the
        // document, nor does its release.
        pointer_enter(&mut w);
        pointer_move(&mut w, 400, 300);
        pointer_button(&mut w, true);
        assert!(!w.key_list.is_open() && w.key_list.lines().is_empty());
        assert!(w.menu.is_some(), "the menu under the list stays");
        assert!(asked(&w));
        pointer_button(&mut w, false);
        assert!(w.menu.is_some());
        assert!(!w.pointer.held);
        assert_eq!(doc(&w), before);
        // The wheel scrolls the list open again.
        key(&mut w, keyboard, 59); // F1
        assert!(w.key_list.is_open());
        asked(&w);
        let pointer = w.client.pointer().unwrap();
        w.event(message(pointer, 4, &[0, 0, 10000])).unwrap();
        w.event(message(pointer, 5, &[])).unwrap();
        assert!(w.key_list.help().first() > 1);
        assert!(asked(&w));
        key(&mut w, keyboard, 88); // F12
        assert_eq!(w.theme.theme(), &td_ui::theme::HARBOR);
        assert!(w.key_list.is_open());
        assert!(asked(&w));
        key(&mut w, keyboard, 1); // Escape
        assert!(!w.key_list.is_open() && w.key_list.lines().is_empty());
        assert!(w.menu.is_some(), "the menu under the list stays");
        assert!(asked(&w));
        key(&mut w, keyboard, 1);
        assert!(w.menu.is_none());
        key(&mut w, keyboard, 45);
        assert_ne!(doc(&w), before, "the editor hears keys again");
    }

    /// A held key the open key list moves it on each repeat, the editor
    /// hearing none; a key the list only keeps arms no repeat; and a
    /// repeat that no longer moves the list, held at its end, stops.
    #[test]
    fn the_open_key_list_takes_repeats_and_stops_one_held_at_its_end() {
        let (mut w, _peer, keyboard) = find_fixture(Profile::Windows);
        let doc = |w: &Window| {
            let doc = w.ui.editor().document(1).unwrap();
            (doc.text().to_string(), doc.selection().range(), doc.dirty())
        };
        let before = doc(&w);
        let hold = |w: &mut Window, code: u32| {
            w.event(message(keyboard, 3, &[3, 0, code, 1])).unwrap();
        };
        let release = |w: &mut Window, code: u32| {
            w.event(message(keyboard, 3, &[4, 0, code, 0])).unwrap();
        };
        key(&mut w, keyboard, 59); // F1
        assert!(w.key_list.is_open());
        assert_eq!(w.key_list.help().first(), 0);
        hold(&mut w, 36); // j
        assert_eq!(w.key_list.help().first(), 1);
        // The fixture's repeat is 25 a second after 600 ms.
        let start = w.clock;
        w.tick(start + 599, true).unwrap();
        assert_eq!(w.key_list.help().first(), 1);
        w.tick(start + 600, true).unwrap();
        assert_eq!(w.key_list.help().first(), 2);
        w.tick(start + 640, true).unwrap();
        assert_eq!(w.key_list.help().first(), 3);
        assert_eq!(doc(&w), before);
        release(&mut w, 36);
        hold(&mut w, 45); // x, a key the list keeps
        assert!(w.client.repeat(w.clock + 10_000).unwrap().is_none());
        w.tick(w.clock + 10_000, true).unwrap();
        assert_eq!(w.key_list.help().first(), 3);
        assert_eq!(doc(&w), before);
        release(&mut w, 45);
        hold(&mut w, 107); // End
        let last = w.key_list.help().first();
        assert!(last > 3);
        let start = w.clock;
        w.tick(start + 600, true).unwrap();
        assert_eq!(w.key_list.help().first(), last);
        assert!(w.client.repeat(start + 10_000).unwrap().is_none());
        release(&mut w, 107);
        // `j` held at the bottom stops the same way.
        hold(&mut w, 36);
        let start = w.clock;
        w.tick(start + 600, true).unwrap();
        assert_eq!(w.key_list.help().first(), last);
        assert!(w.client.repeat(start + 10_000).unwrap().is_none());
        release(&mut w, 36);
        assert!(w.key_list.is_open());
        assert_eq!(doc(&w), before);
    }

    /// Space chooses a menu's selected item as Return does, the keymap
    /// spelling it `" "`; with no menu open it types a space.
    #[test]
    fn space_chooses_in_a_menu_and_types_in_the_document() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, _peer, keyboard) = find_fixture(profile);
            key(&mut w, keyboard, 57); // space
            assert_eq!(
                w.ui.editor().document(1).unwrap().text(),
                " one two one",
                "{profile:?}"
            );
            assert_eq!(w.ui.editor().tabs().count(), 1);
            key(&mut w, keyboard, 68); // F10
            assert_eq!(
                w.menu.as_ref().map(|menu| menu.header_group().unwrap()),
                Some(crate::menu::Group::File)
            );
            key(&mut w, keyboard, 57); // space chooses File > New
            assert!(w.menu.is_none(), "{profile:?}");
            assert_eq!(w.ui.editor().tabs().count(), 2, "{profile:?}");
            assert_eq!(w.ui.editor().document(1).unwrap().text(), " one two one");
        }
    }

    /// Help > Keys opens the key list, chosen with the pointer or from
    /// F10 with the keyboard, in both profiles; a press closes it again
    /// and neither it nor its release reaches the document or a menu.
    #[test]
    fn help_keys_opens_the_list_by_pointer_and_by_keyboard() {
        use crate::menu::Group;
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, _peer, keyboard) = find_fixture(profile);
            let doc = |w: &Window| {
                let doc = w.ui.editor().document(1).unwrap();
                (doc.text().to_string(), doc.selection().range(), doc.dirty())
            };
            let before = doc(&w);
            pointer_enter(&mut w);
            menu_click(&mut w, Group::Help, 2);
            assert!(!w.pointer.held && w.activation_serial.is_none());
            assert!(w.key_list.is_open(), "{profile:?}");
            assert!(w.menu.is_none() && w.notice.is_none());
            pointer_button(&mut w, true);
            assert!(!w.key_list.is_open(), "{profile:?}");
            pointer_button(&mut w, false);
            assert!(w.menu.is_none() && !w.pointer.held);
            assert_eq!(doc(&w), before);
            key(&mut w, keyboard, 68); // F10
            for _ in 0..3 {
                key(&mut w, keyboard, 106); // Right
            }
            key(&mut w, keyboard, 108); // Down
            key(&mut w, keyboard, 108);
            let menu = w.menu.as_ref().unwrap();
            assert_eq!(menu.header_group().unwrap(), Group::Help);
            assert_eq!(menu.selected().unwrap(), 2);
            key(&mut w, keyboard, 28); // Return
            assert!(w.key_list.is_open() && w.menu.is_none(), "{profile:?}");
            key(&mut w, keyboard, 1); // Escape
            assert!(!w.key_list.is_open());
            assert_eq!(doc(&w), before);
        }
    }

    /// A reading key held under the click that closes the list stops
    /// repeating with it, the editor hearing none of it; a press closes
    /// the list over a prompt too, the prompt staying.
    #[test]
    fn a_press_closes_the_key_list_over_a_prompt_and_stops_its_repeat() {
        let (mut w, _peer, keyboard) = find_fixture(Profile::Windows);
        pointer_enter(&mut w);
        key(&mut w, keyboard, 59); // F1
        w.event(message(keyboard, 3, &[3, 0, 36, 1])).unwrap(); // hold j
        assert_eq!(w.key_list.help().first(), 1);
        pointer_button(&mut w, true);
        assert!(!w.key_list.is_open());
        pointer_button(&mut w, false);
        // The fixture's repeat is 25 a second after 600 ms.
        let start = w.clock;
        w.tick(start + 600, true).unwrap();
        w.tick(start + 640, true).unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "one two one");
        w.event(message(keyboard, 3, &[4, 0, 36, 0])).unwrap();
        key(&mut w, keyboard, 64); // F6, Go To Line
        assert!(w.number.is_some());
        key(&mut w, keyboard, 59); // F1
        assert!(w.key_list.is_open());
        pointer_button(&mut w, true);
        assert!(!w.key_list.is_open());
        pointer_button(&mut w, false);
        assert!(w.number.is_some(), "the prompt under the list stays");
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "one two one");
    }

    /// The control socket's keys and pointer reach Help > Keys only to
    /// be refused: the list opens from the physical keyboard or pointer
    /// alone, and the socket's F1 opens nothing either.
    #[test]
    fn the_control_socket_cannot_open_the_key_list() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        decoded_key(&mut w, "F1");
        assert!(!w.key_list.is_open());
        for chord in ["F10", "Right", "Right", "Right", "Down", "Down"] {
            decoded_key(&mut w, chord);
        }
        assert_eq!(w.menu.as_ref().unwrap().selected().unwrap(), 2);
        decoded_key(&mut w, "Return");
        assert!(!w.key_list.is_open() && w.menu.is_none());
        assert!(w.notice.as_deref().unwrap().contains("press F1"));
        w.notice = None;
        pointer_enter(&mut w);
        let header =
            w.ui.geometry()
                .menu(crate::menu::Group::Help.index())
                .unwrap();
        remote_pointer(&mut w, "press", header.x + 4, header.y + 4, false);
        let row = w.menu.as_ref().unwrap().row(2).unwrap();
        remote_pointer(&mut w, "press", row.x + 4, row.y + 4, false);
        assert!(!w.key_list.is_open() && w.menu.is_none());
        assert!(w.notice.as_deref().unwrap().contains("press F1"));
    }

    /// The list is painted last over the frame, its title bar in the
    /// selection's colour, laid out again on a configure, and closing it
    /// paints the editor's frame as it was.
    #[test]
    fn the_key_list_paints_over_the_frame_and_closing_restores_it() {
        let (mut w, peer, keyboard) = find_fixture(Profile::Windows);
        configure(&mut w, 800, 600);
        w.event(message(SHM, 0, &[1])).unwrap();
        w.draw().unwrap();
        let original = w.client.pixels().to_vec();
        done(&mut w);
        drain(&peer);
        key(&mut w, keyboard, 59);
        w.draw().unwrap();
        let surface = w.ui.geometry().surface();
        let title = td_ui::keys::Panel::new(surface).unwrap().title;
        let at = |w: &Window, x: i64, y: i64| {
            let offset = (y as usize * surface.width + x as usize) * 4;
            let bytes = w.client.pixels().get(offset..offset + 4).unwrap();
            u32::from_le_bytes(bytes.try_into().unwrap()) & 0xff_ffff
        };
        let (x, y) = (title.x + i64::from(title.width) / 2, title.y + 1);
        assert_eq!(at(&w, x, y), td_ui::raster::SELECTED);
        assert_eq!(at(&w, 0, 300), {
            let offset = 300 * surface.width * 4;
            u32::from_le_bytes(original[offset..offset + 4].try_into().unwrap()) & 0xff_ffff
        });
        done(&mut w);
        drain(&peer);
        let lines = w.key_list.lines().len();
        configure(&mut w, 400, 600);
        assert!(w.key_list.lines().len() > lines, "narrower lines wrap");
        configure(&mut w, 800, 600);
        assert_eq!(w.key_list.lines().len(), lines);
        key(&mut w, keyboard, 1);
        w.draw().unwrap();
        assert!(w.client.pixels() == original);
    }

    /// The Emacs profile's list is in its own spelling.
    #[test]
    fn f1_lists_the_profile_in_force() {
        let (mut w, _peer, keyboard) = find_fixture(Profile::Emacs);
        key(&mut w, keyboard, 59);
        assert!(w
            .key_list
            .lines()
            .iter()
            .any(|line| line.text.contains("C-x C-s")));
        key(&mut w, keyboard, 59);
        assert!(!w.key_list.is_open());
    }

    /// A theme file that could not be read is said with the keymap's
    /// readiness, which replaces whatever was said before it, and only
    /// once.
    #[test]
    fn a_theme_notice_survives_the_keymaps_own_notices() {
        let (mut w, peer, keyboard) = seat_fixture();
        w.theme_notice = Some("theme: /c/td-editor/theme: names no theme".into());
        send_map(&mut w, &peer, keyboard, &map_file());
        focus(&mut w, keyboard);
        let notice = w.notice.clone().unwrap_or_default();
        assert!(notice.starts_with("Keymap ready."), "{notice}");
        assert!(notice.ends_with("names no theme"), "{notice}");
        assert!(w.theme_notice.is_none());
    }

    #[test]
    fn native_find_keys_submit_in_both_profiles_and_windows_f3_reports_end_before_wrap() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, _peer, keyboard) = find_fixture(profile);
            w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
            key(
                &mut w,
                keyboard,
                if profile == Profile::Windows { 33 } else { 31 },
            );
            assert!(w.search.is_some());
            w.event(message(keyboard, 4, &[0, 0, 0, 0, 0])).unwrap();
            for code in [24, 49, 18] {
                key(&mut w, keyboard, code);
            }
            assert_eq!(w.search.as_ref().unwrap().text(), "one");
            assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..0);
            key(&mut w, keyboard, 28);
            assert!(w.search.is_none());
            assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..3);
            if profile == Profile::Windows {
                key(&mut w, keyboard, 61);
                assert_eq!(
                    w.ui.editor().document(1).unwrap().selection().range(),
                    8..11
                );
                key(&mut w, keyboard, 61);
                assert!(w.notice.as_ref().unwrap().contains("Reached end"));
                assert_eq!(
                    w.ui.editor().document(1).unwrap().selection().range(),
                    8..11
                );
                key(&mut w, keyboard, 61);
                assert!(w.notice.as_ref().unwrap().contains("wrapped"));
                assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..3);
                w.event(message(keyboard, 4, &[0, 1, 0, 0, 0])).unwrap();
                key(&mut w, keyboard, 61); // Shift+F3
                assert!(w.notice.as_ref().unwrap().contains("Reached start"));
                key(&mut w, keyboard, 61);
                assert_eq!(
                    w.ui.editor().document(1).unwrap().selection().range(),
                    8..11
                );
            } else {
                w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
                key(&mut w, keyboard, 31);
                assert_eq!(w.search.as_ref().unwrap().text(), "one");
                key(&mut w, keyboard, 31); // explicit C-s submits, no live incremental edits
                assert_eq!(
                    w.ui.editor().document(1).unwrap().selection().range(),
                    8..11
                );
                key(&mut w, keyboard, 19);
                assert!(w.search.as_ref().unwrap().backward);
                key(&mut w, keyboard, 19);
                assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..3);
            }
            assert!(!w.ui.editor().document(1).unwrap().dirty());
            assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (0, 0));
            assert!(w.client.repeat(1000).unwrap().is_none());
        }
    }

    #[test]
    fn find_prompt_cancel_repeat_staleness_and_input_loss_do_not_edit_or_retarget() {
        let (mut w, _peer, keyboard) = find_fixture(Profile::Emacs);
        w.search_request("find", 1, 0).unwrap();
        w.chord("x", true).unwrap();
        assert!(w.search.as_ref().unwrap().text().is_empty());
        w.chord("Return", false).unwrap();
        assert!(w.search.is_some());
        w.chord("C-r", false).unwrap();
        assert!(w.search.as_ref().unwrap().backward);
        w.chord("λ", false).unwrap();
        w.chord("C-g", false).unwrap();
        assert!(w.search.is_none());
        assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..0);
        w.search_request("find", 1, 0).unwrap();
        w.chord("o", false).unwrap();
        w.event(message(keyboard, 2, &[0, SURFACE])).unwrap();
        assert!(w.entry_notice(&mut [0; 1024]).unwrap().contains("paused"));
        assert_eq!(w.search.as_ref().unwrap().text(), "o");
        focus(&mut w, keyboard);
        w.ui.dispatch(Event::New).unwrap();
        w.chord("Return", false).unwrap();
        assert!(w.notice.as_ref().unwrap().contains("Find cancelled"));
        assert_eq!(w.ui.editor().active(), Some(2));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "one two one");
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "");
    }

    #[test]
    fn find_menu_prompt_changes_only_overlay_pixels_and_restores_them_on_cancel() {
        let (mut w, peer, _) = find_fixture(Profile::Windows);
        configure(&mut w, 800, 600);
        w.event(message(SHM, 0, &[1])).unwrap();
        w.draw().unwrap();
        let original = w.client.pixels().to_vec();
        done(&mut w);
        drain(&peer);
        w.open_menu(crate::menu::Group::Edit).unwrap();
        let index = crate::menu::Group::Edit
            .items()
            .iter()
            .position(|item| *item == crate::menu::Item::Find)
            .unwrap();
        w.activate_menu(index).unwrap();
        assert!(w.search.is_some());
        w.draw().unwrap();
        assert!(w.client.pixels() != original);
        done(&mut w);
        drain(&peer);
        w.chord("Escape", false).unwrap();
        w.draw().unwrap();
        assert!(w.client.pixels() == original);
        assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (0, 0));
    }

    #[test]
    #[allow(clippy::unreachable)]
    fn native_find_wrap_is_invalidated_by_event_tick_focus_keymap_cancel_and_close() {
        for transition in [
            "event", "tick", "focus", "keymap", "seat", "cancel", "close",
        ] {
            let (mut w, peer, keyboard) = find_fixture(Profile::Windows);
            w.find(1, 0, "zzz", false);
            assert!(w.notice.as_ref().unwrap().contains("Reached end"));
            match transition {
                "event" => {
                    key(&mut w, keyboard, 106); // Right then Left through native event wrapper
                    key(&mut w, keyboard, 105);
                }
                "tick" => {
                    for (at, now) in [(1, 1), (0, 2)] {
                        w.ui.dispatch(Event::Edit {
                            tab: 1,
                            revision: 0,
                            command: td_ui::editor_model::Command::Select(
                                td_ui::editor_model::Selection {
                                    anchor: at,
                                    caret: at,
                                },
                            ),
                        })
                        .unwrap();
                        w.tick(now, false).unwrap();
                    }
                }
                "focus" => {
                    w.event(message(keyboard, 2, &[0, SURFACE])).unwrap();
                    focus(&mut w, keyboard);
                }
                "keymap" => send_map(&mut w, &peer, keyboard, &map_file()),
                "seat" => {
                    let seat = w.client.seat().unwrap();
                    w.event(message(seat, 0, &[1])).unwrap();
                }
                "cancel" => {
                    w.chord("Escape", false).unwrap();
                }
                "close" => w.close(),
                _ => unreachable!(),
            }
            assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..0);
            w.find(1, 0, "zzz", false);
            assert!(
                w.notice.as_ref().unwrap().contains("Reached end"),
                "{transition}"
            );
        }
    }

    #[test]
    fn native_find_prompt_blocks_pointer_and_repeats_and_cancels_on_close() {
        let (mut w, _peer, keyboard) = find_fixture(Profile::Windows);
        w.chord("C-f", true).unwrap();
        assert!(w.search.is_none());
        w.find(1, 0, "zzz", false);
        let notice = w.notice.clone();
        w.chord("F3", true).unwrap();
        assert_eq!(w.notice, notice);
        w.search_request("find", 1, 0).unwrap();
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        pointer_move(&mut w, area.x + 56, area.y);
        pointer_button(&mut w, true);
        pointer_move(&mut w, area.x + 72, area.y);
        pointer_button(&mut w, false);
        assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..0);
        assert!(w.search.is_some());
        key(&mut w, keyboard, 1); // Escape
        w.search_request("find", 1, 0).unwrap();
        w.close();
        assert!(w.search.is_none());
    }

    #[test]
    fn native_find_open_cancels_prefix_drag_repeat_and_pending_paste_and_rejects_multiline_seed() {
        let (mut w, _peer, keyboard) = find_fixture(Profile::Emacs);
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        pointer_move(&mut w, area.x, area.y);
        pointer_button(&mut w, true);
        assert!(w.pointer.held);
        w.ui.dispatch(Event::Key {
            tab: 1,
            revision: 0,
            chord: "C-x",
        })
        .unwrap();
        assert!(w.ui.keys().pending());
        w.client.input_mut().key(106, true).unwrap();
        w.client.arm(106, 0);
        let (incoming, _producer) =
            crate::transfer::Incoming::begin(w.ui.editor(), 1, 0, 0).unwrap();
        w.clipboard.incoming = Some(incoming);
        w.search_request("find", 1, 0).unwrap();
        assert!(!w.ui.keys().pending());
        assert!(!w.pointer.held);
        assert!(w.client.repeat(1000).unwrap().is_none());
        assert!(w.clipboard.incoming.is_none());
        w.chord("Escape", false).unwrap();
        w.ui.dispatch(Event::Load(b"one\ntwo")).unwrap();
        w.ui.dispatch(Event::Edit {
            tab: 2,
            revision: 0,
            command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection {
                anchor: 0,
                caret: 7,
            }),
        })
        .unwrap();
        w.search_request("find", 2, 0).unwrap();
        assert!(w.search.as_ref().unwrap().text().is_empty());
        w.event(message(keyboard, 2, &[0, SURFACE])).unwrap();
        assert!(w.search.is_some());
    }

    #[test]
    fn number_menu_uses_logical_lines_in_both_profiles_and_refuses_invalid_entry() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, _peer, keyboard) = find_fixture(profile);
            w.ui = Controller::default();
            w.ui.dispatch(Event::Load("é long first line\nsecond\n".as_bytes()))
                .unwrap();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            configure(&mut w, 800, 600);
            w.open_menu(crate::menu::Group::Edit).unwrap();
            let index = crate::menu::Group::Edit
                .items()
                .iter()
                .position(|item| *item == crate::menu::Item::GoToLine)
                .unwrap();
            w.activate_menu(index).unwrap();
            assert!(w.number.is_some());
            assert!(w.pointer_modal());
            w.chord("2", true).unwrap();
            key(&mut w, keyboard, 28);
            assert!(w
                .entry_notice(&mut [0; 1024])
                .unwrap()
                .contains("existing line"));
            assert_eq!(w.ui.editor().document(1).unwrap().selection().caret, 0);
            key(&mut w, keyboard, 4); // 3: final empty logical line
            key(&mut w, keyboard, 28);
            assert!(w.number.is_none());
            assert_eq!(w.notice.as_deref(), Some("Moved to logical line."));
            let doc = w.ui.editor().document(1).unwrap();
            assert_eq!(doc.selection().caret, doc.text().len());
            assert!(!doc.dirty());
            assert_eq!(doc.history_depth(), (0, 0));
            w.number_request(1, 0, crate::number::Kind::Line).unwrap();
            key(&mut w, keyboard, 5); // 4: nonexistent
            key(&mut w, keyboard, 28);
            assert!(w.number.is_some());
            assert!(w
                .entry_notice(&mut [0; 1024])
                .unwrap()
                .contains("existing line"));
            let selection = w.ui.editor().document(1).unwrap().selection();
            w.chord("C-g", false).unwrap();
            assert!(w.number.is_none());
            assert_eq!(w.ui.editor().document(1).unwrap().selection(), selection);
        }
    }

    #[test]
    fn number_focus_pause_stale_target_and_overlay_are_nonediting() {
        let (mut w, peer, keyboard) = find_fixture(Profile::Windows);
        configure(&mut w, 800, 600);
        w.event(message(SHM, 0, &[1])).unwrap();
        w.draw().unwrap();
        let baseline = w.client.pixels().to_vec();
        done(&mut w);
        drain(&peer);
        w.search_request("find", 1, 0).unwrap();
        w.number_request(1, 0, crate::number::Kind::Line).unwrap();
        assert!(w.search.is_none());
        w.draw().unwrap();
        assert!(w.client.pixels() != baseline);
        done(&mut w);
        drain(&peer);
        w.chord("Escape", false).unwrap();
        w.draw().unwrap();
        assert!(w.client.pixels() == baseline);
        done(&mut w);
        drain(&peer);
        w.number_request(1, 0, crate::number::Kind::Line).unwrap();
        w.chord("1", false).unwrap();
        w.event(message(keyboard, 2, &[0, SURFACE])).unwrap();
        assert!(w.entry_notice(&mut [0; 1024]).unwrap().contains("paused"));
        focus(&mut w, keyboard);
        w.ui.dispatch(Event::New).unwrap();
        w.chord("Return", false).unwrap();
        assert!(w.number.is_none());
        assert!(w.notice.as_ref().unwrap().contains("Go To Line cancelled"));
        assert_eq!(w.ui.editor().active(), Some(2));
        w.number_request(2, 0, crate::number::Kind::Line).unwrap();
        w.close();
        assert!(w.number.is_none());
        assert!(w.client.closed());
    }

    #[test]
    fn number_f6_works_below_menu_height_and_paused_invalid_feedback_is_visible() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer, keyboard) = find_fixture(profile);
            configure(&mut w, 320, 240);
            w.open_menu(crate::menu::Group::Edit).unwrap();
            assert!(w.menu.is_none());
            w.chord("F6", true).unwrap();
            assert!(w.number.is_none());
            key(&mut w, keyboard, 64); // F6 despite unavailable Edit panel
            assert!(w.number.is_some());
            key(&mut w, keyboard, 11); // zero
            key(&mut w, keyboard, 28);
            assert!(w
                .entry_notice(&mut [0; 1024])
                .unwrap()
                .contains("Invalid line number"));
            w.event(message(keyboard, 2, &[0, SURFACE])).unwrap();
            w.event(message(SHM, 0, &[1])).unwrap();
            w.draw().unwrap();
            let error_pixels = w.client.pixels().to_vec();
            done(&mut w);
            drain(&peer);
            let prompt = w.number.as_mut().unwrap();
            prompt.type_chord("Backspace");
            prompt.type_chord("0"); // same digits/focus, only invalid feedback removed
            w.frames.invalidate(true);
            w.draw().unwrap();
            assert!(w.client.pixels() != error_pixels);
            assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..0);
        }
    }

    /// A window whose registry offers a v9 data-device manager beside the
    /// seat: `(window, peer, keyboard, device)`, focused with the US map.
    fn clipboard_fixture() -> (Window, UnixStream, u32, u32) {
        let (a, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let mut w = Window::new(a, shm()).unwrap();
        for event in [
            global(1, "wl_compositor", 4),
            global(2, "wl_shm", 1),
            global(3, "xdg_wm_base", 1),
            global(4, "wl_seat", 10),
            global(8, "wl_data_device_manager", 9),
        ] {
            w.event(event).unwrap();
        }
        w.event(message(SYNC, 0, &[0])).unwrap();
        let seat = w.client.seat().unwrap();
        assert!(w.client.clipboard() && !w.client.is_required(8));
        let device = 12;
        assert!(drain(&peer).0.contains(&message(11, 1, &[device, seat])));
        w.event(message(seat, 0, &[3])).unwrap();
        let keyboard = w.client.keyboard().unwrap();
        drain(&peer);
        w.ui = Controller::default();
        w.ui.dispatch(Event::Load("é abc\n".as_bytes())).unwrap();
        w.ui.dispatch(Event::Profile(Profile::Windows)).unwrap();
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection {
                anchor: 2,
                caret: 0,
            }),
        })
        .unwrap();
        send_map(&mut w, &peer, keyboard, &map_file());
        focus(&mut w, keyboard);
        w.notice = None;
        (w, peer, keyboard, device)
    }

    fn selection_offer(w: &mut Window, device: u32, id: u32, mimes: &[&str]) {
        w.event(message(device, 0, &[id])).unwrap();
        for mime in mimes {
            w.event(text_event(id, 0, mime)).unwrap();
        }
        w.event(message(device, 5, &[id])).unwrap();
    }

    #[test]
    fn directory_state_fits_frame_with_sixty_four_maximum_length_paths() {
        let directory = DialogDirectory::new();
        let mut path = directory.0.clone();
        while path.as_os_str().as_encoded_bytes().len() < 4090 {
            let remaining = 4090 - path.as_os_str().as_encoded_bytes().len();
            let length = if remaining == 257 {
                254
            } else {
                (remaining - 1).min(255)
            };
            path.push("a".repeat(length));
            std::fs::create_dir(&path).unwrap();
        }
        std::fs::write(path.join("x"), b"x").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.ui = Controller::default();
        for _ in 0..64 {
            w.files
                .as_mut()
                .unwrap()
                .initial_open(&mut w.ui, path.clone())
                .unwrap();
        }
        let request = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let state = w.control_response(&request);
        assert!(state.len() < crate::control::MAX_FRAME, "{}", state.len());
        assert_eq!(state.matches("\tdirectory=").count(), 64);
        assert_eq!(state.matches("\tdirectory-entry=").count(), 1);
        assert!(state.contains(&format!(
            "directory-entry=64,{}",
            crate::control::hex(path.join("x").as_os_str().as_encoded_bytes())
        )));
    }

    #[test]
    fn directory_q_closes_only_the_directory_and_refuses_repeat_and_busy_work() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let directory = DialogDirectory::new();
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.chord("q", false).unwrap();
            let before = format!("{:?}", w.ui.editor().document(1).unwrap());
            assert!(w.ui.editor().document(1).unwrap().dirty());
            w.files.as_mut().unwrap().open(directory.0.clone()).unwrap();
            finish_file(&mut w);
            w.chord("q", true).unwrap();
            assert!(w.ui.editor().document(2).unwrap().directory());
            if profile == Profile::Emacs {
                w.chord("C-x", false).unwrap();
                assert!(w.ui.keys().pending());
                w.chord("q", false).unwrap();
                assert!(w.ui.editor().document(2).unwrap().directory());
                w.ui.dispatch(Event::CancelInput).unwrap();
            }
            w.files.as_mut().unwrap().open(directory.0.clone()).unwrap();
            w.chord("q", false).unwrap();
            assert!(w.ui.editor().document(2).is_ok());
            finish_file(&mut w);
            w.ui.dispatch(Event::SelectTab(2)).unwrap();
            w.chord("q", false).unwrap();
            assert!(w.ui.editor().document(2).is_err());
            assert!(w.files.as_ref().unwrap().directory(2).is_none());
            assert_eq!(format!("{:?}", w.ui.editor().document(1).unwrap()), before);
            assert!(w.ui.editor().document(3).unwrap().directory());
            assert!(!w.client.closed());
        }
    }

    #[test]
    fn directory_copy_path_menu_and_scaled_pointer_navigation() {
        for scale in 1..=4 {
            let directory = DialogDirectory::new();
            std::fs::create_dir(directory.path("child")).unwrap();
            std::fs::write(directory.path("child/note"), b"body").unwrap();
            let (mut w, peer, keyboard, device) = clipboard_fixture();
            w.ui = Controller::default();
            let mut files = crate::session::Session::start().unwrap();
            files.initial_open(&mut w.ui, directory.0.clone()).unwrap();
            w.files = Some(files);
            w.ui.dispatch(Event::Resize {
                width: 800 * scale,
                height: 600 * scale,
                scale: scale as u8,
            })
            .unwrap();
            w.open_menu(crate::menu::Group::File).unwrap();
            let menu = w.menu.as_mut().unwrap();
            assert!(menu.enabled(crate::menu::Item::CopyPath));
            assert!(!menu.enabled(crate::menu::Item::Save));
            menu.select(5);
            w.event(message(keyboard, 3, &[7788, 0, 28, 1])).unwrap();
            w.event(message(keyboard, 3, &[8899, 0, 28, 0])).unwrap();
            let source = w.client.source().unwrap();
            let text = w.clipboard.text.clone().unwrap();
            assert_eq!(text.as_ref(), directory.0.to_str().unwrap());
            assert!(drain(&peer)
                .0
                .contains(&message(device, 1, &[source, 7788])));
            let previous = w.client.source().unwrap();
            w.chord("w", false).unwrap(); // No current physical activation.
            assert_eq!(w.client.source().unwrap(), previous);
            w.event(message(keyboard, 3, &[9900, 0, 17, 1])).unwrap(); // w
            w.event(message(keyboard, 3, &[9901, 0, 17, 0])).unwrap();
            assert_eq!(
                w.clipboard.text.as_deref().unwrap(),
                directory.path("child").to_str().unwrap()
            );
            assert!(w.spelling_request(1, 0).is_err());
            assert!(!w.file_request("save-as", 1, 0));
            assert!(w.prompt.is_none());
            w.decoded_pointer_action(
                td_ui::editor::PointerPhase::Press,
                (40 * scale * 256) as i32,
                (56 * scale * 256) as i32,
                true,
            )
            .unwrap();
            finish_file(&mut w);
            assert_eq!(w.ui.editor().active(), Some(2));
            assert!(w.ui.editor().document(2).unwrap().text().ends_with(" note"));
            assert_eq!(
                w.files.as_ref().unwrap().path(1),
                Some(directory.0.as_path())
            );
            w.decoded_pointer_action(
                td_ui::editor::PointerPhase::Press,
                (40 * scale * 256) as i32,
                (56 * scale * 256) as i32,
                false,
            )
            .unwrap();
            finish_file(&mut w);
            assert_eq!(w.ui.editor().active(), Some(3));
            assert_eq!(w.ui.editor().document(3).unwrap().text(), "body");
            assert!(!w.ui.editor().document(3).unwrap().directory());
            assert_eq!(w.ui.editor().document(3).unwrap().revision(), 0);
            assert!(w.ui.editor().document(2).unwrap().directory());
        }
    }

    #[test]
    fn copy_file_path_uses_menu_press_serial_without_editing_and_follows_save_as() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let directory = DialogDirectory::new();
            let path = directory.path("a path é\nfile");
            let next = directory.path("renamed");
            std::fs::write(&path, b"keep").unwrap();
            let (mut w, peer, keyboard, device) = clipboard_fixture();
            w.ui = Controller::default();
            let mut files = crate::session::Session::start().unwrap();
            files.initial_open(&mut w.ui, path.clone()).unwrap();
            w.files = Some(files);
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            configure(&mut w, 800, 600);
            let index = crate::menu::Group::File
                .items()
                .iter()
                .position(|item| *item == crate::menu::Item::CopyPath)
                .unwrap();
            let before = format!("{:?}", w.ui.editor());
            for expected in [&path, &next] {
                w.open_menu(crate::menu::Group::File).unwrap();
                assert!(w
                    .menu
                    .as_ref()
                    .unwrap()
                    .enabled(crate::menu::Item::CopyPath));
                w.menu.as_mut().unwrap().select(index);
                w.event(message(keyboard, 3, &[7788, 0, 28, 1])).unwrap();
                w.event(message(keyboard, 3, &[8899, 0, 28, 0])).unwrap();
                assert!(w.activation_serial.is_none());
                let source = w.client.source().unwrap();
                let text = w.clipboard.text.clone().unwrap();
                assert_eq!(text.as_ref(), expected.to_str().unwrap());
                assert!(drain(&peer)
                    .0
                    .contains(&message(device, 1, &[source, 7788])));
                assert_eq!(format!("{:?}", w.ui.editor()), before);
                w.clipboard_request("copy-path", 1, 0).unwrap();
                assert!(w.notice.as_deref().unwrap().contains("physical"));
                assert!(drain(&peer).0.is_empty());
                if expected == &path {
                    w.files
                        .as_mut()
                        .unwrap()
                        .save(&w.ui, 1, 0, Some(next.clone()))
                        .unwrap();
                    finish_file(&mut w);
                    assert_eq!(w.files.as_ref().unwrap().path(1), Some(next.as_path()));
                }
            }
            assert_eq!(std::fs::read(&path).unwrap(), b"keep");
            assert_eq!(std::fs::read(&next).unwrap(), b"keep");
        }
    }

    #[test]
    fn copy_file_path_offers_intended_missing_path_without_creating_a_file() {
        let directory = DialogDirectory::new();
        let path = directory.path("not saved yet");
        let (mut w, peer, keyboard, _) = clipboard_fixture();
        w.ui = Controller::default();
        let mut files = crate::session::Session::start().unwrap();
        files.initial_open(&mut w.ui, path.clone()).unwrap();
        w.files = Some(files);
        configure(&mut w, 800, 600);
        let before = format!("{:?}", w.ui.editor());
        w.open_menu(crate::menu::Group::File).unwrap();
        w.menu.as_mut().unwrap().select(
            crate::menu::Group::File
                .items()
                .iter()
                .position(|item| *item == crate::menu::Item::CopyPath)
                .unwrap(),
        );
        key(&mut w, keyboard, 28);
        assert_eq!(w.clipboard.text.as_deref().unwrap(), path.to_str().unwrap());
        assert!(w.activation_serial.is_none());
        assert_eq!(format!("{:?}", w.ui.editor()), before);
        assert!(!path.exists());
        drain(&peer);
    }

    #[test]
    fn copy_file_path_refuses_untitled_non_utf8_and_stale_target_without_replacing_source() {
        use std::os::unix::ffi::OsStringExt;
        let directory = DialogDirectory::new();
        let path = directory
            .0
            .join(std::ffi::OsString::from_vec(b"bad-\xff".to_vec()));
        std::fs::write(&path, b"keep").unwrap();
        let (mut w, peer, keyboard, _) = clipboard_fixture();
        w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 46);
        let old = (w.client.source(), w.clipboard.text.clone());
        drain(&peer);
        w.activation_serial = Some(999);
        w.clipboard_request("copy-path", 1, 0).unwrap();
        assert!(w.notice.as_deref().unwrap().contains("no file path"));
        w.ui = Controller::default();
        let mut files = crate::session::Session::start().unwrap();
        files.initial_open(&mut w.ui, path).unwrap();
        w.files = Some(files);
        w.clipboard_request("copy-path", 1, 0).unwrap();
        assert!(w.notice.as_deref().unwrap().contains("UTF-8"));
        w.clipboard_request("copy-path", 1, 1).unwrap();
        assert!(w.notice.as_deref().unwrap().contains("document changed"));
        assert_eq!((w.client.source(), w.clipboard.text.clone()), old);
        assert!(drain(&peer).0.is_empty());
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "keep");
        assert!(!w.ui.editor().document(1).unwrap().dirty());
        w.activation_serial = None;
        w.event(message(keyboard, 4, &[0, 0, 0, 0, 0])).unwrap();
        configure(&mut w, 800, 600);
        w.open_menu(crate::menu::Group::File).unwrap();
        w.menu.as_mut().unwrap().select(
            crate::menu::Group::File
                .items()
                .iter()
                .position(|item| *item == crate::menu::Item::CopyPath)
                .unwrap(),
        );
        drain(&peer);
        key(&mut w, keyboard, 28);
        assert!(w.notice.as_deref().unwrap().contains("UTF-8"));
        assert!(w.activation_serial.is_none());
        assert_eq!((w.client.source(), w.clipboard.text.clone()), old);
        w.clipboard_request("copy-path", 1, 0).unwrap();
        assert!(w.notice.as_deref().unwrap().contains("physical"));
        assert!(drain(&peer).0.is_empty());
    }

    fn source_send(w: &mut Window, peer: &UnixStream, source: u32, mime: &str, file: &File) {
        let mut sender = Connection::new(peer.try_clone().unwrap()).unwrap();
        let mut body = Builder::new();
        body.string(mime).unwrap();
        sender.send(source, 1, body, Some(file)).unwrap();
        w.client.connection().read_more().unwrap();
        let event = w.client.connection().take().unwrap().unwrap();
        assert!(w.client.needs_descriptor(&event).unwrap());
        w.event(event).unwrap();
    }

    #[test]
    fn clipboard_copy_and_cut_use_actual_keyboard_serial_in_both_profiles() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer, keyboard, device) = clipboard_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.event(message(
                keyboard,
                4,
                &[0, if profile == Profile::Windows { 4 } else { 8 }, 0, 0, 0],
            ))
            .unwrap();
            let code = if profile == Profile::Windows { 46 } else { 17 };
            w.event(message(keyboard, 3, &[1234, 0, code, 1])).unwrap();
            w.event(message(keyboard, 3, &[999, 0, code, 0])).unwrap();
            let source = w.client.source().unwrap();
            assert_eq!(w.clipboard.text.as_deref().unwrap(), "é");
            let (requests, _) = drain(&peer);
            assert!(requests.contains(&message(device, 1, &[source, 1234])));
            assert!(w.activation_serial.is_none());
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
            w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
            key(
                &mut w,
                keyboard,
                if profile == Profile::Windows { 45 } else { 17 },
            );
            assert_eq!(w.ui.editor().document(1).unwrap().text(), " abc\n");
            assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (1, 0));
            assert_eq!(
                w.client.kind(source).unwrap(),
                Kind::RetiredDataSource(Board::Clipboard)
            );
            assert!(w.client.repeat(1000).unwrap().is_none());
            w.ui.dispatch(Event::Edit {
                tab: 1,
                revision: 1,
                command: td_ui::editor_model::Command::Undo,
            })
            .unwrap();
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
        }
    }

    #[test]
    fn clipboard_unselected_ctrl_x_cuts_the_whole_line() {
        let (mut w, peer, keyboard, device) = clipboard_fixture();
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection::default()),
        })
        .unwrap();
        w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 45);
        let source = w.client.source().unwrap();
        assert_eq!(w.clipboard.text.as_deref(), Some("é abc\n"));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "");
        assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (1, 0));
        assert!(drain(&peer).0.contains(&message(device, 1, &[source, 1])));
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 1,
            command: td_ui::editor_model::Command::Undo,
        })
        .unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
        assert_eq!(w.ui.editor().document(1).unwrap().selection().caret, 0);
    }

    #[test]
    fn clipboard_copy_requires_serial_and_optional_global_and_pointer_menu_uses_press() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        w.clipboard_request("cut", 1, 0).unwrap();
        assert!(w.client.source().is_none());
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
        pointer_enter(&mut w);
        w.open_menu(crate::menu::Group::Edit).unwrap();
        let menu = w.menu.as_ref().unwrap();
        assert!(menu.enabled(crate::menu::Item::Copy));
        let panel = menu.panel(w.ui.geometry()).unwrap();
        pointer_move(&mut w, panel.x + 5, panel.y + 3 * 24 + 5);
        let pointer = w.client.pointer().unwrap();
        w.event(message(pointer, 3, &[777, 0, 0x110, 1])).unwrap();
        let source = w.client.source().unwrap();
        assert!(drain(&peer).0.contains(&message(device, 1, &[source, 777])));
        w.event(message(REGISTRY, 1, &[8])).unwrap();
        assert!(!w.client.clipboard());
        assert!(!w.client.closed());
        w.open_menu(crate::menu::Group::Edit).unwrap();
        assert!(!w.menu.as_ref().unwrap().enabled(crate::menu::Item::Copy));
    }

    #[test]
    fn clipboard_received_socket_is_nonblocking_bounded_and_serves_immutable_bytes() {
        let (mut w, peer, keyboard, _device) = clipboard_fixture();
        w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 46);
        let source = w.client.source().unwrap();
        drain(&peer);
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: td_ui::editor_model::Command::Insert("changed".into()),
        })
        .unwrap();
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let writer = File::from(OwnedFd::from(writer));
        source_send(&mut w, &peer, source, UTF8, &writer);
        drop(writer);
        assert!(w.clipboard.outgoing.is_some());
        w.tick(1, true).unwrap();
        assert!(w.clipboard.outgoing.is_none());
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "é");
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "changed abc\n");
    }

    #[test]
    fn ordinary_notices_and_completed_paste_never_cover_document_pixels() {
        let finish_frame = |w: &mut Window, peer: &UnixStream| {
            done(w);
            let buffers: Vec<_> = w
                .client
                .buffers()
                .iter()
                .filter(|b| b.busy())
                .map(|b| b.id())
                .collect();
            for id in buffers {
                w.event(message(id, 0, &[])).unwrap();
            }
            drain(peer);
        };
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer, keyboard, device) = clipboard_fixture();
            w.labels.clear();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            configure(&mut w, 800, 600);
            w.event(message(SHM, 0, &[1])).unwrap();
            w.draw().unwrap();
            let original = w.client.pixels().to_vec();
            finish_frame(&mut w, &peer);
            w.notify("Keymap ready.");
            w.draw().unwrap();
            let status_start = 800 * (600 - 24) * 4;
            assert!(
                w.client.pixels()[..status_start] == original[..status_start],
                "notice covered document"
            );
            assert!(
                w.client.pixels()[status_start..] != original[status_start..],
                "notice absent from status"
            );
            finish_frame(&mut w, &peer);

            // Do not dismiss the notice before a real clipboard transfer.
            selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
            w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
            key(
                &mut w,
                keyboard,
                if profile == Profile::Windows { 47 } else { 21 },
            );
            let (_, mut files) = drain(&peer);
            let mut writer = files.pop().unwrap();
            writer.write_all(b"pasted").unwrap();
            drop(writer);
            w.tick(1, true).unwrap();
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "pasted abc\n");
            assert_eq!(w.notice.as_deref(), Some("Paste complete."));
            w.draw().unwrap();
            let pasted = w.client.pixels().to_vec();
            finish_frame(&mut w, &peer);
            w.chord("Escape", false).unwrap();
            w.draw().unwrap();
            assert!(w.notice.is_none());
            assert!(
                w.client.pixels()[..status_start] == pasted[..status_start],
                "paste notice covered document"
            );
            assert!(
                w.client.pixels()[status_start..] != pasted[status_start..],
                "status was not restored"
            );
        }
    }

    #[test]
    fn clipboard_paste_prefers_utf8_waits_for_eof_and_is_one_undo_transaction() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        selection_offer(&mut w, device, 0xff00_0010, &[PLAIN, UTF8]);
        w.clipboard_request("paste", 1, 0).unwrap();
        let (requests, mut files) = drain(&peer);
        assert_eq!(requests, [text_event(0xff00_0010, 1, UTF8)]);
        let mut writer = files.pop().unwrap();
        assert!(files.is_empty());
        writer.write_all(&[0xe4, 0xb8]).unwrap();
        w.tick(1, true).unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
        writer.write_all(&[0xad, b'\r', b'\n']).unwrap();
        drop(writer);
        w.tick(2, true).unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "中\n abc\n");
        assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (1, 0));
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 1,
            command: td_ui::editor_model::Command::Undo,
        })
        .unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
    }

    #[test]
    fn clipboard_paste_cancels_on_focus_escape_edit_selection_and_deadline() {
        for action in 0..5 {
            let (mut w, peer, keyboard, device) = clipboard_fixture();
            selection_offer(&mut w, device, 0xff00_0010, &[PLAIN]);
            w.clipboard_request("paste", 1, 0).unwrap();
            let (_, mut files) = drain(&peer);
            let mut writer = files.pop().unwrap();
            writer.write_all(b"do not admit").unwrap();
            match action {
                0 => w.event(message(keyboard, 2, &[0, SURFACE])).unwrap(),
                1 => {
                    w.chord("Escape", false).unwrap();
                }
                2 => {
                    key(&mut w, keyboard, 30);
                }
                3 => {
                    key(&mut w, keyboard, 106); // Right collapses selection.
                    w.ui.dispatch(Event::Edit {
                        tab: 1,
                        revision: 0,
                        command: td_ui::editor_model::Command::Select(
                            td_ui::editor_model::Selection {
                                anchor: 2,
                                caret: 0,
                            },
                        ),
                    })
                    .unwrap();
                }
                _ => w.tick(5000, true).unwrap(),
            }
            drop(writer);
            w.tick(if action == 4 { 5001 } else { 1 }, true).unwrap();
            assert!(w.clipboard.incoming.is_none());
            assert!(!w
                .ui
                .editor()
                .document(1)
                .unwrap()
                .text()
                .contains("do not admit"));
        }
    }

    #[test]
    fn clipboard_selection_before_keyboard_enter_is_retained_but_cannot_paste_unfocused() {
        let (mut w, peer, keyboard, device) = clipboard_fixture();
        w.event(message(keyboard, 2, &[0, SURFACE])).unwrap();
        selection_offer(&mut w, device, 0xff00_0010, &["text/plain;charset=UTF-8"]);
        w.clipboard_request("paste", 1, 0).unwrap();
        assert!(w.clipboard.incoming.is_none());
        assert!(drain(&peer).0.is_empty());
        assert_eq!(w.client.selection(), Some(0xff00_0010));
        assert!(w.client.selection_mime().is_some());
        focus(&mut w, keyboard);
        w.clipboard_request("paste", 1, 0).unwrap();
        let (requests, files) = drain(&peer);
        assert_eq!(
            requests,
            [text_event(0xff00_0010, 1, "text/plain;charset=UTF-8")]
        );
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn clipboard_busy_unsupported_and_retired_sends_close_their_own_rights() {
        let (mut w, peer, keyboard, _device) = clipboard_fixture();
        w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 46);
        let source = w.client.source().unwrap();
        drain(&peer);
        let (mut first_reader, first_writer) = UnixStream::pair().unwrap();
        first_reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let first_writer = File::from(OwnedFd::from(first_writer));
        source_send(&mut w, &peer, source, PLAIN, &first_writer);
        drop(first_writer);
        assert!(w.clipboard.outgoing.is_some());
        // Busy Copy does not replace the retained source snapshot.
        key(&mut w, keyboard, 46);
        assert_eq!(w.client.source().unwrap(), source);
        assert!(drain(&peer).0.is_empty());
        for (index, mime) in [UTF8, "image/png", PLAIN].into_iter().enumerate() {
            if index == 2 {
                w.event(message(source, 2, &[])).unwrap();
            }
            let (mut reader, writer) = UnixStream::pair().unwrap();
            reader
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let writer = File::from(OwnedFd::from(writer));
            source_send(&mut w, &peer, source, mime, &writer);
            drop(writer);
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
            assert_eq!(w.client.descriptors(), 0);
        }
        assert!(w.client.source().is_none());
        w.tick(1, true).unwrap();
        let mut text = String::new();
        first_reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "é");
        w.event(message(DISPLAY, 1, &[source])).unwrap();
    }

    #[test]
    fn clipboard_deadlines_expire_even_while_protocol_queue_defers_admission() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        w.clipboard_request("paste", 1, 0).unwrap();
        let (_, mut files) = drain(&peer);
        let mut writer = files.pop().unwrap();
        writer.write_all(b"complete but deferred").unwrap();
        drop(writer);
        w.tick(4999, false).unwrap();
        assert!(w.clipboard.incoming.is_some());
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
        w.tick(5000, false).unwrap();
        assert!(w.clipboard.incoming.is_none());
        w.event(message(WM, 0, &[77])).unwrap();
        assert!(drain(&peer).0.contains(&message(WM, 3, &[77])));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
    }

    #[test]
    fn clipboard_line_copy_replaces_source_and_oversized_copy_preserves_it() {
        let (mut w, peer, keyboard, _) = clipboard_fixture();
        w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 46);
        let source = w.client.source().unwrap();
        drain(&peer);
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection::default()),
        })
        .unwrap();
        key(&mut w, keyboard, 46);
        assert!(w.notice.as_ref().unwrap().contains("Line offered"));
        let line_source = w.client.source().unwrap();
        assert_ne!(line_source, source);
        assert_eq!(w.clipboard.text.as_deref(), Some("é abc\n"));
        drain(&peer);
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection {
                anchor: "é abc\n".len(),
                caret: "é abc\n".len(),
            }),
        })
        .unwrap();
        key(&mut w, keyboard, 46);
        assert!(w.notice.as_ref().unwrap().contains("Nothing to copy"));
        assert_eq!(w.client.source(), Some(line_source));
        key(&mut w, keyboard, 45);
        assert!(w.notice.as_ref().unwrap().contains("Nothing to cut"));
        assert_eq!(w.client.source(), Some(line_source));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
        assert!(drain(&peer).0.is_empty());
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection::default()),
        })
        .unwrap();
        w.ui.dispatch(Event::ReadOnly {
            tab: 1,
            enabled: true,
        })
        .unwrap();
        key(&mut w, keyboard, 45);
        assert!(w.notice.as_ref().unwrap().contains("Cut unavailable"));
        assert_eq!(w.client.source(), Some(line_source));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
        assert!(drain(&peer).0.is_empty());
        let large = vec![b'x'; td_ui::editor_clipboard::MAX_BYTES + 1];
        w.ui.dispatch(Event::Load(&large)).unwrap();
        w.ui.dispatch(Event::Edit {
            tab: 2,
            revision: 0,
            command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection {
                anchor: 0,
                caret: large.len(),
            }),
        })
        .unwrap();
        key(&mut w, keyboard, 46);
        assert!(w.notice.as_ref().unwrap().contains("Copy refused: limit"));
        assert_eq!(w.client.source().unwrap(), line_source);
        assert_eq!(w.clipboard.text.as_deref(), Some("é abc\n"));
        assert!(drain(&peer).0.is_empty());
        w.ui.dispatch(Event::ReadOnly {
            tab: 2,
            enabled: true,
        })
        .unwrap();
        key(&mut w, keyboard, 45);
        assert!(w.notice.as_ref().unwrap().contains("Cut unavailable"));
        assert_eq!(w.client.source(), Some(line_source));
        assert!(drain(&peer).0.is_empty());
        assert_eq!(w.ui.editor().document(2).unwrap().text().as_bytes(), large);
    }

    #[test]
    fn clipboard_empty_eof_reports_ignored_and_preserves_selection() {
        let (mut w, peer, _, device) = clipboard_fixture();
        let selected = w.ui.editor().document(1).unwrap().selection();
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        w.clipboard_request("paste", 1, 0).unwrap();
        let (_, files) = drain(&peer);
        drop(files);
        w.tick(1, true).unwrap();
        assert!(w
            .notice
            .as_ref()
            .unwrap()
            .contains("empty; selection retained"));
        assert_eq!(w.ui.editor().document(1).unwrap().selection(), selected);
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
        assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (0, 0));
    }

    #[test]
    fn clipboard_over_long_send_mime_drops_its_right_without_disconnecting() {
        let (mut w, peer, keyboard, _device) = clipboard_fixture();
        w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 46);
        let source = w.client.source().unwrap();
        drain(&peer);
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let writer = File::from(OwnedFd::from(writer));
        source_send(&mut w, &peer, source, &"x".repeat(257), &writer);
        drop(writer);
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        assert!(!w.client.closed());
        assert_eq!(w.client.descriptors(), 0);
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
    }

    #[test]
    fn actual_descriptor_and_keyboard_events_edit_both_profiles_and_pixels() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer, device) = seat_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            let file = map_file();
            send_map(&mut w, &peer, device, &file);
            focus(&mut w, device);
            key(&mut w, device, 1); // dismiss notice
            w.event(message(SHM, 0, &[1])).unwrap();
            configure(&mut w, 800, 600);
            w.draw().unwrap();
            let before = w.client.pixels().to_vec();
            drain(&peer);
            let tab = w.ui.editor().active().unwrap();
            let original = w.ui.editor().document(tab).unwrap().text().to_owned();
            key(&mut w, device, 30);
            let text = w.ui.editor().document(tab).unwrap().text();
            assert_eq!(text, format!("a{original}"));
            assert!(w.ui.editor().document(tab).unwrap().dirty());
            done(&mut w);
            w.draw().unwrap();
            assert_ne!(w.client.pixels(), before);
            drain(&peer);
            w.event(message(device, 4, &[0, 4, 0, 0, 0])).unwrap(); // Control
            key(
                &mut w,
                device,
                if profile == Profile::Windows { 44 } else { 53 },
            );
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), original);
            assert!(!w.ui.editor().document(tab).unwrap().dirty());
            key(&mut w, device, 15); // Ctrl+Tab
            assert_ne!(w.ui.editor().active().unwrap(), tab);
        }
    }

    #[test]
    fn file_prompts_save_snapshots_and_keep_window_alive_during_io() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer, device) = seat_fixture();
            send_map(&mut w, &peer, device, &map_file());
            focus(&mut w, device);
            w.ui = Controller::default();
            w.ui.dispatch(Event::New).unwrap();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.labels.clear();
            w.files = Some(crate::session::Session::start().unwrap());
            let tab = w.ui.editor().active().unwrap();
            key(&mut w, device, 30); // real descriptor/map/seat path inserts 'a'
            let text = w.ui.editor().document(tab).unwrap().text().to_owned();
            let save = |w: &mut Window| {
                if profile == Profile::Emacs {
                    w.chord("C-x", false).unwrap();
                }
                w.chord("C-s", false).unwrap();
            };
            save(&mut w);
            assert!(w.prompt.is_some());
            w.chord("b", false).unwrap();
            w.chord("Return", true).unwrap(); // held confirmations never submit
            assert!(!w.files.as_ref().unwrap().busy());
            w.chord("C-g", false).unwrap();
            assert!(w.prompt.is_none());
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), text);
            save(&mut w);
            let directory = std::env::temp_dir().join(format!(
                "td-editor-window-{}-{}",
                std::process::id(),
                NEXT_FILE.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&directory).unwrap();
            let path = directory.join("saved draft");
            for c in path.to_str().unwrap().chars() {
                w.chord(&c.to_string(), false).unwrap();
            }
            assert!(w.prompt.as_ref().unwrap().notice().contains("saved draft"));
            w.event(message(SHM, 0, &[1])).unwrap();
            configure(&mut w, 800, 600);
            w.draw().unwrap();
            let prompt_pixels = w.client.pixels().to_vec();
            drain(&peer);
            w.chord("Return", false).unwrap();
            assert!(w.files.as_ref().unwrap().busy());
            w.close();
            assert!(!w.client.closed() && !w.quitting);
            w.chord(
                if profile == Profile::Emacs {
                    "C-x"
                } else {
                    "C-w"
                },
                false,
            )
            .unwrap();
            if profile == Profile::Emacs {
                w.chord("k", false).unwrap();
            }
            assert!(w.ui.editor().document(tab).is_ok());
            assert_eq!(
                w.notice.as_deref(),
                Some("File operation pending; wait before closing tabs.")
            );
            w.event(message(device, 3, &[0, 0, 48, 1])).unwrap();
            finish_file(&mut w);
            assert_eq!(std::fs::read(&path).unwrap(), b"a");
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "ab");
            assert!(w.client.repeat(w.clock + 1000).unwrap().is_some());
            assert!(w.ui.editor().document(tab).unwrap().dirty());
            assert!(w
                .notice
                .as_ref()
                .unwrap()
                .contains("but not what you typed since"));
            done(&mut w);
            w.draw().unwrap();
            assert_ne!(w.client.pixels(), prompt_pixels);
            drain(&peer);
            w.close();
            assert!(w.closing.is_some() && !w.client.closed());
            assert!(w
                .closing_notice()
                .unwrap()
                .contains("completed saves stay saved"));
            w.chord("C-d", true).unwrap();
            assert!(!w.client.closed());
            w.chord("Escape", false).unwrap();
            assert!(w.closing.is_none());
            w.close();
            w.chord("C-d", false).unwrap();
            assert!(w.client.closed());
            assert_eq!(std::fs::read(&path).unwrap(), b"a");
            std::fs::remove_file(path).unwrap();
            std::fs::remove_dir(directory).unwrap();
        }
    }

    fn prompt_answer_request(
        w: &Window,
        kind: crate::control::PromptKind,
        answer: crate::control::PromptAnswer,
    ) -> crate::control::Request {
        let tab = w.ui.editor().active().unwrap();
        crate::control::Request {
            id: 41,
            operation: crate::control::Operation::PromptAnswer {
                tab,
                revision: w.ui.editor().document(tab).unwrap().revision(),
                generation: w.frames.input_generation().unwrap(),
                kind,
                answer,
            },
        }
    }

    fn prompt_answer(
        w: &mut Window,
        kind: crate::control::PromptKind,
        answer: crate::control::PromptAnswer,
    ) {
        let request = prompt_answer_request(w, kind, answer);
        assert_eq!(w.control_response(&request), "1\t41\tok\t");
    }

    #[test]
    fn remote_prompt_answers_complete_find_and_replace_without_input_readiness() {
        use crate::control::{PromptAnswer as A, PromptKind as K};
        let (mut w, _peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Load("λ a λ".as_bytes())).unwrap();
        w.search_request("find", 2, 0).unwrap();
        let seat = w.client.seat().unwrap();
        w.event(message(seat, 0, &[1])).unwrap();
        w.client.unconfigure();
        assert!(!w.control_key_available());
        prompt_answer(&mut w, K::FindForward, A::Entry("λ".into()));
        prompt_answer(&mut w, K::FindForward, A::Submit);
        assert!(w.search.is_none());
        assert_eq!(w.ui.editor().document(2).unwrap().selection().range(), 0..2);
        w.replace_request(2, 0).unwrap();
        prompt_answer(&mut w, K::Replace, A::NextField);
        prompt_answer(&mut w, K::Replace, A::Entry("x".into()));
        prompt_answer(&mut w, K::Replace, A::ReplaceOne);
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "x a λ");
        prompt_answer(&mut w, K::Replace, A::ReplaceAll);
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "x a x");
        prompt_answer(&mut w, K::Replace, A::Cancel);
        assert!(w.replace.is_none());
        assert_eq!(w.ui.editor().document(2).unwrap().history_depth(), (2, 0));
        assert!(!w.client.input().focused && !w.client.configured());
        assert!(w.client.keyboard().is_none());
    }

    #[test]
    fn remote_prompt_command_completion_and_numeric_refusals_use_native_handlers() {
        use crate::control::{PromptAnswer as A, PromptKind as K};
        let (mut w, _peer) = file_dialog_fixture();
        w.command_request(1, 0).unwrap();
        prompt_answer(&mut w, K::Command, A::Entry("unknown".into()));
        prompt_answer(&mut w, K::Command, A::Submit);
        assert!(w.command.as_ref().unwrap().entry().1);
        prompt_answer(&mut w, K::Command, A::Entry("s".into()));
        prompt_answer(&mut w, K::Command, A::Complete);
        assert_eq!(
            w.command.as_ref().unwrap().entry(),
            ("set-fill-column", false)
        );
        prompt_answer(&mut w, K::Command, A::Entry("set-fill-column".into()));
        assert_eq!(
            w.command.as_ref().unwrap().entry(),
            ("set-fill-column", false)
        );
        prompt_answer(&mut w, K::Command, A::Submit);
        assert!(w.command.is_none());
        let wrong_kind = prompt_answer_request(&w, K::GoToLine, A::Entry("1".into()));
        let before = prompt_snapshot(&mut w);
        assert!(w
            .control_response(&wrong_kind)
            .contains("\terror\tunavailable\t"));
        assert_eq!(prompt_snapshot(&mut w), before);
        prompt_answer(&mut w, K::FillColumn, A::Entry("19".into()));
        prompt_answer(&mut w, K::FillColumn, A::Submit);
        assert!(w.number.as_ref().unwrap().entry().1);
        prompt_answer(&mut w, K::FillColumn, A::Entry("80".into()));
        prompt_answer(&mut w, K::FillColumn, A::Submit);
        assert!(w.number.is_none());
        assert_eq!(w.ui.editor().document(1).unwrap().fill_column(), 80);
        assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (0, 0));
        w.number_request(1, 0, crate::number::Kind::Line).unwrap();
        prompt_answer(&mut w, K::GoToLine, A::Entry("2".into()));
        prompt_answer(&mut w, K::GoToLine, A::Submit);
        assert!(w.number.as_ref().unwrap().entry().1);
        prompt_answer(&mut w, K::GoToLine, A::Entry("1".into()));
        prompt_answer(&mut w, K::GoToLine, A::Submit);
        assert!(w.number.is_none());
        w.number_request(1, 0, crate::number::Kind::Line).unwrap();
        w.search_request("find", 1, 0).unwrap();
        assert!(w.number.is_none() && w.search.is_some());
    }

    #[test]
    fn remote_prompt_refusals_preserve_entry_and_fences_and_reject_reopened_prompts(
    ) -> crate::Result<()> {
        use crate::control::{Operation, PromptAnswer as A, PromptKind as K};
        let (mut w, _peer) = file_dialog_fixture();
        w.search_request("find-backward", 1, 0).unwrap();
        prompt_answer(&mut w, K::FindBackward, A::Entry("retained".into()));
        let stale = prompt_answer_request(&w, K::FindBackward, A::Cancel);
        for (kind, answer, expected) in [
            (K::FindForward, A::Cancel, "unavailable"),
            (K::FindBackward, A::Complete, "unavailable"),
            (K::FindBackward, A::Entry("a\nb".into()), "invalid-argument"),
            (
                K::FindBackward,
                A::Entry("x".repeat(td_ui::editor_search::QUERY_BYTES + 1)),
                "limit",
            ),
        ] {
            let before = prompt_snapshot(&mut w);
            let request = prompt_answer_request(&w, kind, answer);
            assert!(w
                .control_response(&request)
                .contains(&format!("\terror\t{expected}\t")));
            assert_eq!(prompt_snapshot(&mut w), before);
        }
        for (generation, tab, revision, expected) in [
            (0, 1, 0, "invalid-argument"),
            (w.frames.input_generation()?, 99, 0, "stale-revision"),
            (w.frames.input_generation()?, 1, 99, "stale-revision"),
        ] {
            let mut request = stale.clone();
            let Operation::PromptAnswer {
                tab: target,
                revision: rev,
                generation: token,
                ..
            } = &mut request.operation
            else {
                return Err(crate::Error::Protocol);
            };
            *target = tab;
            *rev = revision;
            *token = generation;
            let before = prompt_snapshot(&mut w);
            assert!(w
                .control_response(&request)
                .contains(&format!("\terror\t{expected}\t")));
            assert_eq!(prompt_snapshot(&mut w), before);
        }
        prompt_answer(&mut w, K::FindBackward, A::Cancel);
        w.search_request("find-backward", 1, 0).unwrap();
        assert!(w
            .control_response(&stale)
            .contains("\terror\tstale-revision\t"));
        assert!(w.search.is_some());
        Ok(())
    }

    #[test]
    fn remote_prompt_answers_refuse_stale_selection_and_setting_even_with_fresh_token() {
        use crate::control::{PromptAnswer as A, PromptKind as K};
        for (kind, opening) in [
            (K::FindForward, "find"),
            (K::Replace, "replace"),
            (K::Command, "command"),
            (K::FillColumn, "number"),
        ] {
            let (mut w, _peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Load(b"abc")).unwrap();
            match opening {
                "find" => w.search_request("find", 2, 0).unwrap(),
                "replace" => w.replace_request(2, 0).unwrap(),
                "command" => w.command_request(2, 0).unwrap(),
                _ => w
                    .number_request(2, 0, crate::number::Kind::FillColumn)
                    .unwrap(),
            }
            w.ui.dispatch(Event::Edit {
                tab: 2,
                revision: 0,
                command: if kind == K::FillColumn {
                    td_ui::editor_model::Command::FillColumn(80)
                } else {
                    td_ui::editor_model::Command::Select(td_ui::editor_model::Selection {
                        anchor: 0,
                        caret: 1,
                    })
                },
            })
            .unwrap();
            let before = prompt_snapshot(&mut w);
            let request = prompt_answer_request(&w, kind, A::Cancel);
            assert!(w
                .control_response(&request)
                .contains("\terror\tstale-revision\t"));
            assert_eq!(prompt_snapshot(&mut w), before);
        }
    }

    #[test]
    fn remote_prompt_answers_never_dispatch_into_file_or_close_questions() {
        use crate::control::{PromptAnswer as A, PromptKind as K};
        let (mut w, _peer) = file_dialog_fixture();
        for action in ["open", "dictionary", "save-as"] {
            assert!(w.file_request(action, 1, 0));
            let before = prompt_snapshot(&mut w);
            let request = prompt_answer_request(&w, K::Command, A::Cancel);
            assert!(w
                .control_response(&request)
                .contains("\terror\tunavailable\t"));
            assert_eq!(prompt_snapshot(&mut w), before);
            w.path_chord("Escape", false);
        }
        w.chord("x", false).unwrap();
        w.close_tab(1, 1);
        let before = w.control_dialog_fields();
        let request = prompt_answer_request(&w, K::Command, A::Submit);
        assert!(w
            .control_response(&request)
            .contains("\terror\tunavailable\t"));
        assert_eq!(w.control_dialog_fields(), before);
        assert!(!w.client.closed() && w.closing.is_some());
    }

    #[test]
    fn remote_prompt_entry_is_exact_bounded_and_noop_admission_cleans_prior_input() {
        use crate::control::{PromptAnswer as A, PromptKind as K};
        let (mut w, _peer) = file_dialog_fixture();
        w.search_request("find", 1, 0).unwrap();
        let full = "λ".repeat(td_ui::editor_search::QUERY_BYTES / 2);
        prompt_answer(&mut w, K::FindForward, A::Entry(full.clone()));
        assert_eq!(w.search.as_ref().unwrap().text(), full);
        let (incoming, _producer) =
            crate::transfer::Incoming::begin(w.ui.editor(), 1, 0, 0).unwrap();
        w.clipboard.incoming = Some(incoming);
        w.client.input_mut().key(106, true).unwrap();
        w.client.arm(106, 0);
        w.pointer.held = true;
        let invalid = prompt_answer_request(&w, K::FindForward, A::Entry("x\ny".into()));
        let before = prompt_snapshot(&mut w);
        assert!(w
            .control_response(&invalid)
            .contains("\terror\tinvalid-argument\t"));
        assert_eq!(prompt_snapshot(&mut w), before);
        assert!(w.clipboard.incoming.is_some() && w.pointer.held);
        assert!(w.client.repeat(1000).unwrap().is_some());
        let request = prompt_answer_request(&w, K::FindForward, A::Entry(full.clone()));
        assert_eq!(w.control_response(&request), "1\t41\tok\t");
        assert_eq!(w.search.as_ref().unwrap().text(), full);
        assert!(w.clipboard.incoming.is_none() && !w.pointer.held);
        assert!(w.client.repeat(2000).unwrap().is_none());
        assert!(w
            .control_response(&request)
            .contains("\terror\tstale-revision\t"));
        assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (0, 0));
    }

    #[test]
    fn remote_prompt_cancel_keeps_unrelated_spelling_work_running() {
        use crate::control::{PromptAnswer as A, PromptKind as K};
        let (mut w, _peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Load(b"wrong")).unwrap();
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.spelling_request(2, 0).unwrap();
        assert!(w.spelling.running());
        w.number_request(2, 0, crate::number::Kind::Line).unwrap();
        prompt_answer(&mut w, K::GoToLine, A::Cancel);
        assert!(w.spelling.running());
        w.command_request(2, 0).unwrap();
        prompt_answer(&mut w, K::Command, A::Cancel);
        assert!(w.spelling.running());
        w.chord("Escape", false).unwrap();
        assert!(!w.spelling.running());
    }

    #[test]
    fn remote_prompt_cancel_retains_a_find_made_stale_by_pending_open() {
        use crate::control::{PromptAnswer as A, PromptKind as K};
        let directory = DialogDirectory::new();
        let path = directory.path("other");
        std::fs::write(&path, b"other").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(path).unwrap();
        w.search_request("find", 1, 0).unwrap();
        w.search_chord("x", false).unwrap();
        finish_file(&mut w);
        assert_eq!(w.ui.editor().active(), Some(2));
        let before = prompt_snapshot(&mut w);
        let request = crate::control::Request {
            id: 41,
            operation: crate::control::Operation::PromptAnswer {
                tab: 1,
                revision: 0,
                generation: w.frames.input_generation().unwrap(),
                kind: K::FindForward,
                answer: A::Cancel,
            },
        };
        assert!(w
            .control_response(&request)
            .contains("\terror\tstale-revision\t"));
        assert_eq!(prompt_snapshot(&mut w), before);
        assert_eq!(w.search.as_ref().unwrap().text(), "x");
        configure(&mut w, 800, 600);
        decoded_key(&mut w, "Escape");
        assert!(w.search.is_none());
    }

    #[test]
    fn remote_prompt_counter_and_covered_entry_refusals_precede_cleanup() {
        use crate::control::{PromptAnswer as A, PromptKind as K};
        for blocker in ["counter", "conflict", "reload", "serial", "closed", "fatal"] {
            let (mut w, _peer) = file_dialog_fixture();
            w.search_request("find", 1, 0).unwrap();
            match blocker {
                "counter" => w.ui.generation_for_test(u64::MAX - 7),
                "conflict" => {
                    w.conflict = Some(
                        Conflict::new(
                            w.ui.editor(),
                            Target {
                                tab: 1,
                                revision: 0,
                            },
                        )
                        .unwrap(),
                    )
                }
                "reload" => {
                    w.reloading = Some(Target {
                        tab: 1,
                        revision: 0,
                    })
                }
                "serial" => w.activation_serial = Some(1),
                "closed" => w.client.close(),
                _ => w.control_input_error = Some("transport".into()),
            }
            let request = prompt_answer_request(&w, K::FindForward, A::Cancel);
            let before = frames_fields(&w.frames).unwrap();
            let response = w.control_response(&request);
            let code = if blocker == "counter" {
                "exhausted"
            } else {
                "unavailable"
            };
            assert!(
                response.contains(&format!("\terror\t{code}\t")),
                "{blocker}: {response}"
            );
            assert_eq!(frames_fields(&w.frames).unwrap(), before);
            assert!(w.search.is_some());
        }
    }

    #[test]
    fn socket_prompt_answers_use_snapshot_tokens_without_focus_and_reject_replay() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Load("a λ".as_bytes())).unwrap();
        w.search_request("find", 2, 0).unwrap();
        w.client.input_mut().focused = false;
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        for action in ["entry\tcebb", "submit"] {
            let snapshot = job_request(&mut w, &peer, &socket, "1\t1\tprompt-state");
            assert!(snapshot.contains("\tkey-ready=0\t"));
            let token = snapshot
                .split('\t')
                .find_map(|field| field.strip_prefix("input-generation="))
                .unwrap();
            let request = format!("1\t2\tprompt-answer\t2\t0\t{token}\tfind-forward\t{action}");
            assert_eq!(job_request(&mut w, &peer, &socket, &request), "1\t2\tok\t");
            assert!(
                job_request(&mut w, &peer, &socket, &request).contains("\terror\tstale-revision\t")
            );
        }
        assert!(w.search.is_none());
        assert_eq!(w.ui.editor().document(2).unwrap().selection().range(), 2..4);
        assert_eq!(w.ui.editor().document(2).unwrap().history_depth(), (0, 0));
        w.control.take().unwrap().close().unwrap();
    }

    fn prompt_snapshot(w: &mut Window) -> String {
        let query = crate::control::Request::parse(b"1\t33\tprompt-state").unwrap();
        let before = crate::control::state(&w.ui).unwrap();
        let frames = frames_fields(&w.frames).unwrap();
        let notice = w.notice.clone();
        let answer = w.control_response(&query);
        assert!(answer.starts_with("1\t33\tok\t"), "{answer}");
        assert_eq!(crate::control::state(&w.ui).unwrap(), before);
        assert_eq!(frames_fields(&w.frames).unwrap(), frames);
        assert_eq!(w.notice, notice);
        answer
    }

    fn clipboard_snapshot(w: &mut Window) -> String {
        let query = crate::control::Request::parse(b"1\t33\tclipboard-state").unwrap();
        let before = crate::control::state(&w.ui).unwrap();
        let frames = frames_fields(&w.frames).unwrap();
        let notice = w.notice.clone();
        let clock = w.clock;
        let answer = w.control_response(&query);
        assert!(answer.starts_with("1\t33\tok\t"), "{answer}");
        assert_eq!(crate::control::state(&w.ui).unwrap(), before);
        assert_eq!(frames_fields(&w.frames).unwrap(), frames);
        assert_eq!(w.notice, notice);
        assert_eq!(w.clock, clock);
        answer
    }

    #[test]
    fn clipboard_state_classifies_offers_and_retained_sources_without_input() {
        let (mut w, _peer, _keyboard, device) = clipboard_fixture();
        let generation = w.frames.input_generation().unwrap();
        assert_eq!(clipboard_snapshot(&mut w), format!(
            "1\t33\tok\tinput-generation={generation}\tdevice=1\tfocus=1\tselection=none\tsource-bytes=-\tincoming=0\toutgoing=0"
        ));
        for (index, (mime, expected)) in [
            ("image/png", "unsupported"),
            ("TeXt/PlAiN", "plain"),
            ("TEXT/PLAIN;CHARSET=UTF-8", "utf8"),
        ]
        .into_iter()
        .enumerate()
        {
            selection_offer(&mut w, device, 0xff00_0010 + index as u32, &[mime]);
            assert!(clipboard_snapshot(&mut w).contains(&format!("\tselection={expected}\t")));
        }
        selection_offer(&mut w, device, 0xff00_0013, &[PLAIN, UTF8]);
        assert!(clipboard_snapshot(&mut w).contains("\tselection=utf8\t"));
        // The device's release retires the selection and drops the text
        // behind the source; the query reports what remains, unread.
        w.event(message(REGISTRY, 1, &[8])).unwrap();
        w.clipboard.text = Some(std::sync::Arc::from("private λ"));
        w.client.input_mut().focused = false;
        w.search_request("find", 1, 0).unwrap();
        let snapshot = clipboard_snapshot(&mut w);
        assert!(snapshot.contains("\tdevice=0\tfocus=0\tselection=none\t"));
        assert!(snapshot.contains("\tsource-bytes=10\t"));
        assert!(!snapshot.contains("private"));
        assert!(w.search.is_some());
    }

    #[test]
    fn clipboard_state_does_not_step_pending_io_or_admit_eof() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        w.clipboard_request("paste", 1, 0).unwrap();
        let (_, mut files) = drain(&peer);
        let mut writer = files.pop().unwrap();
        writer.write_all(b"complete").unwrap();
        drop(writer);
        let (mut reader, sender) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        w.clipboard.outgoing = Some(
            crate::transfer::Outgoing::begin(
                std::os::fd::OwnedFd::from(sender),
                std::sync::Arc::from("secret"),
                0,
            )
            .unwrap(),
        );
        let snapshot = clipboard_snapshot(&mut w);
        assert!(snapshot.ends_with("\tincoming=1\toutgoing=1"));
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t33\tclipboard-state"),
            snapshot
        );
        let mut byte = [0];
        assert_eq!(
            reader.read(&mut byte).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(clipboard_snapshot(&mut w), snapshot);
        w.tick(1, true).unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "complete abc\n");
        assert!(clipboard_snapshot(&mut w).ends_with("\tincoming=0\toutgoing=0"));
        w.stop_control();
        assert!(!socket.exists());
    }

    #[test]
    fn clipboard_state_preserves_repeat_and_expired_transfer_until_normal_tick() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        w.clipboard_request("paste", 1, 0).unwrap();
        let (_, _writers) = drain(&peer);
        w.client.input_mut().key(106, true).unwrap();
        w.client.arm(106, w.clock);
        w.clock = 5000;
        w.frames.submit(w.frames.capture(&w.ui).unwrap()).unwrap();
        assert!(clipboard_snapshot(&mut w).ends_with("\tincoming=1\toutgoing=0"));
        assert!(w.client.repeat(w.clock).unwrap().is_some());
        assert!(!w.frames.is_dirty());
        assert!(drain(&peer).0.is_empty());
        w.tick(5000, false).unwrap();
        assert!(w.clipboard.incoming.is_none());
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
    }

    #[test]
    fn clipboard_state_retains_global_fatal_and_counter_refusals() {
        for exhausted in [false, true] {
            let (mut w, _peer) = file_dialog_fixture();
            let query = crate::control::Request::parse(b"1\t33\tclipboard-state").unwrap();
            if exhausted {
                w.frames = crate::control_frame::Frames::new(core::num::NonZeroU64::MAX);
                w.frames.invalidate(true);
            } else {
                w.control_input_error = Some("transport".into());
            }
            let before = crate::control::state(&w.ui).unwrap();
            let response = w.control_response(&query);
            let code = if exhausted {
                "exhausted"
            } else {
                "unavailable"
            };
            assert!(
                response.contains(&format!("\terror\t{code}\t")),
                "{response}"
            );
            assert_eq!(crate::control::state(&w.ui).unwrap(), before);
        }
    }

    #[test]
    fn prompt_state_reports_full_search_replace_and_numeric_entries_without_edits() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.ui.dispatch(Event::Load("λ a λ".as_bytes())).unwrap();
        decoded_key(&mut w, "C-f");
        let text = "λ".repeat(200);
        for _ in 0..200 {
            decoded_key(&mut w, "λ");
        }
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tprompt=find-forward\ttarget=2,0\ttarget-error=-\tfield=text\t"));
        assert!(answer.contains(&format!(
            "\ttext={}\t",
            crate::control::hex(text.as_bytes())
        )));
        assert_eq!(answer, prompt_snapshot(&mut w));
        decoded_key(&mut w, "Escape");
        assert!(prompt_snapshot(&mut w).contains("\tprompt=none\t"));
        for chord in ["F6", "0", "Return"] {
            decoded_key(&mut w, chord);
        }
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tprompt=go-to-line\t"));
        assert!(answer.contains("\ttext=30\t") && answer.contains("\trefused=1\t"));
        decoded_key(&mut w, "Backspace");
        assert!(prompt_snapshot(&mut w).contains("\trefused=0\t"));
        decoded_key(&mut w, "Escape");
        decoded_key(&mut w, "C-h");
        assert!(prompt_snapshot(&mut w).contains("\tfield=text\t"));
        for chord in ["C-u", "λ", "Tab", "x", "M-r"] {
            decoded_key(&mut w, chord);
        }
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tprompt=replace\t"));
        assert!(answer.contains("\tfield=replacement\ttext=cebb\treplacement=78\t"));
        assert!(answer.contains(&format!(
            "\tstatus={}\t",
            crate::control::hex(b"Select a match with Return first.")
        )));
        decoded_key(&mut w, "M-a");
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\ttarget=2,1\ttarget-error=-\t"));
        assert!(answer.contains(&format!(
            "\tstatus={}\t",
            crate::control::hex(b"Replaced 2 matches.")
        )));
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "x a x");
    }

    #[test]
    fn prompt_state_reports_command_completion_and_fill_column_refusal() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        for chord in ["M-x", "z", "Return"] {
            decoded_key(&mut w, chord);
        }
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tprompt=command\t"));
        assert!(answer.contains("\ttext=7a\t") && answer.contains("\trefused=1\t"));
        for chord in ["C-u", "s", "Tab"] {
            decoded_key(&mut w, chord);
        }
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains(&format!(
            "\ttext={}\t",
            crate::control::hex(b"set-fill-column")
        )));
        assert!(answer.contains("\trefused=0\t"));
        for chord in ["Return", "1", "9", "Return"] {
            decoded_key(&mut w, chord);
        }
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tprompt=fill-column\t"));
        assert!(answer.contains("\ttext=3139\t") && answer.contains("\trefused=1\t"));
        assert_eq!(w.ui.editor().document(1).unwrap().fill_column(), 72);
        assert_eq!(w.ui.editor().document(1).unwrap().history_depth(), (0, 0));
    }

    #[test]
    fn prompt_state_keeps_path_text_and_live_dialog_authority_in_one_snapshot() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        assert!(!w.file_request("open", 99, 0));
        assert!(w.prompt.is_none());
        assert_eq!(w.last_dialog_id, 0);
        for (name, kind) in [
            ("open", "path-open"),
            ("save-as", "path-save-as"),
            ("dictionary", "path-dictionary"),
        ] {
            assert!(w.file_request(name, 1, 0));
            assert!(w.prompt.as_ref().unwrap().identity.is_some());
            w.chord("λ", false).unwrap();
            let answer = prompt_snapshot(&mut w);
            assert!(answer.contains(&format!("\tprompt={kind}\ttarget=1,0\t")));
            assert!(answer.contains("\ttext=cebb\t"));
            assert!(answer.contains("\tkey-ready=0\t"));
            assert!(answer.ends_with(&format!("{}\tcompletion=idle", w.control_dialog_fields())));
            let cancel = crate::control::Request::parse(
                format!("1\t1\tdialog-answer\t{}\t1\t0\tcancel", w.last_dialog_id).as_bytes(),
            )
            .unwrap();
            assert_eq!(w.control_response(&cancel), "1\t1\tok\t");
        }
        decoded_key(&mut w, "x");
        w.close_tab(1, 1);
        let save = crate::control::Request::parse(
            format!("1\t1\tdialog-answer\t{}\t1\t1\tsave", w.last_dialog_id).as_bytes(),
        )
        .unwrap();
        assert!(w.control_response(&save).starts_with("1\t1\tok\tdialog\t"));
        w.chord("p", false).unwrap();
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tprompt=close-save-as\ttarget=1,1\t"));
        assert!(answer.contains("\ttext=70\t"));
        assert!(answer.ends_with(&format!("{}\tcompletion=idle", w.control_dialog_fields())));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "x");
    }

    #[test]
    fn prompt_state_retains_find_behind_an_asynchronous_save_conflict() {
        let directory = DialogDirectory::new();
        let file = directory.path("draft");
        std::fs::write(&file, b"original").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(file.clone()).unwrap();
        finish_file(&mut w);
        std::fs::write(&file, b"external").unwrap();
        assert!(w.file_request("save", 2, 0));
        w.search_request("find", 2, 0).unwrap();
        w.search_chord("x", false).unwrap();
        finish_file(&mut w);
        assert!(w.conflict.is_some());
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tprompt=find-forward\ttarget=2,0\t"));
        assert!(answer.contains("\ttext=78\t") && answer.contains("\tkey-ready=0\t"));
        assert!(answer.ends_with(&format!("{}\tcompletion=idle", w.control_dialog_fields())));
        assert!(answer.contains(",conflict,question,2,0,"));
        w.chord("x", false).unwrap();
        assert_eq!(w.search.as_ref().unwrap().text(), "x");
    }

    #[test]
    fn prompt_state_preserves_stale_ordinary_and_close_save_path_entries() {
        for closing in [false, true] {
            let (mut w, _peer) = file_dialog_fixture();
            w.chord("x", false).unwrap();
            if closing {
                w.close_tab(1, 1);
                let save = crate::control::Request::parse(
                    format!("1\t1\tdialog-answer\t{}\t1\t1\tsave", w.last_dialog_id).as_bytes(),
                )
                .unwrap();
                assert!(w.control_response(&save).starts_with("1\t1\tok\tdialog\t"));
            } else {
                assert!(w.file_request("open", 1, 1));
            }
            w.path_chord("p", false);
            w.ui.dispatch(Event::Edit {
                tab: 1,
                revision: 1,
                command: td_ui::editor_model::Command::Insert("z".into()),
            })
            .unwrap();
            let answer = prompt_snapshot(&mut w);
            assert!(answer.contains("\ttarget=-\ttarget-error=stale-revision\t"));
            assert!(answer.contains("\ttext=70\t"));
            assert!(w.prompt.is_some());
        }
    }

    #[test]
    fn prompt_state_reports_stale_targets_without_dismissing_partial_entries() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.ui.dispatch(Event::Load(b"abc")).unwrap();
        w.search_request("find-backward", 2, 0).unwrap();
        decoded_key(&mut w, "x");
        assert!(prompt_snapshot(&mut w).contains("\tprompt=find-backward\ttarget=2,0\t"));
        w.ui.dispatch(Event::Edit {
            tab: 2,
            revision: 0,
            command: td_ui::editor_model::Command::Select(td_ui::editor_model::Selection {
                anchor: 0,
                caret: 1,
            }),
        })
        .unwrap();
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\ttarget=-\ttarget-error=stale-revision\t"));
        assert!(answer.contains("\ttext=78\t"));
        assert!(w.search.is_some());
        w.client.input_mut().focused = false;
        w.client.unconfigure();
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tkey-ready=0\t") && answer.contains("\ttext=78\t"));
        assert!(w.search.is_some());
    }

    #[test]
    fn prompt_state_does_not_cancel_paste_repeat_or_damage_and_bounds_notices() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        drain(&peer);
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        decoded_key(&mut w, "C-v");
        let (_, _writers) = drain(&peer);
        w.client.input_mut().key(106, true).unwrap();
        w.client.arm(106, w.clock);
        let answer = prompt_snapshot(&mut w);
        assert!(answer.contains("\tprompt=none\t"));
        assert!(w.clipboard.incoming.is_some());
        assert!(w.client.repeat(w.clock + 1000).unwrap().is_some());
        let query = crate::control::Request::parse(b"1\t33\tprompt-state").unwrap();
        w.notice = Some("x".repeat(crate::control::PROMPT_BYTES + 1).into());
        let frames = frames_fields(&w.frames).unwrap();
        assert!(w.control_response(&query).contains("\terror\tlimit\t"));
        assert_eq!(frames_fields(&w.frames).unwrap(), frames);
        assert!(w.clipboard.incoming.is_some());
        assert_eq!(
            w.notice.as_ref().unwrap().len(),
            crate::control::PROMPT_BYTES + 1
        );
        w.control_input_error = Some("transport".into());
        assert!(w
            .control_response(&query)
            .contains("\terror\tunavailable\t"));
    }

    #[test]
    fn prompt_state_socket_token_drives_the_same_entry_and_reports_native_feedback() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.ui.dispatch(Event::Load("a λ".as_bytes())).unwrap();
        decoded_key(&mut w, "C-f");
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        let state = job_request(&mut w, &peer, &socket, "1\t33\tprompt-state");
        assert!(state.contains("\tprompt=find-forward\ttarget=2,0\t"));
        let generation = state
            .split('\t')
            .find_map(|f| f.strip_prefix("input-generation="))
            .unwrap();
        let command = format!("1\t1\tkey\t2\t0\t{generation}\tcebb");
        assert_eq!(job_request(&mut w, &peer, &socket, &command), "1\t1\tok\t");
        let state = job_request(&mut w, &peer, &socket, "1\t33\tprompt-state");
        assert!(state.contains("\ttext=cebb\t"));
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t33\tprompt-state"),
            state
        );
        let generation = state
            .split('\t')
            .find_map(|f| f.strip_prefix("input-generation="))
            .unwrap();
        let command = format!("1\t2\tkey\t2\t0\t{generation}\t52657475726e");
        assert_eq!(job_request(&mut w, &peer, &socket, &command), "1\t2\tok\t");
        let state = job_request(&mut w, &peer, &socket, "1\t33\tprompt-state");
        assert!(state.contains("\tprompt=none\t"));
        assert!(state.contains(&format!(
            "\tnotice={}\t",
            crate::control::hex(b"Match found.")
        )));
        assert_eq!(w.ui.editor().document(2).unwrap().selection().range(), 2..4);
        assert_eq!(w.ui.editor().document(2).unwrap().history_depth(), (0, 0));
        w.stop_control();
    }

    fn file_dialog_fixture() -> (Window, UnixStream) {
        let (mut w, peer, device) = seat_fixture();
        send_map(&mut w, &peer, device, &map_file());
        focus(&mut w, device);
        w.ui = Controller::default();
        w.ui.dispatch(Event::New).unwrap();
        w.labels.clear();
        w.files = Some(crate::session::Session::start().unwrap());
        (w, peer)
    }

    fn remote_wheel_request(w: &Window, rows: i32, columns: i32) -> crate::control::Request {
        let tab = w.ui.editor().active().unwrap();
        crate::control::Request {
            id: 12,
            operation: crate::control::Operation::Wheel {
                tab,
                revision: w.ui.editor().document(tab).unwrap().revision(),
                generation: w.frames.input_generation().unwrap(),
                rows,
                columns,
            },
        }
    }

    #[test]
    fn large_file_window_scrolls_and_finds_past_the_loaded_page() {
        use std::io::Write;
        let (mut w, _peer) = file_dialog_fixture();
        let dir = td_fs::TempDir::new("editor-page-window").unwrap();
        let path = dir.path().join("log");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&b"alpha\r\n".repeat(750)).unwrap();
        file.write_all(b"record: needle\r\n").unwrap();
        file.write_all(&b"beta\r\n".repeat(1000)).unwrap();
        file.set_len(17 * 1024 * 1024).unwrap();
        drop(file);
        w.files
            .as_mut()
            .unwrap()
            .initial_open(&mut w.ui, path)
            .unwrap();
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        w.decoded_scroll(tab, revision, 1000, 0);
        w.decoded_scroll(tab, revision, 1, 0);
        finish_file(&mut w);
        assert!(w.files.as_ref().unwrap().span(tab).unwrap().start > 0);
        let revision = w.ui.editor().document(tab).unwrap().revision();
        w.find(tab, revision, "needle", false);
        finish_file(&mut w);
        let doc = w.ui.editor().document(tab).unwrap();
        assert_eq!(doc.text().get(doc.selection().range()), Some("needle"));
        assert!(doc.text().starts_with("record: needle"));
        assert!(doc.read_only());
        assert!(!w.file_request("save-as", tab, doc.revision()));
    }

    #[test]
    fn remote_wheel_matches_native_diagonal_scrolling_and_wrap_clamping() {
        for wrap in [false, true] {
            let (mut remote, _peer) = file_dialog_fixture();
            let (mut native, _native_peer) = file_dialog_fixture();
            for w in [&mut remote, &mut native] {
                configure(w, 280, 160);
                w.ui.dispatch(Event::Load(
                    format!("{}\n", "abcd".repeat(25)).repeat(100).as_bytes(),
                ))
                .unwrap();
                w.ui.dispatch(Event::Wrap {
                    tab: 2,
                    revision: 0,
                    enabled: wrap,
                })
                .unwrap();
                pointer_enter(w);
                w.client.input_mut().focused = false;
            }
            let selection = remote.ui.editor().document(2).unwrap().selection();
            for (rows, columns) in [(1i32, 1i32), (-1, 0), (0, -1), (100, 100), (-100, -100)] {
                let request = remote_wheel_request(&remote, rows * 3, columns * 3);
                assert_eq!(remote.control_response(&request), "1\t12\tok\t");
                let pointer = native.client.pointer().unwrap();
                native
                    .event(message(pointer, 8, &[0, rows as u32]))
                    .unwrap();
                native
                    .event(message(pointer, 8, &[1, columns as u32]))
                    .unwrap();
                native.event(message(pointer, 5, &[])).unwrap();
                if (rows, columns) == (1, 1) {
                    let origin = remote.ui.tab_view(2).unwrap().viewport.origin();
                    assert_eq!(origin.row, 3);
                    assert_eq!(origin.column, if wrap { 0 } else { 3 });
                }
                assert_eq!(
                    remote.ui.tab_view(2).unwrap(),
                    native.ui.tab_view(2).unwrap()
                );
                assert_eq!(
                    remote.ui.editor().document(2).unwrap().selection(),
                    selection
                );
                assert_eq!(remote.ui.editor().document(2).unwrap().revision(), 0);
            }
        }
    }

    #[test]
    fn remote_wheel_fences_and_bounds_refuse_before_gesture_cleanup() -> crate::Result<()> {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 280, 160);
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        remote_pointer(&mut w, "press", area.x, area.y, false);
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        for guard in [
            "generation",
            "zero",
            "revision",
            "tab",
            "rows",
            "columns",
            "counter",
        ] {
            let mut request = remote_wheel_request(&w, 3, 0);
            let crate::control::Operation::Wheel {
                tab,
                revision,
                generation,
                rows,
                columns,
            } = &mut request.operation
            else {
                return Err(crate::Error::Protocol);
            };
            let code = match guard {
                "generation" => {
                    *generation += 1;
                    "stale-revision"
                }
                "zero" => {
                    *generation = 0;
                    "invalid-argument"
                }
                "revision" => {
                    *revision += 1;
                    "stale-revision"
                }
                "tab" => {
                    *tab = 99;
                    "missing-tab"
                }
                "rows" => {
                    *rows = i32::MIN;
                    "invalid-argument"
                }
                "columns" => {
                    *columns = i32::MAX;
                    "invalid-argument"
                }
                _ => {
                    w.ui.generation_for_test(u64::MAX - 7);
                    "exhausted"
                }
            };
            let before = w.control_response(&state);
            assert!(w
                .control_response(&request)
                .contains(&format!("\terror\t{code}\t")));
            assert_eq!(w.control_response(&state), before);
            assert!(w.control_pointer.is_some() && w.ui.pointer_drag().is_some());
        }
        Ok(())
    }

    #[test]
    fn remote_wheel_refuses_menus_and_missing_native_readiness_without_side_effects() {
        for guard in [
            "menu",
            "search",
            "configured",
            "enter",
            "device",
            "closed",
            "serial",
        ] {
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            pointer_enter(&mut w);
            match guard {
                "menu" => w.open_menu(crate::menu::Group::File).unwrap(),
                "search" => {
                    w.chord("C-f", false).unwrap();
                }
                "configured" => w.client.unconfigure(),
                "enter" => {
                    let pointer = w.client.pointer().unwrap();
                    w.event(message(pointer, 1, &[1, SURFACE])).unwrap();
                }
                "device" => {
                    let seat = w.client.seat().unwrap();
                    w.event(message(seat, 0, &[2])).unwrap();
                }
                "closed" => w.client.close(),
                _ => w.activation_serial = Some(9),
            }
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            let before = w.control_response(&state);
            assert!(before.contains("\twheel-ready=0\t"), "{guard}: {before}");
            let request = remote_wheel_request(&w, 3, 0);
            assert!(w
                .control_response(&request)
                .contains("\terror\tunavailable\t"));
            assert_eq!(w.control_response(&state), before);
        }
    }

    #[test]
    fn remote_wheel_even_zero_cancels_drag_repeat_and_fractional_physical_wheel() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 280, 160);
        w.ui.dispatch(Event::Load("row\n".repeat(100).as_bytes()))
            .unwrap();
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        remote_pointer(&mut w, "press", area.x, area.y, false);
        let request = remote_wheel_request(&w, 0, 0);
        let generation = w.frames.input_generation().unwrap();
        assert_eq!(w.control_response(&request), "1\t12\tok\t");
        assert!(w.frames.input_generation().unwrap() > generation);
        assert!(w
            .control_response(&request)
            .contains("\terror\tstale-revision\t"));
        assert!(w.control_pointer.is_none() && w.ui.pointer_drag().is_none());
        pointer_move(&mut w, area.x, area.y);
        pointer_button(&mut w, true);
        let pointer = w.client.pointer().unwrap();
        w.event(message(pointer, 4, &[0, 0, 15 * 256])).unwrap();
        w.event(message(pointer, 5, &[])).unwrap();
        w.client.input_mut().key(106, true).unwrap();
        w.client.arm(106, w.clock);
        let request = remote_wheel_request(&w, 0, 0);
        let before = w.ui.tab_view(2).unwrap().viewport;
        let coordinates = (w.pointer.x, w.pointer.y);
        assert_eq!(w.control_response(&request), "1\t12\tok\t");
        assert!(!w.pointer.held && w.ui.pointer_drag().is_none());
        assert!(w.client.repeat(w.clock + 1000).unwrap().is_none());
        assert_eq!((w.pointer.x, w.pointer.y), coordinates);
        assert!(w.client.entered().is_some() && w.activation_serial.is_none());
        w.event(message(pointer, 4, &[0, 0, 256])).unwrap();
        w.event(message(pointer, 5, &[])).unwrap();
        assert_eq!(w.ui.tab_view(2).unwrap().viewport, before);
    }

    #[test]
    fn remote_wheel_refusal_preserves_paste_but_accepted_zero_cancels_it() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        pointer_enter(&mut w);
        drain(&peer);
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        decoded_key(&mut w, "C-v");
        let (_, _writers) = drain(&peer);
        assert!(w.clipboard.incoming.is_some());
        let old = remote_wheel_request(&w, 0, 0);
        w.frames.invalidate(true);
        assert!(w
            .control_response(&old)
            .contains("\terror\tstale-revision\t"));
        assert!(w.clipboard.incoming.is_some());
        let request = remote_wheel_request(&w, 0, 0);
        assert_eq!(w.control_response(&request), "1\t12\tok\t");
        assert!(w.clipboard.incoming.is_none() && w.clipboard.incoming_target.is_none());
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
    }

    #[test]
    fn remote_wheel_socket_uses_input_context_without_changing_text_history() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        configure(&mut w, 280, 160);
        let text = "row\n".repeat(100);
        w.ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        w.ui.dispatch(Event::Focus(true)).unwrap();
        pointer_enter(&mut w);
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        let state = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        assert!(state.contains("\twheel-ready=1\t"));
        let input = state
            .split('\t')
            .find_map(|f| f.strip_prefix("input-generation="))
            .unwrap();
        let command = format!("1\t12\twheel\t2\t0\t{input}\t3\t0");
        w.tick(500, false).unwrap();
        assert_eq!(job_request(&mut w, &peer, &socket, &command), "1\t12\tok\t");
        assert_eq!(w.ui.tab_view(2).unwrap().viewport.origin().row, 3);
        assert!(job_request(&mut w, &peer, &socket, &command).contains("\terror\tstale-revision\t"));
        assert_eq!(w.ui.tab_view(2).unwrap().viewport.origin().row, 3);
        let doc = w.ui.editor().document(2).unwrap();
        assert_eq!(doc.text(), text);
        assert_eq!(doc.revision(), 0);
        assert!(!doc.dirty());
        w.stop_control();
    }

    fn remote_pointer_request(
        w: &Window,
        phase: &str,
        x: i64,
        y: i64,
        extend: bool,
    ) -> crate::control::Request {
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        crate::control::Request::parse(
            format!(
                "1\t8\tpointer\t{tab}\t{revision}\t{}\t{phase}\t{x}\t{y}\t{}",
                w.frames.input_generation().unwrap(),
                u8::from(extend)
            )
            .as_bytes(),
        )
        .unwrap()
    }

    fn remote_pointer(w: &mut Window, phase: &str, x: i64, y: i64, extend: bool) {
        let request = remote_pointer_request(w, phase, x, y, extend);
        assert_eq!(w.control_response(&request), "1\t8\tok\t");
    }

    #[test]
    fn remote_pointer_drags_share_native_hit_testing_without_moving_physical_coordinates() {
        let (mut remote, _peer) = file_dialog_fixture();
        let (mut native, _native_peer) = file_dialog_fixture();
        for w in [&mut remote, &mut native] {
            configure(w, 800, 600);
            w.ui.dispatch(Event::Load("abé中z\nnext".as_bytes()))
                .unwrap();
            let device = w.client.keyboard().unwrap();
            w.event(message(device, 2, &[99, SURFACE])).unwrap();
            pointer_enter(w);
        }
        let tab = remote.ui.editor().active().unwrap();
        let area = remote.ui.geometry().document();
        for (phase, x, y) in [
            ("press", area.x + 4, area.y),
            ("move", area.x + 25, area.y),
            ("release", area.x + 8, area.y + 16),
        ] {
            remote_pointer(&mut remote, phase, x, y, false);
            pointer_move(&mut native, x, y);
            if phase != "move" {
                pointer_button(&mut native, phase == "press");
            }
            assert_eq!(
                remote.ui.editor().document(tab).unwrap().selection(),
                native.ui.editor().document(tab).unwrap().selection()
            );
            assert_eq!((remote.pointer.x, remote.pointer.y), (0, 0));
            assert!(!remote.pointer.held && remote.activation_serial.is_none());
        }
        assert!(remote.control_pointer.is_none());
        assert!(remote.ui.pointer_drag().is_none());
        assert_eq!(remote.ui.editor().document(tab).unwrap().revision(), 0);
        let anchor = remote.ui.editor().document(tab).unwrap().selection().anchor;
        remote_pointer(&mut remote, "press", area.x + 16, area.y, true);
        assert_eq!(
            remote.ui.editor().document(tab).unwrap().selection().anchor,
            anchor
        );
        remote_pointer(&mut remote, "release", 8_388_607, 8_388_607, false);
        assert!(remote.control_pointer.is_none());
    }

    #[test]
    fn scrollbar_native_and_remote_drags_preserve_text_and_directory_selection() {
        for profile in [Profile::Windows, Profile::Emacs] {
            for horizontal in [false, true] {
                for directory in [false, true] {
                    let fixture = DialogDirectory::new();
                    for row in 0..80 {
                        std::fs::write(
                            fixture.path(&format!("file{row:02}{}", "x".repeat(120))),
                            b"body",
                        )
                        .unwrap();
                    }
                    let (mut remote, _peer) = file_dialog_fixture();
                    let (mut native, _native_peer) = file_dialog_fixture();
                    for w in [&mut remote, &mut native] {
                        configure(w, 800, 600);
                        w.ui.dispatch(Event::Profile(profile)).unwrap();
                        if directory {
                            w.files
                                .as_mut()
                                .unwrap()
                                .initial_open(&mut w.ui, fixture.0.clone())
                                .unwrap();
                        } else {
                            w.ui.dispatch(Event::Load(
                                format!("{}\n", "x".repeat(150)).repeat(80).as_bytes(),
                            ))
                            .unwrap();
                            if horizontal {
                                w.ui.dispatch(Event::Wrap {
                                    tab: 2,
                                    revision: 0,
                                    enabled: false,
                                })
                                .unwrap();
                            }
                        }
                        let device = w.client.keyboard().unwrap();
                        w.event(message(device, 2, &[99, SURFACE])).unwrap();
                        pointer_enter(w);
                    }
                    let tab = remote.ui.editor().active().unwrap();
                    let before = format!("{:?}", remote.ui.editor().document(tab).unwrap());
                    let state = remote.ui.tab_view(tab).unwrap();
                    let bar = if horizontal {
                        remote
                            .ui
                            .geometry()
                            .horizontal_scrollbar(state.metrics.columns, 0)
                    } else {
                        remote.ui.geometry().scrollbar(state.metrics.rows, 0)
                    }
                    .unwrap();
                    for (phase, x, y) in [
                        ("press", bar.thumb.x + 2, bar.thumb.y + 2),
                        ("move", if horizontal { 600 } else { 50 }, 400),
                        ("release", if horizontal { 2000 } else { 50 }, 800),
                    ] {
                        remote_pointer(&mut remote, phase, x, y, false);
                        pointer_move(&mut native, x, y);
                        if phase != "move" {
                            pointer_button(&mut native, phase == "press");
                        }
                        assert_eq!(
                            remote.ui.tab_view(tab).unwrap().viewport,
                            native.ui.tab_view(tab).unwrap().viewport
                        );
                        for w in [&remote, &native] {
                            assert_eq!(w.ui.editor().active(), Some(tab));
                            assert_eq!(
                                format!("{:?}", w.ui.editor().document(tab).unwrap()),
                                before
                            );
                            assert!(!w.files.as_ref().unwrap().busy());
                        }
                    }
                    assert_eq!(
                        if horizontal {
                            remote.ui.tab_view(tab).unwrap().viewport.origin().column
                        } else {
                            remote.ui.tab_view(tab).unwrap().viewport.origin().row
                        },
                        if horizontal {
                            state.metrics.columns - remote.ui.geometry().grid().0
                        } else {
                            state.metrics.rows - remote.ui.geometry().grid().1
                        }
                    );
                    assert!(remote.control_pointer.is_none() && remote.ui.pointer_drag().is_none());
                    assert_eq!((remote.pointer.x, remote.pointer.y), (0, 0));
                    assert!(!remote.pointer.held && remote.activation_serial.is_none());
                }
            }
        }
    }

    #[test]
    fn horizontal_thumb_subpixel_release_does_not_round_up_into_a_drag() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.ui.dispatch(Event::Load("x".repeat(10000).as_bytes()))
            .unwrap();
        w.ui.dispatch(Event::Wrap {
            tab: 2,
            revision: 0,
            enabled: false,
        })
        .unwrap();
        w.ui.dispatch(Event::Scroll {
            tab: 2,
            revision: 0,
            rows: 0,
            columns: 137,
        })
        .unwrap();
        let bar = w.ui.geometry().horizontal_scrollbar(10001, 137).unwrap();
        let x = (bar.thumb.x as i32 + 2) * 256 + 128;
        let y = (bar.thumb.y as i32 + 2) * 256 + 128;
        for phase in [
            td_ui::editor::PointerPhase::Press,
            td_ui::editor::PointerPhase::Move,
            td_ui::editor::PointerPhase::Release,
        ] {
            w.decoded_pointer_action(phase, x, y, false).unwrap();
            assert_eq!(w.ui.tab_view(2).unwrap().viewport.origin().column, 137);
        }
    }

    #[test]
    fn remote_pointer_owns_only_its_drag_and_real_input_cancels_it() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.chord("a", false).unwrap();
        w.chord("b", false).unwrap();
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        pointer_move(&mut w, area.x, area.y);
        pointer_button(&mut w, true);
        remote_pointer(&mut w, "move", area.x + 16, area.y, false);
        assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 0..0);
        assert!(!w.pointer.held && w.ui.pointer_drag().is_none());
        for physical in ["pointer", "key", "semantic"] {
            remote_pointer(&mut w, "press", area.x, area.y, false);
            assert!(w.control_pointer.is_some());
            match physical {
                "pointer" => pointer_move(&mut w, area.x + 16, area.y),
                "key" => {
                    w.chord("Right", false).unwrap();
                }
                _ => {
                    let request =
                        crate::control::Request::parse(b"1\t0\tselect-range\t1\t2\t1\t1").unwrap();
                    assert_eq!(w.control_response(&request), "1\t0\tok\t");
                }
            }
            assert!(w.control_pointer.is_none());
            let selection = w.ui.editor().document(1).unwrap().selection();
            remote_pointer(&mut w, "move", area.x + 16, area.y, false);
            assert_eq!(w.ui.editor().document(1).unwrap().selection(), selection);
            assert!(w.ui.pointer_drag().is_none());
        }
    }

    #[test]
    fn remote_pointer_fences_and_counter_refusals_preserve_live_gestures() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        remote_pointer(&mut w, "press", area.x, area.y, false);
        let old = remote_pointer_request(&w, "move", area.x + 16, area.y, false);
        w.frames.invalidate(true);
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let before = w.control_response(&state);
        assert!(w
            .control_response(&old)
            .contains("\terror\tstale-revision\t"));
        assert_eq!(w.control_response(&state), before);
        assert!(w.control_pointer.is_some());
        w.ui.generation_for_test(u64::MAX);
        let request = remote_pointer_request(&w, "release", area.x, area.y, false);
        let before = w.control_response(&state);
        assert!(w
            .control_response(&request)
            .contains("\terror\texhausted\t"));
        assert_eq!(w.control_response(&state), before);
        assert!(w.control_pointer.is_some() && w.ui.pointer_drag().is_some());
    }

    #[test]
    fn remote_pointer_socket_selects_tabs_and_requires_token_answers_for_dirty_close() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.chord("a", false).unwrap();
        w.ui.dispatch(Event::New).unwrap();
        pointer_enter(&mut w);
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        let tab = w.ui.geometry().tab(0, 1, 2).unwrap();
        let command = format!(
            "1\t1\tpointer\t2\t0\t{}\tpress\t{}\t{}\t0",
            w.frames.input_generation().unwrap(),
            tab.x + 4,
            tab.y + 4
        );
        assert_eq!(job_request(&mut w, &peer, &socket, &command), "1\t1\tok\t");
        assert_eq!(w.ui.editor().active(), Some(1));
        assert!(w.control_pointer.is_none());
        let close = w.ui.geometry().tab_close(0, 0, 2).unwrap();
        let command = format!(
            "1\t2\tpointer\t1\t1\t{}\tpress\t{}\t{}\t0",
            w.frames.input_generation().unwrap(),
            close.x,
            close.y
        );
        assert_eq!(job_request(&mut w, &peer, &socket, &command), "1\t2\tok\t");
        let state = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        assert!(state.contains("\tpointer-ready=0\t"));
        assert!(state.contains("dialog=1,close-tab,question,1,1,cancel+discard+save"));
        let command = format!(
            "1\t3\tpointer\t1\t1\t{}\tpress\t{}\t{}\t0",
            w.frames.input_generation().unwrap(),
            close.x,
            close.y
        );
        assert!(job_request(&mut w, &peer, &socket, &command).contains("\terror\tunavailable\t"));
        assert_eq!(job_request(&mut w, &peer, &socket, "1\t0\tstate"), state);
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                "1\t4\tdialog-answer\t1\t1\t1\tcancel"
            ),
            "1\t4\tok\t"
        );
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "a");
        let tab = w.ui.geometry().tab(1, 0, 2).unwrap();
        remote_pointer(&mut w, "press", tab.x + 4, tab.y + 4, false);
        assert_eq!(w.ui.editor().active(), Some(2));
        let close = w.ui.geometry().tab_close(0, 1, 2).unwrap();
        let command = format!(
            "1\t5\tpointer\t2\t0\t{}\tpress\t{}\t{}\t0",
            w.frames.input_generation().unwrap(),
            close.x,
            close.y
        );
        assert_eq!(job_request(&mut w, &peer, &socket, &command), "1\t5\tok\t");
        assert_eq!(w.ui.editor().active(), Some(2));
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("dialog=2,close-tab,question,1,1,cancel+discard+save"));
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                "1\t6\tdialog-answer\t2\t1\t1\tcancel"
            ),
            "1\t6\tok\t"
        );
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "a");
        w.stop_control();
    }

    #[test]
    fn pointer_capability_loss_drops_remote_gesture_ownership() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        remote_pointer(&mut w, "press", area.x, area.y, false);
        assert!(w.control_pointer.is_some() && w.ui.pointer_drag().is_some());
        let seat = w.client.seat().unwrap();
        w.event(message(seat, 0, &[2])).unwrap();
        assert!(w.client.pointer().is_none());
        assert!(w.control_pointer.is_none() && w.ui.pointer_drag().is_none());
    }

    #[test]
    fn remote_pointer_menus_keep_copy_cut_physical_and_preserve_new_paste() {
        use crate::menu::Group;
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        pointer_enter(&mut w);
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        drain(&peer);
        for index in [2, 3, 4] {
            let header = w.ui.geometry().menu(Group::Edit.index()).unwrap();
            remote_pointer(&mut w, "press", header.x, header.y, false);
            let panel = w.menu.as_ref().unwrap().panel(w.ui.geometry()).unwrap();
            let (x, y) = (panel.x + 4, panel.y + index * 24 + 4);
            remote_pointer(&mut w, "move", x, y, false);
            assert_eq!(w.menu.as_ref().unwrap().selected().unwrap(), index as usize);
            remote_pointer(&mut w, "press", x, y, false);
            assert!(w.menu.is_none());
            assert!(w.client.source().is_none() && w.activation_serial.is_none());
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
            if index == 4 {
                assert!(w.clipboard.incoming.is_some());
                let (_, mut files) = drain(&peer);
                let mut writer = files.pop().unwrap();
                writer.write_all(b"menu paste").unwrap();
                drop(writer);
                w.tick(w.clock, true).unwrap();
                assert_eq!(
                    w.ui.editor().document(1).unwrap().text(),
                    "menu paste abc\n"
                );
            } else {
                assert!(w.notice.as_ref().unwrap().contains("physical"));
                assert!(drain(&peer).0.is_empty());
            }
        }
    }

    #[test]
    fn remote_pointer_refuses_unavailable_input_and_invalidated_drag_targets() {
        for guard in ["configure", "device", "enter", "serial", "closed", "modal"] {
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            pointer_enter(&mut w);
            match guard {
                "configure" => w.client.unconfigure(),
                "device" => {
                    let seat = w.client.seat().unwrap();
                    w.event(message(seat, 0, &[2])).unwrap();
                }
                "enter" => {
                    let pointer = w.client.pointer().unwrap();
                    w.event(message(pointer, 1, &[1, SURFACE])).unwrap();
                }
                "serial" => w.activation_serial = Some(11),
                "closed" => w.client.close(),
                _ => {
                    w.chord("C-f", false).unwrap();
                }
            }
            let request = remote_pointer_request(&w, "press", 100, 100, false);
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            let before = w.control_response(&state);
            assert!(w
                .control_response(&request)
                .contains("\terror\tunavailable\t"));
            assert_eq!(w.control_response(&state), before);
        }
        for guard in ["revision", "editor"] {
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            pointer_enter(&mut w);
            let area = w.ui.geometry().document();
            remote_pointer(&mut w, "press", area.x, area.y, false);
            if guard == "revision" {
                w.ui.dispatch(Event::Edit {
                    tab: 1,
                    revision: 0,
                    command: td_ui::editor_model::Command::Insert("x".into()),
                })
                .unwrap();
            } else {
                w.ui = Controller::default();
                w.ui.dispatch(Event::New).unwrap();
            }
            let request = remote_pointer_request(&w, "move", area.x + 16, area.y, false);
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            let before = w.control_response(&state);
            assert!(before.contains("\tpointer-drag=-\t"));
            let code = if guard == "revision" {
                "stale-revision"
            } else {
                "invalid-argument"
            };
            assert!(w
                .control_response(&request)
                .contains(&format!("\terror\t{code}\t")));
            assert_eq!(w.control_response(&state), before);
        }
    }

    #[test]
    fn remote_pointer_menu_transport_failure_latches_the_shared_fatal_boundary() {
        use crate::menu::Group;
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        pointer_enter(&mut w);
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        let header = w.ui.geometry().menu(Group::Edit.index()).unwrap();
        remote_pointer(&mut w, "press", header.x, header.y, false);
        let panel = w.menu.as_ref().unwrap().panel(w.ui.geometry()).unwrap();
        drain(&peer);
        drop(peer);
        let request = remote_pointer_request(&w, "press", panel.x + 4, panel.y + 4 * 24 + 4, false);
        assert!(w
            .control_response(&request)
            .contains("\terror\tunavailable\t"));
        assert!(w.end_turn(w.clock, false).is_err());
        let before = crate::control::state(&w.ui).unwrap();
        let later = remote_pointer_request(&w, "press", 100, 100, false);
        assert!(w
            .control_response(&later)
            .contains("\terror\tunavailable\t"));
        assert_eq!(crate::control::state(&w.ui).unwrap(), before);
        assert!(w.draw().is_err());
    }

    fn decoded_key_request(w: &Window, chord: &str) -> crate::control::Request {
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        crate::control::Request::parse(
            format!(
                "1\t9\tkey\t{tab}\t{revision}\t{}\t{}",
                w.frames.input_generation().unwrap(),
                crate::control::hex(chord.as_bytes())
            )
            .as_bytes(),
        )
        .unwrap()
    }

    fn decoded_key(w: &mut Window, chord: &str) {
        let request = decoded_key_request(w, chord);
        assert_eq!(w.control_response(&request), "1\t9\tok\t", "{chord}");
    }

    #[test]
    fn remote_input_context_survives_caret_blinks_but_not_native_menu_changes() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.ui.dispatch(Event::Focus(true)).unwrap();
        let old = decoded_key_request(&w, "x");
        let input = w.frames.input_generation().unwrap();
        let redraw = w.frames.generation().unwrap();
        for now in [500, 1000, 1500, 2000] {
            w.tick(now, false).unwrap();
            assert_eq!(w.frames.input_generation(), Ok(input));
        }
        assert_eq!(w.frames.generation(), Ok(redraw + 4));
        assert_eq!(w.control_response(&old), "1\t9\tok\t");
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "x");
        let old = decoded_key_request(&w, "Return");
        w.chord("F10", false).unwrap();
        assert!(w
            .control_response(&old)
            .contains("\terror\tstale-revision\t"));
        assert!(w.menu.is_some());
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "x");
    }

    #[test]
    fn remote_pointer_context_survives_blink_with_owned_drag_intact() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.ui.dispatch(Event::Load(b"abcd")).unwrap();
        w.ui.dispatch(Event::Focus(true)).unwrap();
        pointer_enter(&mut w);
        let area = w.ui.geometry().document();
        remote_pointer(&mut w, "press", area.x, area.y, false);
        let old = remote_pointer_request(&w, "move", area.x + 16, area.y, false);
        let input = w.frames.input_generation().unwrap();
        let redraw = w.frames.generation().unwrap();
        let owner = w
            .control_pointer
            .as_ref()
            .map(|point| (point.tab(), point.revision()));
        w.tick(500, false).unwrap();
        assert_eq!(w.frames.input_generation(), Ok(input));
        assert_eq!(w.frames.generation(), Ok(redraw + 1));
        assert_eq!(
            w.control_pointer
                .as_ref()
                .map(|point| (point.tab(), point.revision())),
            owner
        );
        w.ui.editor()
            .check_revision(w.control_pointer.as_ref().unwrap())
            .unwrap();
        assert_eq!(w.control_response(&old), "1\t8\tok\t");
        assert_eq!(w.ui.editor().document(2).unwrap().selection().caret, 2);
        assert!(w.control_pointer.is_some());
        assert!(!w.pointer.held && w.activation_serial.is_none());
    }

    #[test]
    fn clipboard_completion_is_not_caret_only_input_damage() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        drain(&peer);
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        decoded_key(&mut w, "C-v");
        let (_, mut files) = drain(&peer);
        let mut writer = files.pop().unwrap();
        let old = decoded_key_request(&w, "x");
        let input = w.frames.input_generation().unwrap();
        let redraw = w.frames.generation().unwrap();
        writer.write_all(b"pasted").unwrap();
        drop(writer);
        w.tick(500, true).unwrap();
        assert!(w.frames.input_generation().unwrap() > input);
        assert!(
            w.frames.generation().unwrap() - redraw > w.frames.input_generation().unwrap() - input
        );
        assert!(w
            .control_response(&old)
            .contains("\terror\tstale-revision\t"));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "pasted abc\n");
    }

    #[test]
    fn remote_keys_share_native_typing_prefixes_history_and_auto_fill() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut remote, _peer) = file_dialog_fixture();
            let (mut native, _native_peer) = file_dialog_fixture();
            for w in [&mut remote, &mut native] {
                configure(w, 800, 600);
                w.ui.dispatch(Event::Profile(profile)).unwrap();
                for command in [
                    td_ui::editor_model::Command::FillColumn(20),
                    td_ui::editor_model::Command::AutoFill(true),
                ] {
                    w.ui.dispatch(Event::Edit {
                        tab: 1,
                        revision: 0,
                        command,
                    })
                    .unwrap();
                }
            }
            for c in "one two three four five six é".chars() {
                let chord = c.to_string();
                decoded_key(&mut remote, &chord);
                native.chord(&chord, false).unwrap();
            }
            assert!(remote
                .ui
                .editor()
                .document(1)
                .unwrap()
                .text()
                .contains('\n'));
            let undo = if profile == Profile::Windows {
                "C-z"
            } else {
                "C-/"
            };
            decoded_key(&mut remote, undo);
            native.chord(undo, false).unwrap();
            for chord in ["Home", "S-Right", "Backspace"] {
                decoded_key(&mut remote, chord);
                native.chord(chord, false).unwrap();
            }
            let a = remote.ui.editor().document(1).unwrap();
            let b = native.ui.editor().document(1).unwrap();
            assert_eq!(a.text(), b.text());
            assert_eq!(a.selection(), b.selection());
            assert_eq!(a.history_depth(), b.history_depth());
            assert_eq!(a.revision(), b.revision());
            if profile == Profile::Emacs {
                decoded_key(&mut remote, "C-x");
                assert!(remote.ui.keys().pending());
                decoded_key(&mut remote, "C-f");
            } else {
                decoded_key(&mut remote, "C-o");
            }
            assert!(remote.prompt.is_some());
            assert!(remote.control_dialog_fields().contains("path-open,path,1,"));
        }
    }

    #[test]
    fn remote_keys_pin_native_generation_and_preserve_refused_input() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        decoded_key(&mut w, "a");
        let old = decoded_key_request(&w, "x");
        w.chord("Left", false).unwrap(); // Selection changed without a text revision.
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let before = w.control_response(&state);
        assert!(w
            .control_response(&old)
            .contains("\terror\tstale-revision\t"));
        assert_eq!(w.control_response(&state), before);
        let old_return = decoded_key_request(&w, "Return");
        decoded_key(&mut w, "F10");
        let before = w.control_response(&state);
        assert!(w
            .control_response(&old_return)
            .contains("\terror\tstale-revision\t"));
        assert_eq!(w.control_response(&state), before);
        assert_eq!(w.ui.editor().tabs().count(), 1);
        decoded_key(&mut w, "Escape");
        for (tab, revision, generation, expected) in [
            (1, 1, 0, "invalid-argument"),
            (9, 1, w.frames.input_generation().unwrap(), "missing-tab"),
            (1, 0, w.frames.input_generation().unwrap(), "stale-revision"),
        ] {
            let request = crate::control::Request::parse(
                format!("1\t9\tkey\t{tab}\t{revision}\t{generation}\t61").as_bytes(),
            )
            .unwrap();
            let before = w.control_response(&state);
            assert!(w
                .control_response(&request)
                .contains(&format!("\terror\t{expected}\t")));
            assert_eq!(w.control_response(&state), before);
        }
        let mut oversized = decoded_key_request(&w, "x");
        if let crate::control::Operation::Key { chord, .. } = &mut oversized.operation {
            *chord = "a".repeat(33);
        }
        let before = w.control_response(&state);
        assert!(w.control_response(&oversized).contains("\terror\tlimit\t"));
        assert_eq!(w.control_response(&state), before);
        w.ui.generation_for_test(u64::MAX);
        let request = decoded_key_request(&w, "x");
        let before = w.control_response(&state);
        assert!(w
            .control_response(&request)
            .contains("\terror\texhausted\t"));
        assert_eq!(w.control_response(&state), before);
    }

    #[test]
    fn remote_keys_drive_ui_prompts_but_cannot_answer_file_or_discard_dialogs() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        for chord in ["a", "Return", "b", "C-Home", "C-f", "b", "Return", "Escape"] {
            decoded_key(&mut w, chord);
        }
        assert_eq!(w.ui.editor().document(1).unwrap().selection().range(), 2..3);
        for chord in ["F6", "1", "Return"] {
            decoded_key(&mut w, chord);
        }
        assert_eq!(w.ui.editor().document(1).unwrap().selection().caret, 0);
        for chord in ["C-h", "C-u", "a", "Tab", "x", "M-a", "Escape"] {
            decoded_key(&mut w, chord);
        }
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "x\nb");
        w.ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        for chord in [
            "M-x", "g", "o", "t", "o", "-", "l", "i", "n", "e", "Return", "2", "Return",
        ] {
            decoded_key(&mut w, chord);
        }
        assert_eq!(w.ui.editor().document(1).unwrap().selection().caret, 2);
        w.ui.dispatch(Event::Profile(Profile::Windows)).unwrap();
        for starter in ["C-s", "C-w"] {
            decoded_key(&mut w, starter);
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            let before = w.control_response(&state);
            for chord in ["Return", "C-d", "C-s", "Escape"] {
                let request = decoded_key_request(&w, chord);
                assert!(w
                    .control_response(&request)
                    .contains("\terror\tunavailable\t"));
                assert_eq!(w.control_response(&state), before);
            }
            let answer = crate::control::Request::parse(
                format!("1\t1\tdialog-answer\t{}\t1\t4\tcancel", w.last_dialog_id).as_bytes(),
            )
            .unwrap();
            assert_eq!(w.control_response(&answer), "1\t1\tok\t");
        }
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "x\nb");
    }

    #[test]
    fn remote_keys_require_real_input_readiness_and_never_borrow_a_press_serial() {
        for guard in [
            "configure",
            "device",
            "map",
            "focus",
            "synchronized",
            "serial",
            "closed",
        ] {
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            match guard {
                "configure" => w.client.unconfigure(),
                "device" => {
                    let seat = w.client.seat().unwrap();
                    w.event(message(seat, 0, &[1])).unwrap();
                }
                "map" => w.client.input_mut().map = None,
                "focus" => w.client.input_mut().focused = false,
                "synchronized" => w.client.input_mut().synchronized = false,
                "serial" => w.activation_serial = Some(12),
                "closed" => w.client.close(),
                _ => panic!("unknown guard"),
            }
            let request = decoded_key_request(&w, "a");
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            let before = w.control_response(&state);
            assert!(w
                .control_response(&request)
                .contains("\terror\tunavailable\t"));
            assert_eq!(w.control_response(&state), before);
            assert_eq!(
                w.activation_serial,
                if guard == "serial" { Some(12) } else { None }
            );
        }
    }

    #[test]
    fn remote_key_socket_admission_connects_to_token_bound_save_without_retries() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let destination = directory.path("saved");
        let (mut w, peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.ui.dispatch(Event::Focus(true)).unwrap();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        let state = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        assert!(state.contains("\tkey-ready=1\t"));
        let generation = state
            .split('\t')
            .find_map(|field| field.strip_prefix("input-generation="))
            .unwrap();
        let command = format!("1\t1\tkey\t1\t0\t{generation}\t78");
        let redraw = w.frames.generation().unwrap();
        for now in [500, 1000, 1500] {
            w.tick(now, false).unwrap();
        }
        assert_eq!(w.frames.generation(), Ok(redraw + 3));
        assert_eq!(job_request(&mut w, &peer, &socket, &command), "1\t1\tok\t");
        assert!(job_request(&mut w, &peer, &socket, &command).contains("\terror\tstale-revision\t"));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "x");
        let generation = w.frames.input_generation().unwrap();
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                &format!("1\t2\tkey\t1\t1\t{generation}\t432d73")
            ),
            "1\t2\tok\t"
        );
        let state = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        assert!(state.contains("\tkey-ready=0\t"));
        assert!(state.contains("dialog=1,path-save-as,path,1,1,cancel+path"));
        let answer = format!(
            "1\t3\tdialog-answer\t1\t1\t1\tpath\t{}",
            crate::control::hex(destination.as_os_str().as_encoded_bytes())
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, &answer),
            "1\t3\tpending\t1"
        );
        finish_file(&mut w);
        assert_eq!(std::fs::read(&destination).unwrap(), b"x");
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=1,save-as,1,1,0,complete,-"));
        decoded_key(&mut w, "y");
        decoded_key(&mut w, "C-s"); // Native Save, no remote job ID.
        finish_file(&mut w);
        assert_eq!(std::fs::read(destination).unwrap(), b"xy");
        assert!(control_jobs_fields(&w.control_jobs)
            .unwrap()
            .starts_with("job-last=1\t"));
        w.stop_control();
    }

    #[test]
    fn remote_keys_cancel_prior_input_but_preserve_new_paste_and_physical_clipboard_authority() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        drain(&peer);
        for chord in ["C-c", "C-x"] {
            decoded_key(&mut w, chord);
            assert!(w.client.source().is_none());
            assert!(w.activation_serial.is_none());
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
            assert!(w.notice.as_ref().unwrap().contains("physical"));
            assert!(drain(&peer).0.is_empty());
        }
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        decoded_key(&mut w, "C-v");
        let (_, mut files) = drain(&peer);
        let mut writer = files.pop().unwrap();
        assert!(w.clipboard.incoming.is_some());
        writer.write_all(b"pasted").unwrap();
        drop(writer);
        w.tick(w.clock, true).unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "pasted abc\n");
        decoded_key(&mut w, "C-v");
        let (_, _writer) = drain(&peer);
        w.client.input_mut().key(106, true).unwrap();
        w.client.arm(106, w.clock);
        let old = decoded_key_request(&w, "x");
        w.frames.invalidate(true);
        assert!(w
            .control_response(&old)
            .contains("\terror\tstale-revision\t"));
        assert!(w.clipboard.incoming.is_some());
        decoded_key(&mut w, "Left");
        assert!(w.clipboard.incoming.is_none());
        assert!(w.client.repeat(w.clock + 1000).unwrap().is_none());
    }

    #[test]
    fn remote_key_transport_failure_stops_native_dispatch_and_drawing() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        drain(&peer);
        drop(peer);
        let request = decoded_key_request(&w, "C-v");
        assert!(w
            .control_response(&request)
            .contains("\terror\tunavailable\t"));
        assert!(w.end_turn(w.clock, false).is_err());
        let before = crate::control::state(&w.ui).unwrap();
        let later = decoded_key_request(&w, "x");
        assert!(w
            .control_response(&later)
            .contains("\terror\tunavailable\t"));
        assert_eq!(crate::control::state(&w.ui).unwrap(), before);
        assert!(w.draw().is_err());
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "é abc\n");
    }

    #[test]
    fn native_read_only_state_names_modal_state_without_mutating_it() {
        let (mut w, _peer) = file_dialog_fixture();
        let query = crate::control::Request {
            id: 77,
            operation: crate::control::Operation::State,
        };
        let before = query.response(&w.ui);
        let generation = w.frames.generation().unwrap();
        let input = w.frames.input_generation().unwrap();
        let response = w.control_response(&query);
        assert_eq!(
            response,
            format!(
                "{before}\tadapter=native-prompt-answer\tkey-ready=0\tpointer-ready=0\twheel-ready=0\tpointer-drag=-\tnative=0,1,0,0\tmodal=0,0,0,0,0,0,0,0,0\tspelling=-,0\tjob-last=0\tdialog-last=0\tdialog=-\tinput-generation={input}\twindow-generation={generation}\tframe-submitted=-\tframe-completed=-"
            )
        );
        assert_eq!(query.response(&w.ui), before);
        w.chord("C-f", false).unwrap();
        assert!(w.search.is_some());
        let before = query.response(&w.ui);
        let response = w.control_response(&query);
        assert!(response.contains("\tmodal=0,0,0,0,0,1,0,0,0\t"));
        assert!(w.search.is_some());
        assert_eq!(query.response(&w.ui), before);
        w.chord("Escape", false).unwrap();
        assert!(w.search.is_none());
        // Poison the last group after the controller and native fields fit.
        w.frames = crate::control_frame::Frames::new(core::num::NonZeroU64::MAX);
        w.frames.invalidate(true);
        let storage = String::with_capacity(response.len() + 1024);
        let ptr = storage.as_ptr();
        let refused = query.answer(storage, |out| w.native_state(out));
        assert_eq!(refused.as_ptr(), ptr);
        assert_eq!(
            refused,
            crate::control::Refusal {
                id: 77,
                error: crate::Error::Exhausted
            }
            .response()
        );
    }

    #[test]
    fn native_read_only_text_preserves_revision_checks_across_edit_and_undo() {
        let (mut w, _peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        let query = crate::control::Request {
            id: 78,
            operation: crate::control::Operation::Text {
                tab,
                revision,
                offset: 0,
                limit: 4,
            },
        };
        assert_eq!(w.control_response(&query), query.response(&w.ui));
        assert!(w.control_response(&query).ends_with("\t61"));
        w.chord("b", false).unwrap();
        assert!(w
            .control_response(&query)
            .contains("\terror\tstale-revision\t"));
        w.chord("C-z", false).unwrap();
        assert!(w
            .control_response(&query)
            .contains("\terror\tstale-revision\t"));
    }

    fn control_client(path: &Path, payload: &[u8]) -> UnixStream {
        let mut client = UnixStream::connect(path).unwrap();
        client
            .write_all(&crate::control::frame(payload).unwrap())
            .unwrap();
        client.set_nonblocking(true).unwrap();
        client
    }

    fn control_answer(w: &mut Window, client: &mut UnixStream, peer: &UnixStream) -> String {
        control_answer_pump(w, client, peer, true)
    }

    fn control_answer_pump(
        w: &mut Window,
        client: &mut UnixStream,
        peer: &UnixStream,
        advance_turn: bool,
    ) -> String {
        drain(peer);
        let deadline = Instant::now() + crate::test_wait::LIVENESS;
        let mut decoder = crate::control::Decoder::default();
        let mut bytes = [0; 4096];
        loop {
            assert!(Instant::now() < deadline, "native control response timeout");
            if advance_turn {
                w.end_turn(w.clock, false).unwrap();
            } else {
                w.control_tick();
            }
            match client.read(&mut bytes) {
                Ok(0) => return String::from_utf8(decoder.finish().unwrap()).unwrap(),
                Ok(count) => decoder.push(&bytes[..count]).unwrap(),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("native control read: {error}"),
            }
        }
    }

    fn job_request(
        w: &mut Window,
        peer: &UnixStream,
        path: &std::path::Path,
        payload: &str,
    ) -> String {
        let mut client = control_client(path, payload.as_bytes());
        control_answer_pump(w, &mut client, peer, false) // Explicitly withhold background steps.
    }

    #[test]
    fn deletion_protects_open_directories_and_reports_partial_worker_results() {
        let dir = DialogDirectory::new();
        std::fs::create_dir(dir.path("child")).unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        for path in [dir.path("child"), dir.0.clone()] {
            w.files.as_mut().unwrap().open(path).unwrap();
            finish_file(&mut w);
        }
        w.chord("d", false).unwrap();
        w.chord("x", false).unwrap();
        w.prompt.as_mut().unwrap().text.set_text("DELETE").unwrap();
        w.path_chord("Return", false);
        assert!(!w.files.as_ref().unwrap().busy());
        assert!(w.control_file_job.is_none());
        assert!(w.notice.as_ref().unwrap().contains("open directory"));
        assert!(dir.path("child").is_dir());
        assert!(control_jobs_fields(&w.control_jobs)
            .unwrap()
            .contains("job=1,delete,3,1,0,error,unavailable"));

        let dir = DialogDirectory::new();
        let mut browse = dir.0.clone();
        for _ in 0..4 {
            browse.push("p".repeat(180));
            std::fs::create_dir(&browse).unwrap();
        }
        for name in ["a", "z"] {
            std::fs::write(browse.join(name), b"disk").unwrap();
        }
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.files.as_mut().unwrap().open(browse.clone()).unwrap();
        finish_file(&mut w);
        w.chord("d", false).unwrap();
        w.chord("d", false).unwrap();
        w.chord("x", false).unwrap();
        std::fs::write(browse.join("z"), b"changed").unwrap();
        w.control_path_answer(
            w.last_dialog_id,
            Target {
                tab: 2,
                revision: 2,
            },
            &crate::control::DialogAnswer::Path("DELETE".into()),
        )
        .unwrap();
        finish_file(&mut w);
        assert!(!browse.join("a").exists());
        assert_eq!(std::fs::read(browse.join("z")).unwrap(), b"changed");
        assert!(w.notice.as_ref().unwrap().contains("Removed 1/2"));
        assert!(w
            .notice
            .as_ref()
            .unwrap()
            .contains("directory entry changed"));
        assert!(w.notice.as_ref().unwrap().contains("entry 2/2"));
        assert!(w.notice.as_ref().unwrap().contains("name \"z\""));
        assert!(control_jobs_fields(&w.control_jobs)
            .unwrap()
            .contains("job=1,delete,2,2,0,error,unavailable"));
        let doc = w.ui.editor().document(2).unwrap();
        assert_eq!(doc.revision(), 3);
        assert!(doc.text().starts_with("  "));
        assert_eq!(w.files.as_ref().unwrap().directory(2).unwrap().marked(), 0);
    }

    #[test]
    fn deletion_maximum_review_fits_minimum_window_and_clamps_resized_pages() {
        use std::os::unix::ffi::OsStringExt;
        let stamp = crate::files::Stamp::read(&std::fs::metadata(".").unwrap());
        let mut raw = vec![b'/'];
        raw.extend(std::iter::repeat_n(0xff, 4088));
        let parent = PathBuf::from(std::ffi::OsString::from_vec(raw));
        let sources = (0..64)
            .map(|i| {
                crate::files::RenameSource::observed(
                    parent.join(format!("{i:02}")),
                    (0, 0),
                    stamp.clone(),
                )
            })
            .collect();
        let mut review = DeletePrompt {
            plan: crate::files::DeletePlan::new(sources).unwrap(),
            page: 1000,
        };
        let notice = review.notice("DELETE", 32);
        assert_eq!(notice.lines().count(), 6);
        assert!(
            notice.lines().all(|line| line.chars().count() <= 32),
            "{notice}"
        );
        let narrow_last = review.lines(32, 0).last();
        let wide_last = review.lines(64, 0).last();
        review.page = narrow_last;
        review.page(true, 64);
        assert_eq!(review.page, wide_last - 1);
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 272, 168);
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        let identity = PathIdentity {
            id: 1,
            point: w.ui.editor().revision_point(tab, revision).unwrap(),
        };
        assert!(w.ask_path(PathAction::Delete(review), Some(identity)));
        for chord in ["D", "E", "L", "E", "T", "E"] {
            w.path_chord(chord, false);
        }
        w.sync_prompt_layout().unwrap();
        assert!(w.deletion_question_visible());
        assert_eq!(w.ui.geometry().prompt_rows(), 6);
        assert!(w
            .path_notice()
            .unwrap()
            .lines()
            .all(|line| line.chars().count() <= 32));
        let request = crate::control::Request::parse(b"1\t42\tprompt-state").unwrap();
        let state = w.control_response(&request);
        assert!(state.starts_with("1\t42\tok\t"));
        assert_eq!(state.matches("\tdelete-entry=").count(), 64);
        assert!(state.len() < 1024 * 1024 - 100);
    }

    #[test]
    fn deletion_marks_are_bounded_sorted_and_paged_without_truncating_paths() {
        let dir = DialogDirectory::new();
        for i in 0..65 {
            std::fs::write(dir.path(&format!("{i:02}-{}", "x".repeat(180))), b"disk").unwrap();
        }
        let mut snapshot = crate::directory::read(&dir.0).unwrap().unwrap();
        for i in 0..64 {
            snapshot.mark(i, true).unwrap();
        }
        assert_eq!(snapshot.marked(), 64);
        assert!(snapshot.mark(64, true).is_err());
        snapshot
            .arrange(crate::directory::Sort::Name, true)
            .unwrap();
        assert_eq!(snapshot.marked(), 64);
        assert!(snapshot.text.lines().next().unwrap().starts_with("  "));
        let review = DeletePrompt {
            plan: crate::files::DeletePlan::new(vec![
                snapshot.rename_source(1).unwrap(),
                snapshot.rename_source(2).unwrap(),
            ])
            .unwrap(),
            page: 0,
        };
        let expected: String = review
            .plan
            .paths()
            .enumerate()
            .map(|(i, path)| {
                let escaped: String = path
                    .as_os_str()
                    .as_encoded_bytes()
                    .iter()
                    .flat_map(|b| std::ascii::escape_default(*b))
                    .map(char::from)
                    .collect();
                format!("{}: {escaped}", i + 1)
            })
            .collect();
        for columns in [1, 16, 32, 64] {
            let total = review.lines(columns, 0).total;
            let mut actual = String::new();
            for page in 0..total.div_ceil(2) {
                let lines = review.lines(columns, page);
                assert!(lines.lines().count() <= 2);
                for line in lines.lines() {
                    assert!(line.len() <= columns);
                    actual.push_str(line);
                }
            }
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn directory_deletion_requires_exact_live_confirmation_in_both_profiles() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let dir = DialogDirectory::new();
            std::fs::write(dir.path("file"), b"disk").unwrap();
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.files.as_mut().unwrap().open(dir.0.clone()).unwrap();
            finish_file(&mut w);
            w.chord("d", true).unwrap();
            assert_eq!(w.files.as_ref().unwrap().directory(2).unwrap().marked(), 0);
            w.chord("d", false).unwrap();
            assert!(w.ui.editor().document(2).unwrap().text().starts_with("D "));
            w.chord("u", false).unwrap();
            assert_eq!(w.files.as_ref().unwrap().directory(2).unwrap().marked(), 0);
            w.chord("d", false).unwrap();
            let revision = w.ui.editor().document(2).unwrap().revision();
            w.chord("x", false).unwrap();
            let id = w.last_dialog_id;
            assert!(w.control_dialog_fields().contains("path-delete"));
            assert!(w.path_notice().unwrap().contains("NO UNDO"));
            assert!(w.path_notice().unwrap().lines().count() <= 6);
            let target = Target { tab: 2, revision };
            assert_eq!(
                w.control_path_answer(
                    id + 1,
                    target,
                    &crate::control::DialogAnswer::Path("DELETE".into())
                )
                .err(),
                Some(crate::Error::InvalidArgument)
            );
            assert_eq!(
                w.control_path_answer(
                    id,
                    Target {
                        tab: 2,
                        revision: revision - 1
                    },
                    &crate::control::DialogAnswer::Path("DELETE".into())
                )
                .err(),
                Some(crate::Error::StaleRevision)
            );
            assert_eq!(
                w.control_path_answer(
                    id,
                    target,
                    &crate::control::DialogAnswer::Path("yes".into())
                )
                .err(),
                Some(crate::Error::InvalidArgument)
            );
            assert!(w.prompt.is_some());
            w.control_path_answer(id, target, &crate::control::DialogAnswer::Cancel)
                .unwrap();
            assert_eq!(std::fs::read(dir.path("file")).unwrap(), b"disk");
            w.chord("x", false).unwrap();
            assert_ne!(id, w.last_dialog_id);
            for key in ["D", "E", "L", "E", "T", "E"] {
                w.path_chord(key, false);
            }
            w.path_chord("Return", true);
            assert!(w.prompt.is_some());
            configure(&mut w, 200, 100);
            w.path_chord("Return", false);
            assert!(w.prompt.is_some());
            assert_eq!(std::fs::read(dir.path("file")).unwrap(), b"disk");
            configure(&mut w, 800, 600);
            w.path_chord("Return", false);
            assert!(w.prompt.is_none());
            finish_file(&mut w);
            assert!(!dir.path("file").exists());
            assert!(control_jobs_fields(&w.control_jobs)
                .unwrap()
                .contains(&format!("job=1,delete,2,{revision},0,complete,-")));
            assert_eq!(w.files.as_ref().unwrap().directory(2).unwrap().marked(), 0);
        }
    }

    #[test]
    fn file_copy_prompt_fences_cancel_repeat_and_native_submission() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let dir = DialogDirectory::new();
            std::fs::write(dir.path("source"), b"disk").unwrap();
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.files.as_mut().unwrap().open(dir.0.clone()).unwrap();
            finish_file(&mut w);
            w.chord("C", true).unwrap();
            assert!(w.prompt.is_none());
            w.chord("C", false).unwrap();
            let id = w.last_dialog_id;
            assert!(w.control_dialog_fields().contains("path-copy"));
            assert!(w.path_notice().unwrap().contains("on-disk file"));
            w.path_chord("n", false);
            w.path_chord("Tab", false);
            finish_completion(&mut w);
            let answer = crate::control::DialogAnswer::Path("copy".into());
            assert_eq!(
                w.control_path_answer(
                    id + 1,
                    Target {
                        tab: 2,
                        revision: 0
                    },
                    &answer
                )
                .err(),
                Some(crate::Error::InvalidArgument)
            );
            assert_eq!(
                w.control_path_answer(
                    id,
                    Target {
                        tab: 2,
                        revision: 1
                    },
                    &answer
                )
                .err(),
                Some(crate::Error::StaleRevision)
            );
            w.control_path_answer(
                id,
                Target {
                    tab: 2,
                    revision: 0,
                },
                &crate::control::DialogAnswer::Cancel,
            )
            .unwrap();
            assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
            w.chord("C", false).unwrap();
            assert_ne!(id, w.last_dialog_id);
            w.path_chord("n", false);
            w.path_chord("Return", true);
            assert!(w.prompt.is_some());
            for invalid in [".", "..", "a/"] {
                w.prompt.as_mut().unwrap().text.set_text(invalid).unwrap();
                w.path_chord("Return", false);
                assert_eq!(w.prompt.as_ref().unwrap().text.text(), invalid);
                assert!(!w.files.as_ref().unwrap().busy());
                assert!(w.control_file_job.is_none());
                assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
            }
            w.prompt.as_mut().unwrap().text.set_text("n").unwrap();
            w.control_file_job = Some(ControlFile::Copy(99));
            w.path_chord("Return", false);
            assert_eq!(w.prompt.as_ref().unwrap().text.text(), "n");
            assert_eq!(
                w.prompt.as_ref().unwrap().identity.as_ref().unwrap().id,
                w.last_dialog_id
            );
            assert!(!dir.path("n").exists());
            w.control_file_job = None;
            w.path_chord("Return", false);
            assert!(w.prompt.is_none());
            finish_file(&mut w);
            assert!(control_jobs_fields(&w.control_jobs)
                .unwrap()
                .contains("job=1,copy,2,0,0,complete,-"));
            assert_eq!(std::fs::read(dir.path("n")).unwrap(), b"disk");
            assert_eq!(std::fs::read(dir.path("source")).unwrap(), b"disk");
            w.chord("C", false).unwrap();
            w.prompt.as_mut().unwrap().text.set_text("n").unwrap();
            w.path_chord("Return", false);
            finish_file(&mut w);
            assert!(control_jobs_fields(&w.control_jobs)
                .unwrap()
                .contains("job=2,copy,2,1,0,error,unavailable"));
            assert_eq!(w.ui.editor().document(2).unwrap().revision(), 1);
        }
    }

    #[test]
    fn file_copy_nonregular_selection_and_invalid_names_do_not_start_io() {
        let dir = DialogDirectory::new();
        std::fs::create_dir(dir.path("child")).unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(dir.0.clone()).unwrap();
        finish_file(&mut w);
        w.chord("C", false).unwrap();
        assert!(w.prompt.is_none());
        assert!(w.notice.as_ref().unwrap().contains("Select a regular file"));
        std::fs::write(dir.path("file"), b"disk").unwrap();
        w.chord("g", false).unwrap();
        finish_file(&mut w);
        w.chord("Down", false).unwrap();
        for name in ["", ".", "..", "/", "a/", "nul\0name"] {
            w.chord("C", false).unwrap();
            let id = w.last_dialog_id;
            w.control_path_answer(
                id,
                Target {
                    tab: 2,
                    revision: 1,
                },
                &crate::control::DialogAnswer::Path(name.into()),
            )
            .unwrap();
            assert!(w.notice.as_ref().unwrap().contains("new filename"));
            assert!(!w.files.as_ref().unwrap().busy());
            assert!(w.control_file_job.is_none());
            assert!(control_jobs_fields(&w.control_jobs)
                .unwrap()
                .contains(&format!("job={id},copy,2,1,0,error,unavailable")));
        }
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 2);
    }

    #[test]
    fn mkdir_prompt_fences_cancel_repeat_and_native_submission() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let dir = DialogDirectory::new();
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.files.as_mut().unwrap().open(dir.0.clone()).unwrap();
            finish_file(&mut w);
            w.chord("+", true).unwrap();
            assert!(w.prompt.is_none());
            w.chord("+", false).unwrap();
            let id = w.last_dialog_id;
            assert!(w.control_dialog_fields().contains("path-mkdir"));
            w.path_chord("n", false);
            w.path_chord("Tab", false);
            assert!(w.path_completion.is_none());
            assert_eq!(w.prompt.as_ref().unwrap().text.text(), "n");
            let answer = crate::control::DialogAnswer::Path("child".into());
            assert_eq!(
                w.control_path_answer(
                    id,
                    Target {
                        tab: 2,
                        revision: 1
                    },
                    &answer
                )
                .err(),
                Some(crate::Error::StaleRevision)
            );
            assert_eq!(
                w.control_path_answer(
                    id + 1,
                    Target {
                        tab: 2,
                        revision: 0
                    },
                    &answer
                )
                .err(),
                Some(crate::Error::InvalidArgument)
            );
            w.control_path_answer(
                id,
                Target {
                    tab: 2,
                    revision: 0,
                },
                &crate::control::DialogAnswer::Cancel,
            )
            .unwrap();
            assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
            w.chord("+", false).unwrap();
            assert_ne!(w.last_dialog_id, id);
            w.path_chord("Return", false);
            assert!(w.prompt.is_some());
            w.path_chord("n", false);
            w.path_chord("Return", true);
            assert!(w.prompt.is_some());
            w.path_chord("Return", false);
            assert!(w.prompt.is_none());
            finish_file(&mut w);
            assert!(dir.path("n").is_dir());
            assert!(control_jobs_fields(&w.control_jobs)
                .unwrap()
                .contains("job=1,mkdir,2,0,0,complete,-"));
            assert!(w.ui.editor().document(2).unwrap().text().ends_with(" n/"));
            w.chord("+", false).unwrap();
            w.path_chord("n", false);
            w.path_chord("Return", false);
            finish_file(&mut w);
            assert!(control_jobs_fields(&w.control_jobs)
                .unwrap()
                .contains("job=2,mkdir,2,1,0,error,unavailable"));
            assert_eq!(w.ui.editor().document(2).unwrap().revision(), 1);
            assert!(w.notice.as_ref().unwrap().contains("never replaces"));
        }
    }

    #[test]
    fn mkdir_invalid_names_refuse_before_reservation_checks_or_io() {
        let dir = DialogDirectory::new();
        let (mut w, _peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(dir.0.clone()).unwrap();
        finish_file(&mut w);
        for name in ["", ".", "..", "/", "/absolute", "a/b", "zero\0byte"] {
            w.chord("+", false).unwrap();
            let id = w.last_dialog_id;
            w.control_path_answer(
                id,
                Target {
                    tab: 2,
                    revision: 0,
                },
                &crate::control::DialogAnswer::Path(name.into()),
            )
            .unwrap();
            assert!(w
                .notice
                .as_ref()
                .unwrap()
                .contains("new basename, not a path"));
            assert!(w.prompt.is_none());
            assert!(!w.files.as_ref().unwrap().busy());
            assert!(w.control_file_job.is_none());
            assert!(control_jobs_fields(&w.control_jobs)
                .unwrap()
                .contains(&format!("job={id},mkdir,2,0,0,error,unavailable")));
        }
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[test]
    fn mkdir_immediate_refusal_does_not_claim_a_pending_job() {
        let dir = DialogDirectory::new();
        std::fs::create_dir(dir.path("child")).unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        for path in [dir.path("child"), dir.0.clone()] {
            w.files.as_mut().unwrap().open(path).unwrap();
            finish_file(&mut w);
        }
        w.chord("+", false).unwrap();
        w.prompt.as_mut().unwrap().text.set_text("child").unwrap();
        w.path_chord("Return", false);
        assert!(!w.files.as_ref().unwrap().busy());
        assert!(w.control_file_job.is_none());
        assert!(control_jobs_fields(&w.control_jobs)
            .unwrap()
            .contains("job=1,mkdir,3,0,0,error,unavailable"));
        assert!(w.notice.as_ref().unwrap().contains("open directory tab"));
    }

    #[test]
    fn rename_native_invalid_destination_retains_prompt_without_a_job() {
        let dir = DialogDirectory::new();
        std::fs::create_dir(dir.path("child")).unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        for path in [dir.path("child"), dir.0.clone()] {
            w.files.as_mut().unwrap().open(path).unwrap();
            finish_file(&mut w);
        }
        w.chord("R", false).unwrap();
        w.prompt
            .as_mut()
            .unwrap()
            .text
            .set_text(&"x".repeat(4096))
            .unwrap();
        w.path_chord("Return", false);
        assert!(!w.files.as_ref().unwrap().busy());
        assert!(w.control_file_job.is_none());
        assert_eq!(w.prompt.as_ref().unwrap().text.text(), "x".repeat(4096));
        assert!(w.notice.as_ref().unwrap().starts_with("Rename refused:"));
        assert!(!w.notice.as_ref().unwrap().contains("pending"));
        assert!(!control_jobs_fields(&w.control_jobs)
            .unwrap()
            .contains("job="));
        assert!(dir.path("child").is_dir());
    }

    #[test]
    fn rename_prompt_fences_cancel_repeat_and_native_submission() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let dir = DialogDirectory::new();
            std::fs::write(dir.path("old"), b"disk").unwrap();
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.files.as_mut().unwrap().open(dir.0.clone()).unwrap();
            finish_file(&mut w);
            w.chord("R", true).unwrap();
            assert!(w.prompt.is_none());
            w.chord("R", false).unwrap();
            let id = w.last_dialog_id;
            w.path_chord("n", false);
            w.path_chord("Tab", false);
            finish_completion(&mut w);
            assert_eq!(
                w.control_path_answer(
                    id,
                    Target {
                        tab: 2,
                        revision: 1
                    },
                    &crate::control::DialogAnswer::Cancel
                )
                .err(),
                Some(crate::Error::StaleRevision)
            );
            assert_eq!(
                w.control_path_answer(
                    id + 1,
                    Target {
                        tab: 2,
                        revision: 0
                    },
                    &crate::control::DialogAnswer::Cancel
                )
                .err(),
                Some(crate::Error::InvalidArgument)
            );
            w.control_path_answer(
                id,
                Target {
                    tab: 2,
                    revision: 0,
                },
                &crate::control::DialogAnswer::Cancel,
            )
            .unwrap();
            assert_eq!(std::fs::read(dir.path("old")).unwrap(), b"disk");
            w.chord("R", false).unwrap();
            assert_ne!(id, w.last_dialog_id);
            w.path_chord("n", false);
            w.path_chord("Return", true);
            assert!(w.prompt.is_some());
            for invalid in ["", ".", "..", "a/"] {
                w.prompt.as_mut().unwrap().text.set_text(invalid).unwrap();
                w.path_chord("Return", false);
                assert_eq!(w.prompt.as_ref().unwrap().text.text(), invalid);
                assert!(!w.files.as_ref().unwrap().busy());
                assert!(!control_jobs_fields(&w.control_jobs)
                    .unwrap()
                    .contains("job="));
            }
            w.prompt.as_mut().unwrap().text.set_text("n").unwrap();
            w.control_file_job = Some(ControlFile::Rename(99));
            w.path_chord("Return", false);
            assert_eq!(w.prompt.as_ref().unwrap().text.text(), "n");
            assert_eq!(
                w.prompt.as_ref().unwrap().identity.as_ref().unwrap().id,
                w.last_dialog_id
            );
            assert!(!dir.path("n").exists());
            w.control_file_job = None;
            w.path_chord("Return", false);
            assert!(w.prompt.is_none());
            finish_file(&mut w);
            assert!(control_jobs_fields(&w.control_jobs)
                .unwrap()
                .contains("job=1,rename,2,0,0,complete,-"));
            assert!(!dir.path("old").exists());
            assert_eq!(std::fs::read(dir.path("n")).unwrap(), b"disk");
        }
    }

    #[test]
    fn remote_save_jobs_recheck_queued_revisions_and_report_exact_snapshot_outcomes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let file = directory.path("draft");
        let destination = directory
            .0
            .join(std::ffi::OsString::from_vec(b"saved-\xff".to_vec()));
        std::fs::write(&file, b"disk").unwrap();
        let (mut w, peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(file.clone()).unwrap();
        finish_file(&mut w);
        w.chord("a", false).unwrap();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t1\tsave\t2\t1"),
            "1\t1\tpending\t1"
        );
        let before = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        assert!(before.contains("job=1,save,2,1,0,pending,-"));
        for command in [
            "save\t2\t1",
            "save-as\t2\t1\t61",
            "open\t61",
            "quit",
            "close-tab\t2\t1",
        ] {
            assert!(
                job_request(&mut w, &peer, &socket, &format!("1\t2\t{command}"))
                    .contains("\terror\tunavailable\t")
            );
            assert_eq!(job_request(&mut w, &peer, &socket, "1\t0\tstate"), before);
        }
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t3\tinsert\t2\t1\t1\t1\t62"),
            "1\t3\tok\t"
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t4\tundo\t2\t2"),
            "1\t4\tok\t"
        );
        finish_file(&mut w);
        assert_eq!(std::fs::read(&file).unwrap(), b"disk");
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "adisk");
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=1,save,2,1,0,error,stale-revision"));
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t5\tsave\t2\t3"),
            "1\t5\tpending\t2"
        );
        w.tick(w.clock + 1, false).unwrap(); // Exact ordinary worker handoff.
        assert!(w.files.as_ref().unwrap().busy());
        w.chord("c", false).unwrap();
        finish_file(&mut w);
        assert_eq!(std::fs::read(&file).unwrap(), b"adisk");
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "acdisk");
        assert!(w.ui.editor().document(2).unwrap().dirty());
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=2,save,2,3,0,complete,-"));
        let save_as = format!(
            "1\t6\tsave-as\t2\t4\t{}",
            crate::control::hex(destination.as_os_str().as_bytes())
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, &save_as),
            "1\t6\tpending\t3"
        );
        w.chord("C-n", false).unwrap();
        finish_file(&mut w);
        assert_eq!(w.ui.editor().active(), Some(3));
        assert_eq!(std::fs::read(&destination).unwrap(), b"acdisk");
        assert!(!w.ui.editor().document(2).unwrap().dirty());
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=3,save-as,2,4,0,complete,-"));
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t7\tselect-tab\t2\t4"),
            "1\t7\tok\t"
        );
        w.chord("d", false).unwrap();
        std::fs::write(&destination, b"external").unwrap();
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t8\tsave\t2\t5"),
            "1\t8\tpending\t4"
        );
        finish_file(&mut w);
        assert!(w.conflict.is_some());
        assert!(w.ui.editor().document(2).unwrap().dirty());
        assert_eq!(std::fs::read(&destination).unwrap(), b"external");
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=4,save,2,5,0,error,unavailable"));
        w.chord("Escape", false).unwrap();
        let existing = format!(
            "1\t9\tsave-as\t2\t5\t{}",
            crate::control::hex(file.as_os_str().as_bytes())
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, &existing),
            "1\t9\tpending\t5"
        );
        finish_file(&mut w);
        assert_eq!(std::fs::read(file).unwrap(), b"adisk");
        assert_eq!(std::fs::read(destination).unwrap(), b"external");
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=5,save-as,2,5,0,error,unavailable"));
        w.stop_control();
    }

    #[test]
    fn remote_save_refusals_do_not_reserve_jobs_or_change_native_state() {
        let (mut w, _peer) = file_dialog_fixture();
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        w.ui.dispatch(Event::New).unwrap();
        for (command, code) in [
            ("save\t99\t0", "missing-tab"),
            ("save\t2\t1", "stale-revision"),
            ("save-as\t1\t0\t61", "invalid-argument"),
            ("save\t2\t0", "invalid-argument"),
        ] {
            let before = w.control_response(&state);
            let notice = w.notice.clone();
            let request =
                crate::control::Request::parse(format!("1\t1\t{command}").as_bytes()).unwrap();
            assert!(w
                .control_response(&request)
                .contains(&format!("\terror\t{code}\t")));
            assert_eq!(w.control_response(&state), before);
            assert_eq!(w.notice, notice);
        }
        for guard in ["scratch", "closed", "counter", "jobs"] {
            let (mut w, _peer) = file_dialog_fixture();
            match guard {
                "scratch" => w.files = None,
                "closed" => w.client.close(),
                "counter" => w.ui.generation_for_test(u64::MAX),
                "jobs" => w.control_jobs = crate::control_jobs::Jobs::after(u64::MAX),
                _ => panic!("unknown guard"),
            }
            let before = w.control_response(&state);
            let notice = w.notice.clone();
            let request = crate::control::Request::parse(b"1\t2\tsave-as\t1\t0\t61").unwrap();
            let code = if matches!(guard, "counter" | "jobs") {
                "exhausted"
            } else {
                "unavailable"
            };
            assert!(w
                .control_response(&request)
                .contains(&format!("\terror\t{code}\t")));
            assert_eq!(w.control_response(&state), before);
            assert_eq!(w.notice, notice);
        }
        let directory = DialogDirectory::new();
        let path = directory.path("untitled-save-as");
        let (mut w, _peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        let request = crate::control::Request::parse(
            format!(
                "1\t3\tsave-as\t1\t1\t{}",
                crate::control::hex(path.as_os_str().as_encoded_bytes())
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(w.control_response(&request), "1\t3\tpending\t1");
        assert!(w.prompt.is_none());
        finish_file(&mut w);
        assert_eq!(std::fs::read(path).unwrap(), b"a");
        assert!(!w.ui.editor().document(1).unwrap().dirty());
        assert!(w.files.as_ref().unwrap().associated(1));
        assert!(w
            .control_response(&state)
            .contains("job=1,save-as,1,1,0,complete,-"));
        for observed in [false, true] {
            let (mut w, _peer) = file_dialog_fixture();
            w.files = Some(crate::session::Session::disconnected_for_test());
            if observed {
                w.tick(w.clock + 1, false).unwrap();
            }
            let request = crate::control::Request::parse(b"1\t4\tsave-as\t1\t0\t61").unwrap();
            assert_eq!(w.control_response(&request), "1\t4\tpending\t1");
            finish_file(&mut w);
            assert!(w
                .control_response(&state)
                .contains("job=1,save-as,1,0,0,error,unavailable"));
            assert!(!w.files.as_ref().unwrap().associated(1));
            assert!(w.control_file_job.is_none());
        }
    }

    #[test]
    fn remote_open_jobs_pin_completed_tabs_across_native_activity_and_file_failures() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let file = directory
            .0
            .join(std::ffi::OsString::from_vec(b"draft-\xff".to_vec()));
        std::fs::write(&file, b"disk").unwrap();
        let open = |path: &Path| {
            format!(
                "1\t1\topen\t{}",
                crate::control::hex(path.as_os_str().as_bytes())
            )
        };
        let (mut w, peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        let original = format!("{:?}", w.ui.editor().document(1).unwrap());
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, &open(&file)),
            "1\t1\tpending\t1"
        );
        assert!(w.files.as_ref().unwrap().busy());
        let before = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        assert!(before.contains("job=1,open,0,0,0,pending,-"));
        for request in [
            open(&file),
            "1\t2\tclose-tab\t1\t1".into(),
            "1\t3\tquit".into(),
        ] {
            assert!(
                job_request(&mut w, &peer, &socket, &request).contains("\terror\tunavailable\t")
            );
            assert_eq!(job_request(&mut w, &peer, &socket, "1\t0\tstate"), before);
        }
        w.chord("C-n", false).unwrap();
        assert_eq!(w.ui.editor().active(), Some(2));
        finish_file(&mut w);
        assert_eq!(w.ui.editor().active(), Some(3));
        assert_eq!(w.ui.editor().document(3).unwrap().text(), "disk");
        w.chord("C-n", false).unwrap();
        assert_eq!(w.ui.editor().active(), Some(4));
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=1,open,3,0,0,complete,-"));
        assert_eq!(
            format!("{:?}", w.ui.editor().document(1).unwrap()),
            original
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t5\tselect-tab\t3\t0"),
            "1\t5\tok\t"
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t4\tinsert\t3\t0\t0\t0\t78"),
            "1\t4\tok\t"
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t6\tselect-tab\t4\t0"),
            "1\t6\tok\t"
        );
        // Duplicate Open selects the already-associated document, including its edits.
        assert_eq!(
            job_request(&mut w, &peer, &socket, &open(&file)),
            "1\t1\tpending\t2"
        );
        finish_file(&mut w);
        assert_eq!(w.ui.editor().active(), Some(3));
        assert_eq!(w.ui.editor().document(3).unwrap().text(), "xdisk");
        assert!(w.ui.editor().document(3).unwrap().dirty());
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=2,open,3,1,0,complete,-"));
        assert_eq!(std::fs::read(&file).unwrap(), b"disk");
        let missing = directory.path("new-file");
        assert_eq!(
            job_request(&mut w, &peer, &socket, &open(&missing)),
            "1\t1\tpending\t3"
        );
        finish_file(&mut w);
        assert_eq!(w.ui.editor().active(), Some(5));
        assert!(w.ui.editor().document(5).unwrap().dirty());
        assert!(!missing.exists());
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=3,open,5,0,0,complete,-"));
        let invalid = directory.path("invalid-text");
        std::fs::write(&invalid, b"\xff").unwrap();
        let documents = format!("{:?}", w.ui.editor());
        assert_eq!(
            job_request(&mut w, &peer, &socket, &open(&invalid)),
            "1\t1\tpending\t4"
        );
        finish_file(&mut w);
        assert_eq!(format!("{:?}", w.ui.editor()), documents);
        let state = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        assert!(state.contains("job=4,open,0,0,0,error,unavailable"));
        assert!(state.contains("job=1,open,3,0,0,complete,-"));
        assert!(!state.contains("draft") && !state.contains("invalid-text"));
        w.stop_control();
    }

    #[test]
    fn remote_open_reports_disconnected_worker_submission_failures_as_terminal_jobs() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.files = Some(crate::session::Session::disconnected_for_test());
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        let documents = format!("{:?}", w.ui.editor());
        for id in [1, 2] {
            // First send meets a closed channel; poll then observes the dead worker.
            if id == 2 {
                w.tick(w.clock + 1, false).unwrap();
            }
            assert_eq!(
                job_request(&mut w, &peer, &path, "1\t1\topen\t61"),
                format!("1\t1\tpending\t{id}")
            );
            assert!(!w.files.as_ref().unwrap().busy());
            assert!(w.control_file_job.is_none());
            assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
                .contains(&format!("job={id},open,0,0,0,error,unavailable")));
            assert_eq!(format!("{:?}", w.ui.editor()), documents);
        }
        w.stop_control();
    }

    #[test]
    fn remote_open_and_spelling_jobs_interleave_without_cross_completion() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let file = directory.path("document");
        std::fs::write(&file, b"disk").unwrap();
        let (mut w, peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t1\tcheck-spelling\t1\t1"),
            "1\t1\tpending\t1"
        );
        let request = format!(
            "1\t2\topen\t{}",
            crate::control::hex(file.as_os_str().as_encoded_bytes())
        );
        assert_eq!(
            job_request(&mut w, &peer, &path, &request),
            "1\t2\tpending\t2"
        );
        finish_file(&mut w);
        let state = job_request(&mut w, &peer, &path, "1\t0\tstate");
        assert!(state.contains("job=1,spelling,1,1,1,pending,-"));
        assert!(state.contains("job=2,open,2,0,0,complete,-"));
        w.end_turn(w.clock, false).unwrap();
        let state = job_request(&mut w, &peer, &path, "1\t0\tstate");
        assert!(state.contains("job=1,spelling,1,1,1,complete,-"));
        assert!(state.contains("job=2,open,2,0,0,complete,-"));
        w.stop_control();
    }

    #[test]
    fn remote_open_refusals_and_completion_capacity_failures_preserve_documents() {
        let directory = DialogDirectory::new();
        let file = directory.path("draft");
        std::fs::write(&file, b"disk").unwrap();
        let request = crate::control::Request {
            id: 1,
            operation: crate::control::Operation::Open(file.clone()),
        };
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        for guard in ["scratch", "counter", "jobs", "closed"] {
            let (mut w, _peer) = file_dialog_fixture();
            match guard {
                "scratch" => w.files = None,
                "counter" => w.ui.generation_for_test(u64::MAX),
                "jobs" => w.control_jobs = crate::control_jobs::Jobs::after(u64::MAX),
                "closed" => w.client.close(),
                _ => panic!("unknown guard"),
            }
            let before = w.control_response(&state);
            let notice = w.notice.clone();
            assert!(w.control_response(&request).contains(
                if matches!(guard, "counter" | "jobs") {
                    "\terror\texhausted\t"
                } else {
                    "\terror\tunavailable\t"
                }
            ));
            assert_eq!(w.control_response(&state), before);
            assert_eq!(w.notice, notice);
        }
        let (mut w, _peer) = file_dialog_fixture();
        for _ in 1..64 {
            w.ui.dispatch(Event::New).unwrap();
        }
        let documents = format!("{:?}", w.ui.editor());
        assert_eq!(w.control_response(&request), "1\t1\tpending\t1");
        finish_file(&mut w);
        assert_eq!(format!("{:?}", w.ui.editor()), documents);
        assert!(w
            .control_response(&state)
            .contains("job=1,open,0,0,0,error,unavailable"));
        assert_eq!(w.files.as_ref().unwrap().labels().count(), 0);
        assert_eq!(std::fs::read(file).unwrap(), b"disk");
    }

    #[test]
    fn remote_pending_path_answers_retire_layout_before_next_request() {
        for action in ["open", "save-as", "dictionary"] {
            let directory = DialogDirectory::new();
            let file = directory.path("chosen");
            if action != "save-as" {
                std::fs::write(&file, b"word\n").unwrap();
            }
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            pointer_enter(&mut w);
            w.chord("a", false).unwrap();
            assert!(w.file_request(action, 1, 1));
            w.sync_prompt_layout().unwrap();
            assert_eq!(w.ui.geometry().prompt_rows(), 6);
            let generation = w.frames.input_generation().unwrap();
            let answer = crate::control::Request::parse(
                format!(
                    "1\t1\tdialog-answer\t1\t1\t1\tpath\t{}",
                    crate::control::hex(file.as_os_str().as_encoded_bytes())
                )
                .as_bytes(),
            )
            .unwrap();
            assert_eq!(w.control_response(&answer), "1\t1\tpending\t1");
            // No event, tick or draw may repair the state before these checks.
            assert!(w.prompt.is_none());
            assert_eq!(w.ui.geometry().prompt_rows(), 0);
            assert!(w.frames.input_generation().unwrap() > generation);
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            assert!(!w.control_response(&state).contains("minibuffer="));
            remote_pointer(&mut w, "press", 32, 48, false);
            assert_eq!(w.ui.editor().document(1).unwrap().selection().caret, 0);
            finish_file(&mut w);
        }
    }

    #[test]
    fn remote_dialog_layout_headroom_refusals_preserve_prompts_and_documents() {
        for kind in ["path", "close"] {
            for remaining in [0, 1] {
                for answer in if kind == "path" {
                    ["cancel", "path\t61"]
                } else {
                    ["cancel", "discard"]
                } {
                    let (mut w, _peer) = file_dialog_fixture();
                    configure(&mut w, 800, 600);
                    w.chord("a", false).unwrap();
                    if kind == "path" {
                        w.chord("C-o", false).unwrap();
                    } else {
                        w.close_tab(1, 1);
                    }
                    w.sync_prompt_layout().unwrap();
                    assert_eq!(w.ui.geometry().prompt_rows(), 6);
                    w.ui.generation_for_test(u64::MAX - remaining);
                    let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
                    let before = w.control_response(&state);
                    let notice = w.notice.clone();
                    let generation = w.frames.input_generation().unwrap();
                    let request = crate::control::Request::parse(
                        format!("1\t1\tdialog-answer\t1\t1\t1\t{answer}").as_bytes(),
                    )
                    .unwrap();
                    assert!(w
                        .control_response(&request)
                        .contains("\terror\texhausted\t"));
                    assert_eq!(w.control_response(&state), before);
                    assert_eq!(w.notice, notice);
                    assert_eq!(w.frames.input_generation().unwrap(), generation);
                    assert!(w.control_input_error.is_none());
                    assert!(!w.files.as_ref().unwrap().busy());
                    assert!(!w.client.closed());
                }
            }
        }
    }

    #[test]
    fn remote_path_answers_bind_reopened_prompts_and_keep_partial_entries_on_refusal() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let file = directory
            .0
            .join(std::ffi::OsString::from_vec(b"source-\xff".to_vec()));
        std::fs::write(&file, b"opened").unwrap();
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        w.chord("C-o", false).unwrap();
        assert!(w
            .control_dialog_fields()
            .ends_with("1,path-open,path,1,0,cancel+path"));
        w.path_chord("s", false);
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                "1\t1\tdialog-answer\t1\t1\t0\tcancel"
            ),
            "1\t1\tok\t"
        );
        w.chord("C-o", false).unwrap();
        w.path_chord("s", false);
        configure(&mut w, 100, 80);
        let device = w.client.keyboard().unwrap();
        w.event(message(device, 2, &[99, SURFACE])).unwrap();
        let before = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        for (args, code) in [
            ("1\t1\t0\tpath\t61", "invalid-argument"),
            ("2\t2\t0\tpath\t61", "invalid-argument"),
            ("2\t1\t1\tpath\t61", "stale-revision"),
            ("2\t1\t0\tsave", "unavailable"),
        ] {
            assert!(job_request(
                &mut w,
                &peer,
                &socket,
                &format!("1\t2\tdialog-answer\t{args}")
            )
            .contains(&format!("\terror\t{code}\t")));
            assert_eq!(job_request(&mut w, &peer, &socket, "1\t0\tstate"), before);
            assert_eq!(w.prompt.as_ref().unwrap().text.text(), "s");
        }
        let request = format!(
            "1\t3\tdialog-answer\t2\t1\t0\tpath\t{}",
            crate::control::hex(file.as_os_str().as_encoded_bytes())
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, &request),
            "1\t3\tpending\t1"
        );
        assert!(w.prompt.is_none());
        finish_file(&mut w);
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "opened");
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=1,open,2,0,0,complete,-"));
        w.stop_control();
    }

    #[test]
    fn remote_save_as_path_keeps_the_native_conflict_target_inactive() {
        let directory = DialogDirectory::new();
        let (mut w, peer, socket, file) = remote_conflict_fixture(&directory, true);
        configure(&mut w, 800, 600);
        w.conflict_chord("C-s", false);
        assert!(w
            .control_dialog_fields()
            .ends_with("2,path-save-as,path,2,1,cancel+path"));
        assert_eq!(w.ui.editor().active(), Some(3));
        let destination = directory.path("copy");
        let request = format!(
            "1\t2\tdialog-answer\t2\t2\t1\tpath\t{}",
            crate::control::hex(destination.as_os_str().as_encoded_bytes())
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, &request),
            "1\t2\tpending\t2"
        );
        finish_file(&mut w);
        assert_eq!(std::fs::read(destination).unwrap(), b"adisk");
        assert_eq!(std::fs::read(file).unwrap(), b"external");
        assert_eq!(w.ui.editor().active(), Some(3));
        assert!(!w.ui.editor().document(2).unwrap().dirty());
        w.stop_control();
    }

    #[test]
    fn remote_dictionary_paths_report_global_jobs_and_preserve_failed_replacements() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let dictionary = directory.path("dictionary");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        for (id, bytes, expected) in [
            (1, b"first\n".as_slice(), "complete,-"),
            (2, b"\xff".as_slice(), "error,unavailable"),
            (3, b"second\nthird\n".as_slice(), "complete,-"),
        ] {
            std::fs::write(&dictionary, bytes).unwrap();
            assert!(w.file_request("dictionary", 1, 0));
            assert!(w
                .control_dialog_fields()
                .ends_with(&format!("{id},path-dictionary,path,1,0,cancel+path")));
            let command = format!(
                "1\t1\tdialog-answer\t{id}\t1\t0\tpath\t{}",
                crate::control::hex(dictionary.as_os_str().as_encoded_bytes())
            );
            assert_eq!(
                job_request(&mut w, &peer, &socket, &command),
                format!("1\t1\tpending\t{id}")
            );
            assert!(w.prompt.is_none());
            finish_file(&mut w);
            let state = job_request(&mut w, &peer, &socket, "1\t0\tstate");
            assert!(state.contains(&format!("job={id},dictionary,0,0,0,{expected}")));
            assert!(state.contains(if id == 3 {
                "\tspelling=2,0\t"
            } else {
                "\tspelling=1,0\t"
            }));
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "");
            assert_eq!(w.ui.editor().document(1).unwrap().revision(), 0);
        }
        w.chord("x", false).unwrap();
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t2\tcheck-spelling\t1\t1"),
            "1\t2\tpending\t4"
        );
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=4,spelling,1,1,1,pending,-"));
        std::fs::write(&dictionary, b"last\n").unwrap();
        assert!(w.file_request("dictionary", 1, 1));
        let command = format!(
            "1\t3\tdialog-answer\t4\t1\t1\tpath\t{}",
            crate::control::hex(dictionary.as_os_str().as_encoded_bytes())
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, &command),
            "1\t3\tpending\t5"
        );
        w.ui.dispatch(Event::New).unwrap();
        finish_file(&mut w);
        w.end_turn(w.clock, false).unwrap();
        let state = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        assert!(state.contains("job=4,spelling,1,1,1,cancelled,-"));
        assert!(state.contains("job=5,dictionary,0,0,0,complete,-"));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "x");
        assert_eq!(w.ui.editor().document(1).unwrap().revision(), 1);
        assert_eq!(w.ui.editor().active(), Some(2));
        w.stop_control();
    }

    #[test]
    fn remote_path_points_reject_stale_missing_and_foreign_editor_targets() {
        for guard in ["stale", "missing", "owner"] {
            let (mut w, _peer) = file_dialog_fixture();
            assert!(w.file_request("open", 1, 0));
            match guard {
                "stale" => {
                    w.ui.dispatch(Event::Edit {
                        tab: 1,
                        revision: 0,
                        command: td_ui::editor_model::Command::Insert("x".into()),
                    })
                    .unwrap();
                }
                "missing" => {
                    w.ui.dispatch(Event::Close {
                        tab: 1,
                        revision: 0,
                    })
                    .unwrap();
                }
                "owner" => {
                    w.ui = Controller::default();
                    w.ui.dispatch(Event::New).unwrap();
                }
                _ => panic!("unknown fixture"),
            }
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            let before = w.control_response(&state);
            assert!(before.contains("1,path-open,invalid,-,-,-"));
            for answer in ["cancel", "path\t61"] {
                let request = crate::control::Request::parse(
                    format!("1\t1\tdialog-answer\t1\t1\t0\t{answer}").as_bytes(),
                )
                .unwrap();
                let error = match guard {
                    "stale" => "stale-revision",
                    "missing" => "missing-tab",
                    _ => "invalid-argument",
                };
                assert!(w
                    .control_response(&request)
                    .contains(&format!("\terror\t{error}\t")));
                assert_eq!(w.control_response(&state), before);
                assert!(!w.files.as_ref().unwrap().busy());
            }
        }
    }

    #[test]
    fn remote_path_worker_startup_failures_drop_prompt_with_terminal_job() {
        for (action, kind) in [
            ("open", "open"),
            ("save-as", "save-as"),
            ("dictionary", "dictionary"),
        ] {
            let (mut w, _peer) = file_dialog_fixture();
            assert!(w.file_request(action, 1, 0));
            w.files = Some(crate::session::Session::disconnected_for_test());
            w.tick(w.clock, false).unwrap();
            let request =
                crate::control::Request::parse(b"1\t1\tdialog-answer\t1\t1\t0\tpath\t61").unwrap();
            assert_eq!(w.control_response(&request), "1\t1\tpending\t1");
            assert!(w.prompt.is_none() && w.control_file_job.is_none());
            let state =
                w.control_response(&crate::control::Request::parse(b"1\t0\tstate").unwrap());
            assert!(state.contains(&format!(
                "job=1,{kind},{},0,0,error,unavailable",
                if action == "save-as" { 1 } else { 0 }
            )));
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "");
        }
    }

    #[test]
    fn remote_path_counter_refusals_preserve_identity_entry_and_history() {
        for action in ["open", "save-as", "dictionary"] {
            for guard in ["generation", "jobs"] {
                let (mut w, _peer) = file_dialog_fixture();
                assert!(w.file_request(action, 1, 0));
                w.path_chord("s", false);
                if guard == "generation" {
                    w.ui.generation_for_test(u64::MAX);
                } else {
                    w.control_jobs = crate::control_jobs::Jobs::after(u64::MAX);
                }
                let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
                let before = w.control_response(&state);
                let request =
                    crate::control::Request::parse(b"1\t1\tdialog-answer\t1\t1\t0\tpath\t61")
                        .unwrap();
                assert!(w
                    .control_response(&request)
                    .contains("\terror\texhausted\t"));
                assert_eq!(w.control_response(&state), before);
                assert_eq!(w.prompt.as_ref().unwrap().text.text(), "s");
                assert!(!w.files.as_ref().unwrap().busy());
            }
            let (mut w, _peer) = file_dialog_fixture();
            w.last_dialog_id = u64::MAX;
            assert!(!w.file_request(action, 1, 0));
            assert!(w.prompt.is_none());
            assert_eq!(w.last_dialog_id, u64::MAX);
            assert!(w.notice.as_ref().unwrap().contains("exhausted"));
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "");
        }
    }

    fn remote_conflict_fixture(
        directory: &DialogDirectory,
        inactive: bool,
    ) -> (Window, UnixStream, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let file = directory.path("draft");
        std::fs::write(&file, b"disk").unwrap();
        let (mut w, peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(file.clone()).unwrap();
        finish_file(&mut w);
        w.chord("a", false).unwrap();
        std::fs::write(&file, b"external").unwrap();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t1\tsave\t2\t1"),
            "1\t1\tpending\t1"
        );
        if inactive {
            w.ui.dispatch(Event::New).unwrap();
        }
        finish_file(&mut w);
        assert!(w
            .control_dialog_fields()
            .contains("dialog=1,conflict,question,2,1,cancel+reload+save-as"));
        (w, peer, socket, file)
    }

    #[test]
    fn remote_conflict_reload_needs_live_second_discard_and_keeps_inactive_target() {
        let directory = DialogDirectory::new();
        let (mut w, peer, socket, file) = remote_conflict_fixture(&directory, true);
        configure(&mut w, 100, 80);
        let device = w.client.keyboard().unwrap();
        w.event(message(device, 2, &[99, SURFACE])).unwrap();
        w.conflict_chord("C-r", false);
        assert!(!w.conflict.as_ref().unwrap().needs_discard());
        let before = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        for (args, code) in [
            ("0\t2\t1\treload", "invalid-argument"),
            ("2\t2\t1\treload", "invalid-argument"),
            ("1\t3\t1\treload", "invalid-argument"),
            ("1\t2\t0\treload", "stale-revision"),
            ("1\t2\t1\tdiscard-reload", "unavailable"),
            ("1\t2\t1\tdiscard", "unavailable"),
            ("1\t2\t1\tpath\t61", "unavailable"),
        ] {
            assert!(job_request(
                &mut w,
                &peer,
                &socket,
                &format!("1\t2\tdialog-answer\t{args}")
            )
            .contains(&format!("\terror\t{code}\t")));
            assert_eq!(job_request(&mut w, &peer, &socket, "1\t0\tstate"), before);
        }
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                "1\t3\tdialog-answer\t1\t2\t1\treload"
            ),
            "1\t3\tok\tdialog\t1"
        );
        assert!(w
            .control_dialog_fields()
            .contains("1,conflict,discard,2,1,cancel+discard-reload"));
        for action in ["reload", "save-as\t61"] {
            assert!(job_request(
                &mut w,
                &peer,
                &socket,
                &format!("1\t4\tdialog-answer\t1\t2\t1\t{action}")
            )
            .contains("\terror\tunavailable\t"));
        }
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                "1\t5\tdialog-answer\t1\t2\t1\tdiscard-reload"
            ),
            "1\t5\tpending\t2"
        );
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "adisk");
        assert!(w
            .control_dialog_fields()
            .contains("1,conflict,reloading,2,1,cancel"));
        assert!(job_request(
            &mut w,
            &peer,
            &socket,
            "1\t6\tdialog-answer\t1\t2\t1\tdiscard-reload"
        )
        .contains("\terror\tunavailable\t"));
        finish_file(&mut w);
        assert_eq!(w.ui.editor().active(), Some(3));
        let doc = w.ui.editor().document(2).unwrap();
        assert_eq!(doc.text(), "external");
        assert_eq!(doc.revision(), 2);
        assert!(!doc.dirty());
        assert_eq!(std::fs::read(file).unwrap(), b"external");
        assert!(w.conflict.is_none() && w.reloading.is_none());
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=2,reload,2,1,0,complete,-"));
        w.stop_control();
    }

    #[test]
    fn remote_reload_cancel_rejects_the_read_and_preserves_old_baseline() {
        for (physical, edit) in [(false, false), (false, true), (true, false), (true, true)] {
            let directory = DialogDirectory::new();
            let (mut w, peer, socket, file) = remote_conflict_fixture(&directory, false);
            assert_eq!(
                job_request(
                    &mut w,
                    &peer,
                    &socket,
                    "1\t2\tdialog-answer\t1\t2\t1\treload"
                ),
                "1\t2\tok\tdialog\t1"
            );
            assert_eq!(
                job_request(
                    &mut w,
                    &peer,
                    &socket,
                    "1\t3\tdialog-answer\t1\t2\t1\tdiscard-reload"
                ),
                "1\t3\tpending\t2"
            );
            if physical {
                w.conflict_chord("Escape", false);
            } else {
                assert_eq!(
                    job_request(
                        &mut w,
                        &peer,
                        &socket,
                        "1\t4\tdialog-answer\t1\t2\t1\tcancel"
                    ),
                    "1\t4\tok\t"
                );
            }
            assert!(w.files.as_ref().unwrap().busy());
            assert!(w.reloading.is_none() && w.control_file_job.is_none());
            if edit {
                w.chord("b", false).unwrap();
            }
            finish_file(&mut w);
            assert_eq!(
                w.ui.editor().document(2).unwrap().text(),
                if edit { "abdisk" } else { "adisk" }
            );
            assert!(w.ui.editor().document(2).unwrap().dirty());
            assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
                .contains("job=2,reload,2,1,0,cancelled,-"));
            let revision = if edit { 2 } else { 1 };
            assert_eq!(
                job_request(
                    &mut w,
                    &peer,
                    &socket,
                    &format!("1\t5\tsave\t2\t{revision}")
                ),
                "1\t5\tpending\t3"
            );
            finish_file(&mut w);
            assert_eq!(std::fs::read(&file).unwrap(), b"external");
            assert!(w
                .control_dialog_fields()
                .contains(&format!("2,conflict,question,2,{revision},")));
            assert!(job_request(
                &mut w,
                &peer,
                &socket,
                &format!("1\t6\tdialog-answer\t1\t2\t{revision}\tcancel")
            )
            .contains("\terror\tinvalid-argument\t"));
            assert_eq!(
                job_request(
                    &mut w,
                    &peer,
                    &socket,
                    &format!("1\t7\tdialog-answer\t2\t2\t{revision}\tcancel")
                ),
                "1\t7\tok\t"
            );
            assert!(w.conflict.is_none());
            w.stop_control();
        }
    }

    #[test]
    fn remote_conflict_save_as_preserves_external_file_and_failed_reload_keeps_text() {
        use std::os::unix::ffi::OsStringExt;
        let directory = DialogDirectory::new();
        let (mut w, peer, socket, file) = remote_conflict_fixture(&directory, true);
        let path = directory
            .0
            .join(std::ffi::OsString::from_vec(b"copy-\xff".to_vec()));
        let command = format!(
            "1\t2\tdialog-answer\t1\t2\t1\tsave-as\t{}",
            crate::control::hex(path.as_os_str().as_encoded_bytes())
        );
        assert_eq!(
            job_request(&mut w, &peer, &socket, &command),
            "1\t2\tpending\t2"
        );
        assert!(w.conflict.is_none() && w.prompt.is_none());
        finish_file(&mut w);
        assert_eq!(std::fs::read(file).unwrap(), b"external");
        assert_eq!(std::fs::read(path).unwrap(), b"adisk");
        assert!(!w.ui.editor().document(2).unwrap().dirty());
        assert_eq!(w.ui.editor().active(), Some(3));
        w.stop_control();
        for bytes in [b"\0".as_slice(), b"\xff".as_slice()] {
            let directory = DialogDirectory::new();
            let (mut w, peer, socket, file) = remote_conflict_fixture(&directory, false);
            std::fs::write(&file, bytes).unwrap();
            assert_eq!(
                job_request(
                    &mut w,
                    &peer,
                    &socket,
                    "1\t2\tdialog-answer\t1\t2\t1\treload"
                ),
                "1\t2\tok\tdialog\t1"
            );
            assert_eq!(
                job_request(
                    &mut w,
                    &peer,
                    &socket,
                    "1\t3\tdialog-answer\t1\t2\t1\tdiscard-reload"
                ),
                "1\t3\tpending\t2"
            );
            finish_file(&mut w);
            assert_eq!(w.ui.editor().document(2).unwrap().text(), "adisk");
            assert_eq!(w.ui.editor().document(2).unwrap().revision(), 1);
            assert!(w.ui.editor().document(2).unwrap().dirty());
            assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
                .contains("job=2,reload,2,1,0,error,unavailable"));
            w.stop_control();
        }
    }

    #[test]
    fn remote_clean_reload_is_one_answer_and_conflict_id_exhaustion_is_fail_closed() {
        let directory = DialogDirectory::new();
        let (mut w, peer, socket, _file) = remote_conflict_fixture(&directory, false);
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                "1\t2\tdialog-answer\t1\t2\t1\tcancel"
            ),
            "1\t2\tok\t"
        );
        w.chord("C-z", false).unwrap();
        assert!(!w.ui.editor().document(2).unwrap().dirty());
        assert_eq!(w.ui.editor().document(2).unwrap().revision(), 2);
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t3\tsave\t2\t2"),
            "1\t3\tpending\t2"
        );
        finish_file(&mut w);
        assert!(w
            .control_dialog_fields()
            .contains("2,conflict,question,2,2,"));
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                "1\t4\tdialog-answer\t2\t2\t2\treload"
            ),
            "1\t4\tpending\t3"
        );
        finish_file(&mut w);
        let doc = w.ui.editor().document(2).unwrap();
        assert_eq!(doc.text(), "external");
        assert_eq!(doc.revision(), 3);
        assert!(!doc.dirty());
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=3,reload,2,2,0,complete,-"));
        w.stop_control();

        let directory = DialogDirectory::new();
        let (mut w, peer, socket, file) = remote_conflict_fixture(&directory, false);
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &socket,
                "1\t2\tdialog-answer\t1\t2\t1\tcancel"
            ),
            "1\t2\tok\t"
        );
        w.last_dialog_id = u64::MAX;
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t3\tsave\t2\t1"),
            "1\t3\tpending\t2"
        );
        finish_file(&mut w);
        assert!(w.conflict.is_none() && w.reloading.is_none());
        assert_eq!(w.last_dialog_id, u64::MAX);
        assert!(w.notice.as_ref().unwrap().contains("exhausted"));
        assert_eq!(std::fs::read(file).unwrap(), b"external");
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "adisk");
        assert!(w.ui.editor().document(2).unwrap().dirty());
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=2,save,2,1,0,error,unavailable"));
        w.stop_control();
    }

    #[test]
    fn remote_reload_counter_refusals_preserve_the_unconsumed_discard_permit() {
        for guard in ["generation", "jobs"] {
            let directory = DialogDirectory::new();
            let (mut w, peer, socket, _file) = remote_conflict_fixture(&directory, false);
            assert_eq!(
                job_request(
                    &mut w,
                    &peer,
                    &socket,
                    "1\t2\tdialog-answer\t1\t2\t1\treload"
                ),
                "1\t2\tok\tdialog\t1"
            );
            if guard == "generation" {
                w.ui.generation_for_test(u64::MAX);
            } else {
                w.control_jobs = crate::control_jobs::Jobs::after(u64::MAX);
            }
            let before = job_request(&mut w, &peer, &socket, "1\t0\tstate");
            assert!(job_request(
                &mut w,
                &peer,
                &socket,
                "1\t3\tdialog-answer\t1\t2\t1\tdiscard-reload"
            )
            .contains("\terror\texhausted\t"));
            assert_eq!(job_request(&mut w, &peer, &socket, "1\t0\tstate"), before);
            assert_eq!(
                w.conflict.as_ref().unwrap().target(w.ui.editor()).unwrap(),
                Target {
                    tab: 2,
                    revision: 1
                }
            );
            assert!(w.conflict.as_ref().unwrap().needs_discard());
            assert!(!w.files.as_ref().unwrap().busy());
            w.stop_control();
        }
    }

    #[test]
    fn remote_close_save_targets_unfocused_dialog_and_writes_before_closing() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let file = directory.path("draft");
        std::fs::write(&file, b"disk").unwrap();
        let (mut w, peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(file.clone()).unwrap();
        finish_file(&mut w);
        w.chord("a", false).unwrap();
        w.close_tab(2, 1);
        configure(&mut w, 100, 80);
        let device = w.client.keyboard().unwrap();
        w.event(message(device, 2, &[99, SURFACE])).unwrap();
        assert!(!w.client.input().focused && !w.close_answer_visible());
        w.close_chord("C-s", false);
        assert!(!w.files.as_ref().unwrap().busy());
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        let before = job_request(&mut w, &peer, &socket, "1\t0\tstate");
        for (answer, code) in [
            ("0\t2\t1\tsave", "invalid-argument"),
            ("2\t2\t1\tsave", "invalid-argument"),
            ("1\t1\t1\tsave", "invalid-argument"),
            ("1\t2\t0\tsave", "stale-revision"),
            ("1\t2\t1\tpath\t61", "unavailable"),
        ] {
            assert!(job_request(
                &mut w,
                &peer,
                &socket,
                &format!("1\t1\tdialog-answer\t{answer}")
            )
            .contains(&format!("\terror\t{code}\t")));
            assert_eq!(job_request(&mut w, &peer, &socket, "1\t0\tstate"), before);
        }
        assert_eq!(
            job_request(&mut w, &peer, &socket, "1\t2\tdialog-answer\t1\t2\t1\tsave"),
            "1\t2\tpending\t1"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"disk");
        assert!(w
            .control_dialog_fields()
            .contains("1,close-tab,saving,2,1,cancel"));
        for answer in ["save", "discard", "path\t61"] {
            assert!(job_request(
                &mut w,
                &peer,
                &socket,
                &format!("1\t3\tdialog-answer\t1\t2\t1\t{answer}")
            )
            .contains("\terror\tunavailable\t"));
        }
        finish_file(&mut w);
        assert_eq!(std::fs::read(file).unwrap(), b"adisk");
        assert!(w.ui.editor().document(2).is_err());
        assert_eq!(w.ui.editor().active(), Some(1));
        assert!(w.closing.is_none());
        assert!(job_request(&mut w, &peer, &socket, "1\t0\tstate")
            .contains("job=1,save,2,1,0,complete,-"));
        w.stop_control();
    }

    #[test]
    fn remote_close_path_preserves_live_identity_and_targets_inactive_window_tabs() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path("control");
        let first = directory.path("first");
        let second = directory
            .0
            .join(std::ffi::OsString::from_vec(b"second-\xff".to_vec()));
        let (mut w, peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        w.ui.dispatch(Event::New).unwrap();
        w.chord("b", false).unwrap();
        w.close();
        configure(&mut w, 100, 80);
        let device = w.client.keyboard().unwrap();
        w.event(message(device, 2, &[99, SURFACE])).unwrap();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&socket).unwrap())
                .unwrap(),
        );
        for (tab, destination, bytes) in [(2, &second, b"b"), (1, &first, b"a")] {
            assert_eq!(w.ui.editor().active(), Some(2));
            assert_eq!(
                job_request(
                    &mut w,
                    &peer,
                    &socket,
                    &format!("1\t1\tdialog-answer\t1\t{tab}\t1\tsave")
                ),
                "1\t1\tok\tdialog\t1"
            );
            assert!(w
                .control_dialog_fields()
                .contains(&format!("1,close-window,path,{tab},1,cancel+path")));
            w.prompt
                .as_mut()
                .unwrap()
                .text
                .set_text("partial native entry")
                .unwrap();
            let before = job_request(&mut w, &peer, &socket, "1\t0\tstate");
            for (args, code) in [
                (format!("1\t{tab}\t1\tsave"), "unavailable"),
                (format!("1\t{tab}\t1\tdiscard"), "unavailable"),
                (format!("1\t{tab}\t0\tpath\t61"), "stale-revision"),
                (format!("2\t{tab}\t1\tpath\t61"), "invalid-argument"),
            ] {
                assert!(job_request(
                    &mut w,
                    &peer,
                    &socket,
                    &format!("1\t2\tdialog-answer\t{args}")
                )
                .contains(&format!("\terror\t{code}\t")));
                assert_eq!(job_request(&mut w, &peer, &socket, "1\t0\tstate"), before);
                assert_eq!(
                    w.prompt.as_ref().unwrap().text.text(),
                    "partial native entry"
                );
            }
            let command = format!(
                "1\t3\tdialog-answer\t1\t{tab}\t1\tpath\t{}",
                crate::control::hex(destination.as_os_str().as_encoded_bytes())
            );
            assert_eq!(
                job_request(&mut w, &peer, &socket, &command),
                format!("1\t3\tpending\t{}", 3 - tab)
            );
            assert!(w.prompt.is_none());
            assert!(!destination.exists());
            finish_file(&mut w);
            assert_eq!(std::fs::read(destination).unwrap(), bytes);
            assert_eq!(w.last_dialog_id, 1);
            if tab == 2 {
                assert!(!w.client.closed());
                assert!(!w.ui.editor().document(2).unwrap().dirty());
                assert!(w
                    .control_dialog_fields()
                    .contains("1,close-window,question,1,1,cancel+discard+save"));
            }
        }
        assert!(w.client.closed());
        // Whole-window exit retains the model until the Window owner drops.
        assert_eq!(w.ui.editor().tabs().count(), 2);
        assert!(w.ui.editor().tabs().all(|(_, doc)| !doc.dirty()));
        w.stop_control();
    }

    #[test]
    fn remote_close_save_cancel_keeps_accepted_jobs_and_later_edits() {
        for (handoff, edit) in [(false, false), (false, true), (true, true)] {
            let directory = DialogDirectory::new();
            let file = directory.path("draft");
            std::fs::write(&file, b"disk").unwrap();
            let (mut w, _peer) = file_dialog_fixture();
            w.files.as_mut().unwrap().open(file.clone()).unwrap();
            finish_file(&mut w);
            w.chord("a", false).unwrap();
            w.close_tab(2, 1);
            let answer = |action: &str| {
                crate::control::Request::parse(
                    format!("1\t1\tdialog-answer\t1\t2\t1\t{action}").as_bytes(),
                )
                .unwrap()
            };
            assert_eq!(w.control_response(&answer("save")), "1\t1\tpending\t1");
            if handoff {
                w.tick(w.clock, false).unwrap();
            }
            assert_eq!(w.control_response(&answer("cancel")), "1\t1\tok\t");
            assert!(w.files.as_ref().unwrap().busy());
            assert!(w.closing.is_none() && !w.closing_save);
            if edit {
                w.chord("b", false).unwrap();
            }
            finish_file(&mut w);
            let doc = w.ui.editor().document(2).unwrap();
            assert_eq!(doc.text(), if edit { "abdisk" } else { "adisk" });
            assert_eq!(doc.dirty(), edit);
            assert!(!w.client.closed());
            let stale = !handoff && edit;
            assert_eq!(
                std::fs::read(file).unwrap(),
                if stale {
                    b"disk".as_slice()
                } else {
                    b"adisk".as_slice()
                }
            );
            let state =
                w.control_response(&crate::control::Request::parse(b"1\t0\tstate").unwrap());
            assert!(state.contains(if stale {
                "job=1,save,2,1,0,error,stale-revision"
            } else {
                "job=1,save,2,1,0,complete,-"
            }));
        }
    }

    #[test]
    fn remote_close_save_refusals_keep_prompt_and_approvals() {
        for guard in ["generation", "jobs"] {
            let (mut w, _peer) = file_dialog_fixture();
            w.chord("a", false).unwrap();
            w.close_tab(1, 1);
            let request = |action: &str| {
                crate::control::Request::parse(
                    format!("1\t1\tdialog-answer\t1\t1\t1\t{action}").as_bytes(),
                )
                .unwrap()
            };
            assert_eq!(w.control_response(&request("save")), "1\t1\tok\tdialog\t1");
            w.prompt
                .as_mut()
                .unwrap()
                .text
                .set_text("keep entry")
                .unwrap();
            if guard == "generation" {
                w.ui.generation_for_test(u64::MAX);
            } else {
                w.control_jobs = crate::control_jobs::Jobs::after(u64::MAX);
            }
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            let before = w.control_response(&state);
            let notice = w.notice.clone();
            assert!(w
                .control_response(&request("path\t61"))
                .contains("\terror\texhausted\t"));
            assert_eq!(w.control_response(&state), before);
            assert_eq!(w.notice, notice);
            assert_eq!(w.prompt.as_ref().unwrap().text.text(), "keep entry");
            assert!(!w.files.as_ref().unwrap().busy());
            assert!(w.closing.is_some());
        }
    }

    #[test]
    fn remote_close_save_failures_retain_tabs_and_cancel_the_close_plan() {
        for associated in [false, true] {
            let directory = DialogDirectory::new();
            let file = directory.path("draft");
            std::fs::write(&file, b"disk").unwrap();
            let (mut w, _peer) = file_dialog_fixture();
            let tab = if associated {
                w.files.as_mut().unwrap().open(file.clone()).unwrap();
                finish_file(&mut w);
                2
            } else {
                1
            };
            w.chord("a", false).unwrap();
            w.close_tab(tab, 1);
            let request = |action: &str| {
                crate::control::Request::parse(
                    format!("1\t1\tdialog-answer\t1\t{tab}\t1\t{action}").as_bytes(),
                )
                .unwrap()
            };
            if associated {
                std::fs::write(&file, b"external").unwrap();
                assert_eq!(w.control_response(&request("save")), "1\t1\tpending\t1");
            } else {
                assert_eq!(w.control_response(&request("save")), "1\t1\tok\tdialog\t1");
                let path = format!(
                    "path\t{}",
                    crate::control::hex(file.as_os_str().as_encoded_bytes())
                );
                assert_eq!(w.control_response(&request(&path)), "1\t1\tpending\t1");
            }
            finish_file(&mut w);
            assert!(w.closing.is_none() && w.prompt.is_none());
            assert!(!w.closing_save && !w.client.closed());
            assert_eq!(w.conflict.is_some(), associated);
            assert!(w.ui.editor().document(tab).unwrap().dirty());
            assert_eq!(
                w.ui.editor().document(tab).unwrap().text(),
                if associated { "adisk" } else { "a" }
            );
            assert_eq!(
                std::fs::read(file).unwrap(),
                if associated {
                    b"external".as_slice()
                } else {
                    b"disk".as_slice()
                }
            );
            let state =
                w.control_response(&crate::control::Request::parse(b"1\t0\tstate").unwrap());
            assert!(state.contains(&format!(
                "job=1,{},{tab},1,0,error,unavailable",
                if associated { "save" } else { "save-as" }
            )));
            assert!(w
                .control_response(&request("save"))
                .contains(if associated {
                    "\terror\tinvalid-argument\t"
                } else {
                    "\terror\tunavailable\t"
                }));
        }
        let (mut w, _peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        w.close_tab(1, 1);
        let request = |action: &str| {
            crate::control::Request::parse(
                format!("1\t1\tdialog-answer\t1\t1\t1\t{action}").as_bytes(),
            )
            .unwrap()
        };
        assert_eq!(w.control_response(&request("save")), "1\t1\tok\tdialog\t1");
        w.files = Some(crate::session::Session::disconnected_for_test());
        // Poll observes the failed worker before admission: the accepted job ID
        // reports immediate startup failure and the native close plan is cleared.
        w.tick(w.clock, false).unwrap();
        assert_eq!(w.control_response(&request("path\t61")), "1\t1\tpending\t1");
        assert!(w.closing.is_none() && w.prompt.is_none() && !w.closing_save);
        assert!(w.control_file_job.is_none());
        assert!(w.ui.editor().document(1).unwrap().dirty());
        assert!(w
            .control_response(&crate::control::Request::parse(b"1\t0\tstate").unwrap())
            .contains("job=1,save-as,1,1,0,error,unavailable"));
    }

    #[test]
    fn remote_close_dialog_ids_and_revisions_guard_unfocused_discard() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        w.ui.dispatch(Event::New).unwrap();
        w.chord("b", false).unwrap();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        let documents = format!("{:?}", w.ui.editor());
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t1\tclose-tab\t2\t1"),
            "1\t1\tok\tdialog\t1"
        );
        let state = job_request(&mut w, &peer, &path, "1\t0\tstate");
        assert!(state.contains("\tdialog=1,close-tab,question,2,1,cancel+discard+save\t"));
        assert_eq!(format!("{:?}", w.ui.editor()), documents);
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t2\tdialog-answer\t1\t2\t1\tcancel"),
            "1\t2\tok\t"
        );
        assert_eq!(format!("{:?}", w.ui.editor()), documents);
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t3\tclose-tab\t2\t1"),
            "1\t3\tok\tdialog\t2"
        );
        configure(&mut w, 100, 80);
        let device = w.client.keyboard().unwrap();
        w.event(message(device, 2, &[99, SURFACE])).unwrap();
        assert!(!w.client.input().focused);
        assert!(!w.close_answer_visible());
        w.close_chord("C-d", false); // Physical confirmation is still refused.
        assert_eq!(w.ui.editor().tabs().count(), 2);
        let before = job_request(&mut w, &peer, &path, "1\t0\tstate");
        let notice = w.notice.clone();
        for (args, code) in [
            ("1\t2\t1\tdiscard", "invalid-argument"),
            ("0\t2\t1\tdiscard", "invalid-argument"),
            ("2\t1\t1\tdiscard", "invalid-argument"),
            ("2\t2\t0\tdiscard", "stale-revision"),
        ] {
            assert!(job_request(
                &mut w,
                &peer,
                &path,
                &format!("1\t4\tdialog-answer\t{args}")
            )
            .contains(&format!("\terror\t{code}\t")));
            assert_eq!(job_request(&mut w, &peer, &path, "1\t0\tstate"), before);
            assert_eq!(w.notice, notice);
        }
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &path,
                "1\t5\tdialog-answer\t2\t2\t1\tdiscard"
            ),
            "1\t5\tok\t"
        );
        assert_eq!(w.ui.editor().active(), Some(1));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "a");
        assert!(w.ui.editor().document(1).unwrap().dirty());
        assert!(job_request(
            &mut w,
            &peer,
            &path,
            "1\t6\tdialog-answer\t2\t2\t1\tdiscard"
        )
        .contains("\terror\tunavailable\t"));
        w.stop_control();
    }

    #[test]
    fn remote_window_close_answers_preserve_deferred_approvals_and_native_paths() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.chord("a", false).unwrap();
        w.ui.dispatch(Event::New).unwrap();
        w.chord("b", false).unwrap();
        let before = format!("{:?}", w.ui.editor());
        let quit = crate::control::Request::parse(b"1\t0\tquit").unwrap();
        assert_eq!(w.control_response(&quit), "1\t0\tok\tdialog\t1");
        w.close(); // Repeated window-manager close keeps the same coordinator and ID.
        assert_eq!(w.last_dialog_id, 1);
        let request = |args: &str| {
            crate::control::Request::parse(format!("1\t1\tdialog-answer\t{args}").as_bytes())
                .unwrap()
        };
        assert!(w
            .control_dialog_fields()
            .ends_with("dialog=1,close-window,question,2,1,cancel+discard+save"));
        assert_eq!(
            w.control_response(&request("1\t2\t1\tdiscard")),
            "1\t1\tok\t"
        );
        assert_eq!(format!("{:?}", w.ui.editor()), before);
        assert!(w
            .control_dialog_fields()
            .ends_with("dialog=1,close-window,question,1,1,cancel+discard+save"));
        assert!(w
            .control_response(&request("1\t2\t1\tdiscard"))
            .contains("\terror\tinvalid-argument\t"));
        assert_eq!(
            w.control_response(&request("1\t1\t1\tcancel")),
            "1\t1\tok\t"
        );
        assert_eq!(format!("{:?}", w.ui.editor()), before);
        assert!(!w.client.closed());
        w.close();
        assert_eq!(w.last_dialog_id, 2);
        w.close_chord("C-d", false); // Physical approval advances the remotely visible target.
        assert!(w
            .control_dialog_fields()
            .ends_with("dialog=2,close-window,question,1,1,cancel+discard+save"));
        assert_eq!(
            w.control_response(&request("2\t1\t1\tdiscard")),
            "1\t1\tok\t"
        );
        assert!(w.client.closed());
    }

    #[test]
    fn remote_close_clean_targets_stale_requests_and_exhaustion_are_bounded() {
        let (mut w, _peer) = file_dialog_fixture();
        w.ui.dispatch(Event::New).unwrap();
        let request = |args: &str| {
            crate::control::Request::parse(format!("1\t1\tclose-tab\t{args}").as_bytes()).unwrap()
        };
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let before = w.control_response(&state);
        let notice = w.notice.clone();
        for (args, code) in [
            ("99\t0", "missing-tab"),
            ("1\t0", "invalid-argument"),
            ("2\t1", "stale-revision"),
        ] {
            assert!(w
                .control_response(&request(args))
                .contains(&format!("\terror\t{code}\t")));
            assert_eq!(w.control_response(&state), before);
            assert_eq!(w.notice, notice);
        }
        assert_eq!(w.control_response(&request("2\t0")), "1\t1\tok\tclosed");
        assert_eq!(w.ui.editor().active(), Some(1));
        assert!(w.closing.is_none());
        w.last_dialog_id = u64::MAX;
        let before = w.control_response(&state);
        let notice = w.notice.clone();
        assert!(w
            .control_response(&request("1\t0"))
            .contains("\terror\texhausted\t"));
        assert_eq!(w.control_response(&state), before);
        assert_eq!(w.notice, notice);
        let (mut last, _peer) = file_dialog_fixture();
        assert_eq!(last.control_response(&request("1\t0")), "1\t1\tok\tclosed");
        assert!(last.client.closed());
    }

    #[test]
    fn remote_dialog_answer_refuses_closed_scratch_and_unrelated_native_modals() {
        let answer =
            crate::control::Request::parse(b"1\t1\tdialog-answer\t1\t1\t1\tdiscard").unwrap();
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        w.close_tab(1, 1);
        // A closed-adapter fixture retains the live token to isolate this guard.
        w.client.close();
        let before = w.control_response(&state);
        let notice = w.notice.clone();
        assert!(w
            .control_response(&answer)
            .contains("\terror\tunavailable\t"));
        assert_eq!(w.control_response(&state), before);
        assert_eq!(w.notice, notice);

        let (mut scratch, peer, device) = seat_fixture();
        send_map(&mut scratch, &peer, device, &map_file());
        focus(&mut scratch, device);
        key(&mut scratch, device, 30);
        for quitting in [false, true] {
            if quitting {
                scratch.close();
            }
            let before = scratch.control_response(&state);
            let notice = scratch.notice.clone();
            assert!(scratch
                .control_response(&answer)
                .contains("\terror\tunavailable\t"));
            assert_eq!(scratch.control_response(&state), before);
            assert_eq!(scratch.notice, notice);
        }
        for chord in ["C-o", "C-f", "C-h", "F6", "F10"] {
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            w.chord(chord, false).unwrap();
            // Match the live revision so path prompts refuse the answer kind.
            let answer =
                crate::control::Request::parse(b"1\t1\tdialog-answer\t1\t1\t0\tdiscard").unwrap();
            let before = w.control_response(&state);
            let notice = w.notice.clone();
            assert!(w
                .control_response(&answer)
                .contains("\terror\tunavailable\t"));
            assert_eq!(w.control_response(&state), before);
            assert_eq!(w.notice, notice);
        }
    }

    #[test]
    fn physical_discard_retains_close_completion_failure_diagnostic() {
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.chord("a", false).unwrap();
        w.close_tab(1, 1);
        assert!(w.close_answer_visible());
        w.ui.generation_for_test(u64::MAX);
        w.close_chord("C-d", false);
        assert!(w.closing.is_none());
        assert!(!w.client.closed());
        assert_eq!(w.notice.as_deref(), Some("Close cancelled: exhausted"));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "a");
        assert!(w.ui.editor().document(1).unwrap().dirty());
    }

    #[test]
    fn remote_cancel_drops_close_path_and_never_cancels_an_accepted_save() {
        let request = |action: &str| {
            crate::control::Request::parse(
                format!("1\t1\tdialog-answer\t1\t2\t1\t{action}").as_bytes(),
            )
            .unwrap()
        };
        let (mut path_window, _peer) = file_dialog_fixture();
        configure(&mut path_window, 800, 600);
        path_window.ui.dispatch(Event::New).unwrap();
        path_window.chord("a", false).unwrap();
        path_window.close_tab(2, 1);
        path_window.close_chord("C-s", false);
        assert!(path_window
            .control_dialog_fields()
            .ends_with("dialog=1,close-tab,path,2,1,cancel+path"));
        let before = path_window.control_dialog_fields();
        assert!(path_window
            .control_response(&request("discard"))
            .contains("\terror\tunavailable\t"));
        assert_eq!(path_window.control_dialog_fields(), before);
        assert_eq!(
            path_window.control_response(&request("cancel")),
            "1\t1\tok\t"
        );
        assert!(path_window.prompt.is_none() && path_window.closing.is_none());
        assert_eq!(path_window.ui.editor().document(2).unwrap().text(), "a");

        let directory = DialogDirectory::new();
        let path = directory.path("document");
        std::fs::write(&path, b"disk").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        w.files.as_mut().unwrap().open(path.clone()).unwrap();
        finish_file(&mut w);
        w.chord("a", false).unwrap();
        w.close_tab(2, 1);
        w.close_chord("C-s", false);
        assert!(w.files.as_ref().unwrap().busy());
        assert!(w
            .control_dialog_fields()
            .contains("dialog=1,close-tab,saving,2,1,cancel"));
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let before = w.control_response(&state);
        assert!(w
            .control_response(&request("discard"))
            .contains("\terror\tunavailable\t"));
        assert_eq!(w.control_response(&state), before);
        assert_eq!(w.control_response(&request("cancel")), "1\t1\tok\t");
        assert!(w.closing.is_none() && !w.closing_save);
        assert!(w.files.as_ref().unwrap().busy());
        w.chord("b", false).unwrap();
        finish_file(&mut w);
        assert_eq!(std::fs::read(&path).unwrap(), b"adisk");
        assert_eq!(w.ui.editor().document(2).unwrap().text(), "abdisk");
        assert!(w.ui.editor().document(2).unwrap().dirty());
        assert!(!w.client.closed());
    }

    #[test]
    fn remote_close_counter_and_edit_undo_races_never_grant_discard() {
        let (mut w, _peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        let close = crate::control::Request::parse(b"1\t1\tclose-tab\t1\t1").unwrap();
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        w.ui.generation_for_test(u64::MAX - 1);
        let before = w.control_response(&state);
        assert!(w.control_response(&close).contains("\terror\texhausted\t"));
        assert_eq!(w.control_response(&state), before);
        assert!(w.closing.is_none());
        let (mut w, _peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        assert_eq!(w.control_response(&close), "1\t1\tok\tdialog\t1");
        let discard =
            crate::control::Request::parse(b"1\t2\tdialog-answer\t1\t1\t1\tdiscard").unwrap();
        w.ui.generation_for_test(u64::MAX);
        let before = w.control_response(&state);
        assert!(w
            .control_response(&discard)
            .contains("\terror\texhausted\t"));
        assert_eq!(w.control_response(&state), before);
        assert!(w
            .closing
            .as_ref()
            .unwrap()
            .next(w.ui.editor())
            .unwrap()
            .is_some());
        let (mut w, _peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        assert_eq!(w.control_response(&close), "1\t1\tok\tdialog\t1");
        // Inject a validated model transition to exercise the coordinator's late guard.
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 1,
            command: td_ui::editor_model::Command::Insert("b".into()),
        })
        .unwrap();
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 2,
            command: td_ui::editor_model::Command::Undo,
        })
        .unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "a");
        let before = w.control_response(&state);
        assert!(before.contains("dialog=1,close-tab,invalid,-,-,-"));
        assert!(w
            .control_response(&discard)
            .contains("\terror\tstale-revision\t"));
        assert_eq!(w.control_response(&state), before);
        assert!(!w.client.closed());
    }

    #[test]
    fn native_spelling_job_socket_refusals_preserve_modal_and_capacity_state() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        w.chord("C-f", false).unwrap();
        let before = job_request(&mut w, &peer, &path, "1\t0\tstate");
        assert!(
            job_request(&mut w, &peer, &path, "1\t1\tcheck-spelling\t99\t99")
                .contains("\terror\tunavailable\t")
        );
        assert_eq!(job_request(&mut w, &peer, &path, "1\t0\tstate"), before);
        w.chord("Escape", false).unwrap();
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        let scan = w.spelling.start(w.ui.editor(), 1, 0).unwrap();
        // Synthetic registry saturation: native one-scan use cannot fill it with pending rows.
        for _ in 0..64 {
            let id = w.control_jobs.begin(1, 0).unwrap();
            w.control_jobs.started(id, Ok(scan)).unwrap();
        }
        let before = job_request(&mut w, &peer, &path, "1\t0\tstate");
        assert!(
            job_request(&mut w, &peer, &path, "1\t2\tcheck-spelling\t1\t0")
                .contains("\terror\tlimit\t")
        );
        assert_eq!(job_request(&mut w, &peer, &path, "1\t0\tstate"), before);
        w.stop_control();
    }

    #[test]
    fn native_remote_new_returns_stable_ids_and_preserves_other_tabs() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        let old = format!("{:?}", w.ui.editor().document(1).unwrap());
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.chord("F7", false).unwrap();
        w.end_turn(w.clock, false).unwrap();
        w.ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        w.chord("C-x", false).unwrap();
        assert!(crate::control::state(&w.ui)
            .unwrap()
            .contains("\tprefix=1\t"));
        w.event(message(SHM, 0, &[1])).unwrap();
        configure(&mut w, 800, 600);
        w.draw().unwrap();
        drain(&peer);
        let pixels = w.client.pixels().to_vec();
        let generation = w.frames.generation().unwrap();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        let mut client = control_client(&path, b"1\t1\tnew");
        assert_eq!(control_answer(&mut w, &mut client, &peer), "1\t1\tok\t2");
        assert_eq!(w.ui.editor().active(), Some(2));
        assert_eq!(format!("{:?}", w.ui.editor().document(1).unwrap()), old);
        let new = w.ui.editor().document(2).unwrap();
        assert_eq!(new.text(), "");
        assert_eq!(new.revision(), 0);
        assert_eq!(
            new.selection(),
            td_ui::editor_model::Selection {
                anchor: 0,
                caret: 0
            }
        );
        assert_eq!(new.history_depth(), (0, 0));
        assert!(!new.dirty());
        assert!(crate::control::state(&w.ui)
            .unwrap()
            .contains("\ttab=2,0,0,0,0,0,0,72,0,lf\t"));
        assert!(w
            .control_response(&crate::control::Request::parse(b"1\t0\tstate").unwrap())
            .contains("\tprefix=0\t"));
        assert!(w.frames.generation().unwrap() > generation);
        done(&mut w);
        w.draw().unwrap();
        drain(&peer);
        assert_ne!(w.client.pixels(), pixels);
        assert_eq!(w.files.as_ref().unwrap().labels().count(), 0);
        let marks = w.spelling.snapshot(w.ui.editor(), 1, 1).unwrap();
        assert_eq!(marks.status, crate::spelling::ScanStatus::Complete);
        assert_eq!(marks.marks.len(), 1);
        assert_eq!(marks.marks.first(), Some(&(0..1)));
        // The response names its tab even if physical New runs before state.
        w.ui.dispatch(Event::Profile(Profile::Windows)).unwrap();
        w.chord("C-n", false).unwrap();
        assert_eq!(w.ui.editor().active(), Some(3));
        let mut client = control_client(&path, b"1\t2\tselect-tab\t2\t0");
        assert_eq!(control_answer(&mut w, &mut client, &peer), "1\t2\tok\t");
        assert_eq!(w.ui.editor().active(), Some(2));
        // Exercise the real model cap, not a test-only admission exception.
        for id in 4..=64 {
            let request = crate::control::Request::parse(b"1\t3\tnew").unwrap();
            assert_eq!(w.control_response(&request), format!("1\t3\tok\t{id}"));
        }
        w.ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        w.chord("C-x", false).unwrap();
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let before = w.control_response(&state);
        let mut client = control_client(&path, b"1\t4\tnew");
        assert!(control_answer(&mut w, &mut client, &peer).contains("\terror\tlimit\t"));
        assert_eq!(w.control_response(&state), before);
        assert_eq!(w.ui.editor().tabs().count(), 64);
        assert_eq!(format!("{:?}", w.ui.editor().document(1).unwrap()), old);
        w.stop_control();
    }

    #[test]
    fn remote_new_preserves_an_inactive_scan_and_real_file_association() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let document = directory.path("document");
        let text = "wrong ".repeat(2048);
        std::fs::write(&document, &text).unwrap();
        let (mut w, peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(document.clone()).unwrap();
        finish_file(&mut w);
        w.chord("a", false).unwrap();
        let edited = w.ui.editor().document(2).unwrap().text().to_owned();
        let labels = w
            .files
            .as_ref()
            .unwrap()
            .labels()
            .map(|(id, label)| (id, label.to_owned()))
            .collect::<Vec<_>>();
        assert_eq!(labels.len(), 1);
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t1\tcheck-spelling\t2\t1"),
            "1\t1\tpending\t1"
        );
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t2\tnew"),
            "1\t2\tok\t3"
        );
        assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
            .contains("job=1,spelling,2,1,1,pending,-"));
        assert_eq!(
            w.files
                .as_ref()
                .unwrap()
                .labels()
                .map(|(id, label)| (id, label.to_owned()))
                .collect::<Vec<_>>(),
            labels
        );
        assert_eq!(std::fs::read_to_string(&document).unwrap(), text);
        for _ in 0..32 {
            if !w.spelling.running() {
                break;
            }
            w.end_turn(w.clock, false).unwrap();
        }
        assert!(!w.spelling.running());
        assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
            .contains("job=1,spelling,2,1,1,complete,-"));
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t3\tselect-tab\t2\t1"),
            "1\t3\tok\t"
        );
        w.chord("C-s", false).unwrap();
        assert!(w.prompt.is_none()); // Existing association, not Save As.
        finish_file(&mut w);
        assert_eq!(std::fs::read_to_string(&document).unwrap(), edited);
        assert!(!w.ui.editor().document(2).unwrap().dirty());
        assert!(!w.ui.editor().document(3).unwrap().dirty());
        assert_eq!(w.ui.editor().document(3).unwrap().text(), "");
        w.stop_control();
    }

    #[test]
    fn native_spelling_jobs_report_admission_completion_cancellation_and_history() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        let text = "known bad ".repeat(2048);
        w.ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        w.ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        w.chord("C-x", false).unwrap();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t1\tcheck-spelling\t2\t0"),
            "1\t1\tpending\t1"
        );
        let state = job_request(&mut w, &peer, &path, "1\t0\tstate");
        assert!(state.contains("job=1,spelling,2,0,0,error,unavailable"));
        assert!(state.contains("\tprefix=0\t"));
        assert_eq!(w.ui.editor().document(2).unwrap().text(), text);
        assert!(w.notice.as_ref().unwrap().contains("no dictionary"));
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t2\tcheck-spelling\t2\t0"),
            "1\t2\tpending\t2"
        );
        let state = job_request(&mut w, &peer, &path, "1\t0\tstate");
        assert!(state.contains("job=2,spelling,2,0,1,pending,-"));
        assert_eq!(
            job_request(
                &mut w,
                &peer,
                &path,
                "1\t3\tspelling-results\t2\t0\t1\t0\t2"
            ),
            "1\t3\tok\t2\t0\t1\tchecking\t0\t0\t-\t-\t-\t-\t-"
        );
        w.event(message(WM, 0, &[77])).unwrap();
        assert!(drain(&peer).0.contains(&message(WM, 3, &[77])));
        w.chord("F7", false).unwrap(); // An ordinary recheck cancels the old remote job.
        assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
            .contains("job=2,spelling,2,0,1,cancelled,-"));
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t4\tcheck-spelling\t2\t0"),
            "1\t4\tpending\t3"
        );
        w.chord("Escape", false).unwrap();
        w.end_turn(w.clock, false).unwrap();
        assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
            .contains("job=3,spelling,2,0,3,cancelled,-"));
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t5\tcheck-spelling\t2\t0"),
            "1\t5\tpending\t4"
        );
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t6\tinsert\t2\t0\t0\t0\t62"),
            "1\t6\tok\t"
        );
        assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
            .contains("job=4,spelling,2,0,4,error,stale-revision"));
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t7\tcheck-spelling\t2\t1"),
            "1\t7\tpending\t5"
        );
        for _ in 0..32 {
            if !w.spelling.running() {
                break;
            }
            w.end_turn(w.clock, false).unwrap();
        }
        assert!(!w.spelling.running());
        assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
            .contains("job=5,spelling,2,1,5,complete,-"));
        assert!(job_request(
            &mut w,
            &peer,
            &path,
            "1\t8\tspelling-results\t2\t1\t5\t0\t2"
        )
        .contains("\t5\tcomplete\t2\t2049\t4096\t2049\t0\t0\t"));
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t9\tundo\t2\t1"),
            "1\t9\tok\t"
        );
        assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
            .contains("job=5,spelling,2,1,5,complete,-"));
        assert_eq!(
            job_request(&mut w, &peer, &path, "1\t10\tcheck-spelling\t2\t2"),
            "1\t10\tpending\t6"
        );
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"bad").unwrap());
        w.end_turn(w.clock, false).unwrap();
        assert!(job_request(&mut w, &peer, &path, "1\t0\tstate")
            .contains("job=6,spelling,2,2,6,cancelled,-"));
        let before = job_request(&mut w, &peer, &path, "1\t0\tstate");
        for (command, code) in [
            ("check-spelling\t1\t0", "invalid-argument"),
            ("check-spelling\t2\t0", "stale-revision"),
            ("check-spelling\t99\t0", "missing-tab"),
        ] {
            assert!(
                job_request(&mut w, &peer, &path, &format!("1\t11\t{command}"))
                    .contains(&format!("\terror\t{code}\t"))
            );
            assert_eq!(job_request(&mut w, &peer, &path, "1\t0\tstate"), before);
        }
        w.chord("C-x", false).unwrap();
        w.control_jobs = crate::control_jobs::Jobs::after(u64::MAX);
        let before = job_request(&mut w, &peer, &path, "1\t0\tstate");
        assert!(
            job_request(&mut w, &peer, &path, "1\t12\tcheck-spelling\t2\t2")
                .contains("\terror\texhausted\t")
        );
        assert_eq!(job_request(&mut w, &peer, &path, "1\t0\tstate"), before);
        w.stop_control();
    }

    #[test]
    fn native_control_socket_edits_share_keyboard_history_and_reject_stale_selection() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        let mut client = control_client(&path, b"1\t30\tinsert\t1\t0\t0\t0\t61cebb");
        assert_eq!(control_answer(&mut w, &mut client, &peer), "1\t30\tok\t");
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "aλ");
        w.chord("C-z", false).unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "");
        let mut client = control_client(&path, b"1\t31\tredo\t1\t2");
        assert_eq!(control_answer(&mut w, &mut client, &peer), "1\t31\tok\t");
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "aλ");
        let mut client = control_client(&path, b"1\t32\tinsert\t1\t1\t3\t3\t62");
        assert!(control_answer(&mut w, &mut client, &peer).contains("\terror\tstale-revision\t"));
        w.chord("Home", false).unwrap();
        let mut client = control_client(&path, b"1\t33\tinsert\t1\t3\t3\t3\t62");
        assert!(control_answer(&mut w, &mut client, &peer).contains("\terror\tinvalid-argument\t"));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "aλ");
        w.chord("C-f", false).unwrap();
        let mut client = control_client(&path, b"1\t34\tdelete\t1\t3\t0\t0");
        assert!(control_answer(&mut w, &mut client, &peer).contains("\terror\tunavailable\t"));
        assert!(w.search.is_some());
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "aλ");
    }

    #[test]
    fn native_control_edits_match_both_key_profiles_and_pixels() {
        use std::os::unix::fs::PermissionsExt;
        for profile in [Profile::Windows, Profile::Emacs] {
            let directory = DialogDirectory::new();
            std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
            let path = directory.path("control");
            let (mut remote, peer) = file_dialog_fixture();
            let (mut local, local_peer) = file_dialog_fixture();
            for w in [&mut remote, &mut local] {
                w.ui.dispatch(Event::Profile(profile)).unwrap();
                configure(w, 800, 600);
                w.event(message(SHM, 0, &[1])).unwrap();
                w.draw().unwrap();
            }
            drain(&peer);
            drain(&local_peer);
            let before = remote.client.pixels().to_vec();
            remote.control = Some(
                crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                    .unwrap(),
            );
            let mut client = control_client(&path, b"1\t1\tinsert\t1\t0\t0\t0\t61");
            assert_eq!(
                control_answer(&mut remote, &mut client, &peer),
                "1\t1\tok\t"
            );
            let device = local.client.keyboard().unwrap();
            key(&mut local, device, 30); // Real translated 'a', not a direct edit.
            assert_eq!(
                crate::control::state(&remote.ui),
                crate::control::state(&local.ui)
            );
            for (w, p) in [(&mut remote, &peer), (&mut local, &local_peer)] {
                done(w);
                w.draw().unwrap();
                drain(p);
            }
            assert_ne!(remote.client.pixels(), before);
            assert_eq!(remote.client.pixels(), local.client.pixels());
            // A remote Undo must restore the same saved state as a logical key.
            let mut client = control_client(&path, b"1\t2\tundo\t1\t1");
            assert_eq!(
                control_answer(&mut remote, &mut client, &peer),
                "1\t2\tok\t"
            );
            local
                .chord(
                    if profile == Profile::Windows {
                        "C-z"
                    } else {
                        "C-/"
                    },
                    false,
                )
                .unwrap();
            assert_eq!(
                crate::control::state(&remote.ui),
                crate::control::state(&local.ui)
            );
            assert!(!remote.ui.editor().document(1).unwrap().dirty());
        }
    }

    #[test]
    fn native_control_socket_selects_tabs_ranges_deletes_and_fills_atomically() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Load("one   two\nthree λ".as_bytes()))
            .unwrap();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        for (command, text) in [
            ("fill-paragraph\t2\t0\t0\t0", "one two three λ"),
            ("undo\t2\t1", "one   two\nthree λ"),
            ("select-range\t2\t2\t18\t16", "one   two\nthree λ"),
            ("delete\t2\t2\t18\t16", "one   two\nthree "),
            ("select-tab\t1\t0", "one   two\nthree "),
        ] {
            let mut client = control_client(&path, format!("1\t1\t{command}").as_bytes());
            assert_eq!(
                control_answer(&mut w, &mut client, &peer),
                "1\t1\tok\t",
                "{command}"
            );
            assert_eq!(w.ui.editor().document(2).unwrap().text(), text);
        }
        assert_eq!(w.ui.editor().active(), Some(1));
        let mut client = control_client(&path, b"1\t2\tundo\t2\t3");
        assert!(control_answer(&mut w, &mut client, &peer).contains("\terror\tinvalid-argument\t"));
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "");
        assert_eq!(
            w.ui.editor().document(2).unwrap().text(),
            "one   two\nthree "
        );
    }

    #[test]
    fn remote_selection_cancels_paste_and_repeat_only_after_success() {
        let (mut w, peer, keyboard, device) = clipboard_fixture();
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        w.clipboard_request("paste", 1, 0).unwrap();
        let (_, _writer) = drain(&peer);
        let before = crate::control::state(&w.ui);
        let refused = crate::control::Request::parse(b"1\t1\tselect-range\t1\t9\t0\t0").unwrap();
        assert!(w
            .control_response(&refused)
            .contains("\terror\tstale-revision\t"));
        assert!(w.clipboard.incoming.is_some());
        assert_eq!(crate::control::state(&w.ui), before);
        // Successful semantic selection cancels even a value-identical paste target.
        let accepted = crate::control::Request::parse(b"1\t2\tselect-range\t1\t0\t2\t0").unwrap();
        assert_eq!(w.control_response(&accepted), "1\t2\tok\t");
        assert!(w.clipboard.incoming.is_none());
        assert_eq!(
            w.notice.as_deref(),
            Some("Paste cancelled: remote control command accepted.")
        );
        w.event(message(keyboard, 5, &[20, 10])).unwrap();
        w.event(message(keyboard, 3, &[1, 0, 30, 1])).unwrap();
        assert!(w.client.repeat(w.clock + 20).unwrap().is_some());
        let revision = w.ui.editor().document(1).unwrap().revision();
        let request =
            crate::control::Request::parse(format!("1\t3\tselect-tab\t1\t{revision}").as_bytes())
                .unwrap();
        assert_eq!(w.control_response(&request), "1\t3\tok\t");
        assert!(w.client.repeat(w.clock + 100).unwrap().is_none());
    }

    #[test]
    fn remote_edits_refuse_native_prompts_and_menu_without_dismissing_or_confirming() {
        for chord in ["C-o", "C-w", "C-f", "F6", "C-h", "F10"] {
            let (mut w, _peer) = file_dialog_fixture();
            w.chord("a", false).unwrap();
            w.chord(chord, false).unwrap();
            assert!(w.pointer_modal() || w.menu.is_some(), "{chord}");
            let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
            let before = w.control_response(&state);
            let notice = w.notice.clone();
            for command in [
                "save\t1\t1",
                "save-as\t1\t1\t61",
                "open\t61",
                "new",
                "close-tab\t1\t1",
                "quit",
                "select-tab\t1\t1",
                "select-range\t1\t1\t0\t0",
                "insert\t1\t1\t1\t1\t62",
                "delete\t1\t1\t1\t1",
                "undo\t1\t1",
                "redo\t1\t1",
                "fill-paragraph\t1\t1\t1\t1",
                "set-auto-fill\t1\t1\t1",
                "set-fill-column\t1\t1\t40",
                "go-to-line\t1\t1\t1",
                "set-key-profile\t1\t1\temacs",
                "find\t1\t1\t1\t1\t61\t0\t1",
                "replace\t1\t1\t61\t62",
                "check-spelling\t1\t1",
            ] {
                let request =
                    crate::control::Request::parse(format!("1\t1\t{command}").as_bytes()).unwrap();
                assert!(
                    w.control_response(&request)
                        .contains("\terror\tunavailable\t"),
                    "{chord}: {command}"
                );
                assert_eq!(w.control_response(&state), before);
                assert_eq!(w.notice, notice);
            }
            assert_eq!(w.ui.editor().document(1).unwrap().text(), "a");
        }
    }

    #[test]
    fn remote_edit_refuses_quitting_through_the_shared_modal_guard() {
        let (mut w, peer, device) = seat_fixture();
        send_map(&mut w, &peer, device, &map_file());
        focus(&mut w, device);
        key(&mut w, device, 30);
        w.close(); // Scratch's real dirty-close path sets quitting, not closing.
        assert!(w.quitting && !w.client.closed() && w.closing.is_none());
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let before = w.control_response(&state);
        for command in [
            format!("undo\t{tab}\t{revision}"),
            format!("check-spelling\t{tab}\t{revision}"),
            "new".into(),
        ] {
            let request =
                crate::control::Request::parse(format!("1\t1\t{command}").as_bytes()).unwrap();
            assert!(w
                .control_response(&request)
                .contains("\terror\tunavailable\t"));
            assert_eq!(w.control_response(&state), before);
        }
        assert!(w.quitting && !w.client.closed());
    }

    #[test]
    fn remote_edits_invalidate_spelling_without_rechecking_and_preserve_disk_bytes() {
        let directory = DialogDirectory::new();
        let path = directory.path("document");
        std::fs::write(&path, b"wrong").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.files.as_mut().unwrap().open(path.clone()).unwrap();
        finish_file(&mut w);
        let tab = w.ui.editor().active().unwrap();
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.chord("F7", false).unwrap();
        w.end_turn(w.clock, false).unwrap();
        assert_eq!(w.spelling.view(w.ui.editor()).1.len(), 1);
        assert_eq!(w.spelling.view(w.ui.editor()).1.first(), Some(&(0..5)));
        let request =
            crate::control::Request::parse(format!("1\t1\tinsert\t{tab}\t0\t0\t0\t61").as_bytes())
                .unwrap();
        assert_eq!(w.control_response(&request), "1\t1\tok\t");
        assert!(w.spelling.view(w.ui.editor()).1.is_empty());
        assert!(!w.spelling.running());
        assert_eq!(std::fs::read(path).unwrap(), b"wrong");
        assert!(w.ui.editor().document(tab).unwrap().dirty());
    }

    #[test]
    fn native_control_modes_drive_key_bindings_without_changing_text_or_spelling() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        let text = "one two three four five\nbad";
        w.ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        let tab = w.ui.editor().active().unwrap();
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.chord("F7", false).unwrap();
        w.end_turn(w.clock, false).unwrap();
        let marks = w.spelling.view(w.ui.editor()).1.to_vec();
        assert!(!marks.is_empty());
        w.event(message(SHM, 0, &[1])).unwrap();
        configure(&mut w, 800, 600);
        w.draw().unwrap();
        drain(&peer);
        let pixels = w.client.pixels().to_vec();
        let generation = w.frames.generation().unwrap();
        for (id, command, value) in [
            (1, "set-auto-fill", "1"),
            (2, "set-fill-column", "20"),
            (3, "go-to-line", "2"),
            (4, "set-key-profile", "emacs"),
        ] {
            let mut client = control_client(
                &path,
                format!("1\t{id}\t{command}\t{tab}\t0\t{value}").as_bytes(),
            );
            assert_eq!(
                control_answer(&mut w, &mut client, &peer),
                format!("1\t{id}\tok\t")
            );
        }
        let doc = w.ui.editor().document(tab).unwrap();
        assert!(doc.auto_fill());
        assert_eq!(doc.fill_column(), 20);
        assert_eq!(
            doc.selection(),
            td_ui::editor_model::Selection {
                anchor: 24,
                caret: 24
            }
        );
        assert_eq!(doc.text(), text);
        assert_eq!(doc.revision(), 0);
        assert_eq!(doc.history_depth(), (0, 0));
        assert!(!doc.dirty());
        assert!(w.frames.generation().unwrap() > generation);
        done(&mut w);
        w.draw().unwrap();
        drain(&peer);
        assert_ne!(w.client.pixels(), pixels); // No physical chord has intervened.
        w.chord("Right", false).unwrap();
        w.chord("Right", false).unwrap();
        assert_eq!(w.ui.editor().document(tab).unwrap().selection().caret, 26);
        w.chord("C-a", false).unwrap(); // Emacs: logical line beginning.
        assert_eq!(
            w.ui.editor().document(tab).unwrap().selection(),
            td_ui::editor_model::Selection {
                anchor: 24,
                caret: 24
            }
        );
        w.chord("C-x", false).unwrap();
        assert!(crate::control::state(&w.ui)
            .unwrap()
            .contains("\tprefix=1\t"));
        let mut client = control_client(
            &path,
            format!("1\t5\tset-key-profile\t{tab}\t0\twindows").as_bytes(),
        );
        assert_eq!(control_answer(&mut w, &mut client, &peer), "1\t5\tok\t");
        assert!(crate::control::state(&w.ui)
            .unwrap()
            .contains("\tprefix=0\t"));
        w.chord("C-a", false).unwrap(); // Windows: select all.
        assert_eq!(
            w.ui.editor().document(tab).unwrap().selection(),
            td_ui::editor_model::Selection {
                anchor: 0,
                caret: text.len()
            }
        );
        assert_eq!(w.spelling.view(w.ui.editor()).1, marks);
        assert!(!w.spelling.running());
        let mut client = control_client(
            &path,
            format!("1\t6\tselect-range\t{tab}\t0\t23\t23").as_bytes(),
        );
        assert_eq!(control_answer(&mut w, &mut client, &peer), "1\t6\tok\t");
        w.chord("Space", false).unwrap(); // The remote Auto Fill/column controls affect typing.
        let doc = w.ui.editor().document(tab).unwrap();
        assert_eq!(doc.text(), "one two three four\nfive \nbad");
        assert_eq!(doc.history_depth(), (1, 0));
        w.stop_control();
    }

    #[test]
    fn native_idempotent_mode_admission_cancels_paste_and_requests_redraw() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        assert!(!w.ui.editor().document(1).unwrap().auto_fill());
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        w.clipboard_request("paste", 1, 0).unwrap();
        let (_, _writer) = drain(&peer);
        assert!(w.clipboard.incoming.is_some());
        let generation = w.frames.generation().unwrap();
        let request = crate::control::Request::parse(b"1\t1\tset-auto-fill\t1\t0\t0").unwrap();
        assert_eq!(w.control_response(&request), "1\t1\tok\t");
        assert!(w.clipboard.incoming.is_none());
        assert_eq!(
            w.notice.as_deref(),
            Some("Paste cancelled: remote control command accepted.")
        );
        assert!(w.frames.generation().unwrap() > generation);
        assert!(!w.ui.editor().document(1).unwrap().auto_fill());
        assert_eq!(w.ui.editor().document(1).unwrap().revision(), 0);
    }

    #[test]
    fn native_remote_search_replacement_and_undo_preserve_the_shared_paths() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Load("λ bad λ bad".as_bytes()))
            .unwrap();
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.chord("F7", false).unwrap();
        w.end_turn(w.clock, false).unwrap();
        let marks = w.spelling.view(w.ui.editor()).1.to_vec();
        assert!(!marks.is_empty());
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        w.find(2, 0, "λ", true);
        assert_eq!(
            w.notice.as_deref(),
            Some("Reached start; repeat this search to wrap.")
        );
        let mut noop = control_client(&path, b"1\t90\treplace\t2\t0\t6d697373696e67\t78");
        assert_eq!(control_answer(&mut w, &mut noop, &peer), "1\t90\tok\t");
        assert_eq!(w.searches.query(), "λ");
        w.find(2, 0, "λ", true);
        assert_eq!(w.notice.as_deref(), Some("Search wrapped; match found."));
        let mut reset = control_client(&path, b"1\t91\tselect-range\t2\t0\t0\t0");
        assert_eq!(control_answer(&mut w, &mut reset, &peer), "1\t91\tok\t");
        w.event(message(SHM, 0, &[1])).unwrap();
        configure(&mut w, 800, 600);
        w.draw().unwrap();
        drain(&peer);
        let pixels = w.client.pixels().to_vec();
        for (id, command) in [
            (1, "find\t2\t0\t0\t0\t626164\t0\t0"),
            (2, "find\t2\t0\t3\t6\t626164\t0\t0"),
        ] {
            let mut client = control_client(&path, format!("1\t{id}\t{command}").as_bytes());
            assert_eq!(
                control_answer(&mut w, &mut client, &peer),
                format!("1\t{id}\tok\t")
            );
        }
        assert_eq!(
            w.ui.editor().document(2).unwrap().selection().range(),
            10..13
        );
        assert_eq!(w.spelling.view(w.ui.editor()).1, marks);
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let before = w.control_response(&state);
        let mut missing = control_client(&path, b"1\t3\tfind\t2\t0\t10\t13\t626164\t0\t0");
        assert_eq!(
            control_answer(&mut w, &mut missing, &peer),
            "1\t3\terror\tno-match\t6e6f2d6d61746368"
        );
        assert_eq!(w.control_response(&state), before);
        let mut wrapped = control_client(&path, b"1\t4\tfind\t2\t0\t10\t13\t626164\t0\t1");
        assert_eq!(control_answer(&mut w, &mut wrapped, &peer), "1\t4\tok\t");
        assert_eq!(w.ui.editor().document(2).unwrap().selection().range(), 3..6);
        assert_eq!(w.searches.query(), "λ"); // Semantic search neither seeds nor clears F3 history.
        done(&mut w);
        w.draw().unwrap();
        drain(&peer);
        assert_ne!(w.client.pixels(), pixels); // Selection-only redraw retains marks.
        let mut replace = control_client(&path, b"1\t5\treplace\t2\t0\t626164\t676f6f64");
        assert_eq!(control_answer(&mut w, &mut replace, &peer), "1\t5\tok\t");
        let doc = w.ui.editor().document(2).unwrap();
        assert_eq!(doc.text(), "λ good λ good");
        assert_eq!(
            doc.selection(),
            td_ui::editor_model::Selection {
                anchor: 15,
                caret: 15
            }
        );
        assert_eq!(doc.revision(), 1);
        assert_eq!(doc.history_depth(), (1, 0));
        assert!(w.spelling.view(w.ui.editor()).1.is_empty());
        assert!(!w.spelling.running());
        let mut undo = control_client(&path, b"1\t6\tundo\t2\t1");
        assert_eq!(control_answer(&mut w, &mut undo, &peer), "1\t6\tok\t");
        let doc = w.ui.editor().document(2).unwrap();
        assert_eq!(doc.text(), "λ bad λ bad");
        assert_eq!(doc.selection().range(), 3..6);
        assert!(!doc.dirty());
        assert_eq!(doc.revision(), 2);
        let mut stale = control_client(&path, b"1\t7\treplace\t2\t0\t626164\t78");
        assert!(control_answer(&mut w, &mut stale, &peer).contains("\terror\tstale-revision\t"));
        w.find(2, 2, "bad", true);
        assert_eq!(
            w.notice.as_deref(),
            Some("Reached start; repeat this search to wrap.")
        );
        // Two admissions in one outer turn: no tick may repair invalidation.
        let moved = crate::control::Request::parse(b"1\t92\tfind\t2\t2\t3\t6\tcebb\t0\t0").unwrap();
        assert_eq!(w.control_response(&moved), "1\t92\tok\t");
        let reset = crate::control::Request::parse(b"1\t93\tselect-range\t2\t2\t3\t6").unwrap();
        assert_eq!(w.control_response(&reset), "1\t93\tok\t");
        w.find(2, 2, "bad", true);
        assert_eq!(
            w.notice.as_deref(),
            Some("Reached start; repeat this search to wrap.")
        );
        w.stop_control();
    }

    #[test]
    fn native_control_socket_spelling_pages_match_marks_and_survive_modals() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        w.ui.dispatch(Event::Load("naïve bad wrong".as_bytes()))
            .unwrap();
        let tab = w.ui.editor().active().unwrap();
        let mut client = control_client(
            &path,
            format!("1\t0\tspelling-results\t{tab}\t0\t0\t0\t1").as_bytes(),
        );
        assert_eq!(
            control_answer(&mut w, &mut client, &peer),
            format!("1\t0\tok\t{tab}\t0\t0\tno-dictionary\t0\t0\t-\t-\t-\t-\t-")
        );
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.chord("F7", false).unwrap();
        let pending = crate::control::Request::parse(
            format!("1\t1\tspelling-results\t{tab}\t0\t0\t0\t1").as_bytes(),
        )
        .unwrap();
        assert!(w
            .control_response(&pending)
            .contains("\t1\tchecking\t0\t0\t-\t-\t-\t-\t-"));
        while w.spelling.running() {
            w.end_turn(w.clock, false).unwrap();
        }
        assert_eq!(w.spelling.view(w.ui.editor()).1, &[7..10, 11..16]);
        w.chord("C-f", false).unwrap();
        let state = crate::control::Request::parse(b"1\t0\tstate").unwrap();
        let before = w.control_response(&state);
        let notice = w.notice.clone();
        let mut client = control_client(
            &path,
            format!("1\t1\tspelling-results\t{tab}\t0\t0\t0\t1").as_bytes(),
        );
        assert_eq!(
            control_answer(&mut w, &mut client, &peer),
            format!("1\t1\tok\t{tab}\t0\t1\tcomplete\t1\t2\t2\t2\t1\t0\t7,10")
        );
        let mut client = control_client(
            &path,
            format!("1\t2\tspelling-results\t{tab}\t0\t1\t1\t1").as_bytes(),
        );
        assert_eq!(
            control_answer(&mut w, &mut client, &peer),
            format!("1\t2\tok\t{tab}\t0\t1\tcomplete\t2\t2\t2\t2\t1\t0\t11,16")
        );
        assert_eq!(w.control_response(&state), before);
        assert_eq!(w.notice, notice);
        assert!(w.search.is_some());
        w.chord("Escape", false).unwrap();
        let mut client = control_client(
            &path,
            format!("1\t3\tinsert\t{tab}\t0\t0\t0\t78").as_bytes(),
        );
        assert_eq!(control_answer(&mut w, &mut client, &peer), "1\t3\tok\t");
        let mut client = control_client(
            &path,
            format!("1\t4\tspelling-results\t{tab}\t0\t1\t1\t1").as_bytes(),
        );
        assert!(control_answer(&mut w, &mut client, &peer).contains("\terror\tstale-revision\t"));
        let mut client = control_client(
            &path,
            format!("1\t5\tspelling-results\t{tab}\t1\t0\t0\t1").as_bytes(),
        );
        assert_eq!(
            control_answer(&mut w, &mut client, &peer),
            format!("1\t5\tok\t{tab}\t1\t0\tnot-checked\t0\t0\t-\t-\t-\t-\t-")
        );
        assert!(!w.spelling.running());
        assert!(w.spelling.view(w.ui.editor()).1.is_empty());
        w.stop_control();
        assert!(!path.exists());
    }

    #[test]
    fn native_frame_waits_acknowledge_rendered_revisions_not_later_edits_or_releases() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        w.event(message(SHM, 0, &[1])).unwrap();
        configure(&mut w, 800, 600);
        w.draw().unwrap();
        drain(&peer);
        let old = w.frames.capture(&w.ui).unwrap();
        let pixels = w.client.pixels().to_vec();
        let state = crate::control::Request::parse(b"1\t90\tstate").unwrap();
        let before = w.control_response(&state);
        for (id, target) in [(80, 0), (81, u64::MAX)] {
            let mut invalid =
                control_client(&path, format!("1\t{id}\twait-frame\t{target}").as_bytes());
            assert!(control_answer(&mut w, &mut invalid, &peer)
                .starts_with(&format!("1\t{id}\terror\tinvalid-argument\t")));
            assert!(w.frame_waiters.is_empty());
            assert_eq!(w.control_response(&state), before);
        }
        let mut query = control_client(&path, b"1\t90\tstate");
        let response = control_answer(&mut w, &mut query, &peer);
        assert!(response.contains(&format!("\tframe-submitted={}\tframe-completed=-", old)));
        let mut first = control_client(
            &path,
            format!("1\t1\twait-frame\t{}", old.generation()).as_bytes(),
        );
        hold_frame_waits(&mut w, &peer, 1);
        w.chord("a", false).unwrap();
        let target = w.frames.generation().unwrap();
        assert!(target > old.generation());
        let mut second = control_client(&path, format!("1\t2\twait-frame\t{target}").as_bytes());
        hold_frame_waits(&mut w, &peer, 2);
        let mut byte = [0];
        assert_eq!(
            first.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let buffer = w.client.buffers().first().unwrap().id();
        w.event(message(buffer, 0, &[])).unwrap(); // Release alone cannot satisfy either fence.
        w.control_tick();
        assert_eq!(w.frame_waiters.len(), 2);
        assert_eq!(w.client.pixels(), pixels);
        done(&mut w);
        w.control_tick();
        assert_eq!(w.frame_waiters.len(), 1);
        assert_eq!(
            control_answer(&mut w, &mut first, &peer),
            format!("1\t1\tok\t{}", old)
        );
        let mut query = control_client(&path, b"1\t91\tstate");
        assert!(control_answer(&mut w, &mut query, &peer)
            .ends_with(&format!("\tframe-completed={}", old)));
        assert_eq!(
            second.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        w.draw().unwrap();
        drain(&peer);
        let new = w.frames.capture(&w.ui).unwrap();
        assert!(new.generation() >= target);
        assert_ne!(w.client.pixels(), pixels);
        assert_eq!(w.frames.wait(target), Ok(None));
        done(&mut w);
        assert_eq!(
            control_answer(&mut w, &mut second, &peer),
            format!("1\t2\tok\t{}", new)
        );
        let mut query = control_client(&path, b"1\t92\tstate");
        assert!(control_answer(&mut w, &mut query, &peer).contains(&format!(
            "\tframe-submitted={}\tframe-completed={}",
            new, new
        )));
        assert!(w.client.buffers().iter().any(|buffer| buffer.busy())); // Callback is not release.
        w.stop_control();
        assert!(!path.exists());
    }

    fn hold_frame_waits(w: &mut Window, peer: &UnixStream, count: usize) {
        let deadline = Instant::now() + crate::test_wait::LIVENESS;
        while w.frame_waiters.len() != count {
            assert!(Instant::now() < deadline, "frame wait admission");
            w.control_tick();
            drain(peer);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn frame_wait_replies_share_the_two_job_budget_and_shutdown_clears_holds() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        w.event(message(SHM, 0, &[1])).unwrap();
        configure(&mut w, 800, 600);
        w.chord("C-f", false).unwrap();
        w.draw().unwrap();
        drain(&peer);
        let stamp = w.frames.capture(&w.ui).unwrap();
        let mut clients: Vec<_> = (1..=3)
            .map(|id| {
                control_client(
                    &path,
                    format!("1\t{id}\twait-frame\t{}", stamp.generation()).as_bytes(),
                )
            })
            .collect();
        hold_frame_waits(&mut w, &peer, 3);
        let state = crate::control::Request::parse(b"1\t4\tstate").unwrap();
        let before = w.control_response(&state);
        let mut query = control_client(&path, b"1\t4\tstate");
        assert_eq!(control_answer(&mut w, &mut query, &peer), before);
        assert!(w.search.is_some());
        w.event(message(WM, 0, &[918])).unwrap();
        assert!(drain(&peer)
            .0
            .iter()
            .any(|m| m.object == WM && m.opcode == 3));
        done(&mut w);
        w.control_tick();
        assert_eq!(w.frame_waiters.len(), 1);
        w.control_tick();
        assert!(w.frame_waiters.is_empty());
        for (id, client) in (1..=3).zip(&mut clients) {
            assert_eq!(
                control_answer(&mut w, client, &peer),
                format!("1\t{id}\tok\t{}", stamp)
            );
        }
        w.chord("Escape", false).unwrap();
        let target = w.frames.generation().unwrap();
        let mut pending = control_client(&path, format!("1\t5\twait-frame\t{target}").as_bytes());
        hold_frame_waits(&mut w, &peer, 1);
        w.stop_control();
        assert!(w.frame_waiters.is_empty());
        assert_eq!(pending.read(&mut [0]).unwrap(), 0);
        assert!(!path.exists());
    }

    #[test]
    fn native_frame_poison_refuses_edits_drawing_and_turns_then_cleans_holds() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        let target = w.frames.generation().unwrap();
        let _client = control_client(&path, format!("1\t1\twait-frame\t{target}").as_bytes());
        hold_frame_waits(&mut w, &peer, 1);
        let before = crate::control::state(&w.ui).unwrap();
        w.frames = crate::control_frame::Frames::new(core::num::NonZeroU64::MAX);
        w.frames.invalidate(true); // Exercise window wiring at the counter boundary.
        assert_eq!(w.draw(), Err("exhausted".into())); // Unconfigured: no capture fallback.
        let edit = crate::control::Request::parse(b"1\t2\tinsert\t1\t0\t0\t0\t61").unwrap();
        assert!(w.control_response(&edit).contains("\terror\texhausted\t"));
        assert_eq!(crate::control::state(&w.ui).unwrap(), before);
        let result = w.end_turn(w.clock, false);
        assert_eq!(result, Err("exhausted".into()));
        assert_eq!(w.finish_control(result), Err("exhausted".into()));
        assert!(w.frame_waiters.is_empty());
        assert!(w.control.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn frame_wait_deadlines_expire_without_a_callback_or_ui_mutation() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        let target = w.frames.generation().unwrap();
        let before = crate::control::state(&w.ui).unwrap();
        let mut client = control_client(&path, format!("1\t1\twait-frame\t{target}").as_bytes());
        hold_frame_waits(&mut w, &peer, 1);
        let deadline = Instant::now() + crate::test_wait::LIVENESS;
        while !w.frame_waiters.is_empty() {
            assert!(Instant::now() < deadline, "expired frame wait retained");
            w.control_tick();
            std::thread::sleep(Duration::from_millis(10));
        }
        client.set_nonblocking(false).unwrap();
        client
            .set_read_timeout(Some(crate::test_wait::LIVENESS))
            .unwrap();
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        assert_eq!(crate::control::state(&w.ui).unwrap(), before);
        assert_eq!(w.frames.generation().unwrap(), target);
        assert!(w.client.frame_callback().is_none());
        w.stop_control();
    }

    #[test]
    fn native_control_socket_queries_preserve_modal_state_and_revision_checks() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        let socket = td_ui::control_socket::Socket::bind(&path).unwrap();
        w.control = Some(crate::control::Worker::start(socket).unwrap());
        w.chord("a", false).unwrap();
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        w.chord("C-f", false).unwrap();
        let state = crate::control::Request::parse(b"1\t10\tstate").unwrap();
        let before = w.control_response(&state);
        let mut client = control_client(&path, b"1\t10\tstate");
        assert_eq!(control_answer(&mut w, &mut client, &peer), before);
        assert!(w.search.is_some());
        assert_eq!(w.control_response(&state), before);
        assert_eq!(w.client.connection().wait(), Duration::from_millis(10));

        let text = format!("1\t11\ttext\t{tab}\t{revision}\t0\t4");
        let mut client = control_client(&path, text.as_bytes());
        assert_eq!(
            control_answer(&mut w, &mut client, &peer),
            "1\t11\tok\t1\t61"
        );
        let mut client = control_client(&path, b"1\t12\tnew\textra");
        assert!(control_answer(&mut w, &mut client, &peer).starts_with("1\t12\terror\tprotocol\t"));
        assert_eq!(w.control_response(&state), before);
        w.chord("Escape", false).unwrap();
        w.chord("b", false).unwrap();
        w.chord("C-z", false).unwrap();
        let mut client = control_client(&path, text.as_bytes());
        assert!(control_answer(&mut w, &mut client, &peer)
            .starts_with("1\t11\terror\tstale-revision\t"));
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "a");

        drop(w);
        assert!(!path.exists());
        assert!(UnixStream::connect(&path).is_err());
    }

    #[test]
    fn native_control_shutdown_cancels_partial_and_nonreading_peers() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        let tab = w.ui.editor().active().unwrap();
        w.ui.dispatch(Event::Edit {
            tab,
            revision: 0,
            command: td_ui::editor_model::Command::Insert("a".repeat(256 * 1024)),
        })
        .unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        let mut partial = UnixStream::connect(&path).unwrap();
        partial.write_all(&[0, 0]).unwrap();
        let text = format!("1\t20\ttext\t{tab}\t{revision}\t0\t262144");
        let _nonreading = control_client(&path, text.as_bytes());
        // A later queued connection's reply witnesses an accept/dispatch pass.
        let mut sentinel = control_client(&path, b"1\t21\tstate");
        assert!(control_answer(&mut w, &mut sentinel, &peer).starts_with("1\t21\tok\t"));
        let start = Instant::now();
        drop(w);
        // Just under the worker's 5 s conversation deadline, which the
        // peers opened moments ago: a shutdown that waited them out fails.
        assert!(start.elapsed() < Duration::from_millis(4500));
        assert!(!path.exists());
        assert!(UnixStream::connect(&path).is_err());
    }

    #[test]
    fn native_control_disable_retains_cleanup_failure_until_exit() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, _peer) = file_dialog_fixture();
        w.control = Some(
            crate::control::Worker::start(td_ui::control_socket::Socket::bind(&path).unwrap())
                .unwrap(),
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        w.disable_control("test transport failure");
        assert!(w.control.is_none());
        assert!(w.control_cleanup_error.is_some());
        w.chord("a", false).unwrap();
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "a");
        assert!(w
            .finish_control(Err("display failed".into()))
            .unwrap_err()
            .starts_with("display failed; control shutdown failed:"));
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    }

    #[test]
    fn native_control_queries_allow_wayland_dispatch_between_bounded_turns() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let (mut w, peer) = file_dialog_fixture();
        let socket = td_ui::control_socket::Socket::bind(&path).unwrap();
        w.control = Some(crate::control::Worker::start(socket).unwrap());
        let mut clients: Vec<_> = (0..8)
            .map(|id| control_client(&path, format!("1\t{id}\tstate").as_bytes()))
            .collect();
        for (id, client) in clients.iter_mut().enumerate() {
            w.event(message(WM, 0, &[100 + id as u32])).unwrap();
            assert!(drain(&peer).0.contains(&message(WM, 3, &[100 + id as u32])));
            let response = control_answer(&mut w, client, &peer);
            assert!(response.starts_with(&format!("1\t{id}\tok\t")));
            assert!(response.contains("\tadapter=native-prompt-answer\t"));
        }
        assert_eq!(w.ui.editor().tabs().count(), 1);
        assert_eq!(w.ui.editor().document(1).unwrap().text(), "");
        w.control.take().unwrap().close().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn native_control_startup_failure_cleans_only_its_endpoint() {
        use std::os::unix::fs::PermissionsExt;
        let directory = DialogDirectory::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path("control");
        let dictionary = directory.path("missing-dictionary");
        let failed = file_window(FileWindowOptions {
            profile: Profile::Windows,
            paths: Vec::new(),
            dictionary: Some(dictionary.clone()),
            control: Some(path.clone()),
            remote: None,
        });
        assert!(failed.is_err());
        assert!(!path.exists());
        assert!(!dictionary.exists());
        std::fs::write(&path, b"do not replace").unwrap();
        assert!(file_window(FileWindowOptions {
            profile: Profile::Windows,
            paths: Vec::new(),
            dictionary: Some(dictionary),
            control: Some(path.clone()),
            remote: None,
        })
        .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"do not replace");
    }

    fn menu_click(w: &mut Window, group: crate::menu::Group, index: usize) {
        let header = w.ui.geometry().menu(group.index()).unwrap();
        pointer_move(w, header.x, header.y);
        pointer_button(w, true);
        pointer_button(w, false);
        let panel = w.menu.as_ref().unwrap().panel(w.ui.geometry()).unwrap();
        pointer_move(w, panel.x + 4, panel.y + index as i64 * 24 + 4);
        pointer_button(w, true);
        pointer_button(w, false);
    }

    #[test]
    fn menu_header_navigation_refreshes_completed_clipboard_availability() {
        use crate::menu::{Group, Item};
        for pointer in [false, true] {
            let (mut w, _peer, _keyboard, _device) = clipboard_fixture();
            configure(&mut w, 800, 600);
            let (_reader, sender) = UnixStream::pair().unwrap();
            w.clipboard.outgoing = Some(
                crate::transfer::Outgoing::begin(
                    OwnedFd::from(sender),
                    std::sync::Arc::from("clipboard"),
                    0,
                )
                .unwrap(),
            );
            w.open_menu(Group::Edit).unwrap();
            assert!(!w.menu.as_ref().unwrap().enabled(Item::Copy));
            w.clipboard.outgoing = None;
            if pointer {
                for group in [Group::File, Group::Edit] {
                    let header = w.ui.geometry().menu(group.index()).unwrap();
                    w.menu_pointer(header.x, header.y).unwrap();
                }
            } else {
                w.menu_chord("Right", false).unwrap();
                w.menu_chord("Left", false).unwrap();
            }
            assert!(w.menu.as_ref().unwrap().enabled(Item::Copy));
        }
    }

    #[test]
    fn selection_changes_refresh_an_open_menu_without_dismissing_it() {
        use crate::menu::{Group, Item};
        let (mut w, peer, keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        pointer_enter(&mut w);
        // Ctrl+C offers the selection; the compositor has not echoed it yet.
        w.event(message(keyboard, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, keyboard, 46);
        w.event(message(keyboard, 4, &[0, 0, 0, 0, 0])).unwrap();
        assert!(w.client.source().is_some());
        drain(&peer);
        let header = w.ui.geometry().menu(Group::Edit.index()).unwrap();
        pointer_move(&mut w, header.x, header.y);
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        w.menu.as_mut().unwrap().select(3); // Copy
        assert!(!w.menu.as_ref().unwrap().enabled(Item::Paste));
        w.notice = None;

        // The echo of the editor's own copy arrives under the open menu.
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        let menu = w.menu.as_ref().unwrap();
        assert_eq!(
            (menu.header_group().unwrap(), menu.selected().unwrap()),
            (Group::Edit, 3)
        );
        assert!(menu.enabled(Item::Paste) && menu.enabled(Item::Copy));
        assert!(w.notice.is_none());
        // Paste is chosen from the menu the echo left open.
        let paste = menu.row(4).unwrap();
        pointer_move(&mut w, paste.x + 4, paste.y + 4);
        pointer_button(&mut w, true);
        pointer_button(&mut w, false);
        assert!(w.menu.is_none() && w.clipboard.incoming.is_some());
        let (requests, files) = drain(&peer);
        assert!(requests.contains(&text_event(0xff00_0010, 1, UTF8)));
        drop(files);
        w.chord("Escape", false).unwrap();
        assert!(w.clipboard.incoming.is_none());

        // Another selection's arrival and the selection's removal refresh
        // it too, keeping the highlighted row.
        w.open_menu(Group::Edit).unwrap();
        w.menu.as_mut().unwrap().select(3);
        w.event(message(device, 5, &[0])).unwrap();
        let menu = w.menu.as_ref().unwrap();
        assert_eq!(menu.selected().unwrap(), 3);
        assert!(!menu.enabled(Item::Paste));
        // A highlighted Paste the removal disables loses its highlight
        // only; Down starts again at the first enabled row.
        selection_offer(&mut w, device, 0xff00_0012, &[UTF8]);
        w.menu.as_mut().unwrap().select(4);
        w.event(message(device, 5, &[0])).unwrap();
        assert!(w.menu.is_some());
        w.chord("Down", false).unwrap();
        let menu = w.menu.as_ref().unwrap();
        assert_eq!(
            menu.header_group().unwrap().items()[menu.selected().unwrap()],
            Item::Cut
        );
        w.menu.as_mut().unwrap().select(3);
        selection_offer(&mut w, device, 0xff00_0011, &[PLAIN]);
        let menu = w.menu.as_ref().unwrap();
        assert_eq!(menu.selected().unwrap(), 3);
        assert!(menu.enabled(Item::Paste));

        // A menu already stale for its document is not revived: it stays
        // stale and its next input dismisses it visibly.
        w.ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: td_ui::editor_model::Command::Insert("x".into()),
        })
        .unwrap();
        w.event(message(device, 5, &[0])).unwrap();
        assert!(w.menu.as_ref().unwrap().enabled(Item::Paste));
        w.chord("Down", false).unwrap();
        assert!(w.menu.is_none());
        assert_eq!(
            w.notice.as_deref(),
            Some("Menu cancelled: document changed. Open the menu again.")
        );
    }

    #[test]
    fn menus_use_mouse_and_f10_without_editing_on_cancel_or_disabled_items() {
        use crate::menu::{Group, Item};
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, _peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            let tab = w.ui.editor().active().unwrap();
            w.chord("x", false).unwrap();
            pointer_enter(&mut w);
            let before = format!("{:?}", w.ui.editor());
            if profile == Profile::Emacs {
                w.chord("C-x", false).unwrap();
            }
            let device = w.client.keyboard().unwrap();
            key(&mut w, device, 68); // F10 through the real keymap.
            assert_eq!(
                w.menu.as_ref().unwrap().header_group().unwrap(),
                Group::File
            );
            assert!(!w.ui.keys().pending());
            w.chord("Return", true).unwrap();
            assert_eq!(w.ui.editor().tabs().count(), 1);
            w.chord("Escape", false).unwrap();
            assert_eq!(format!("{:?}", w.ui.editor()), before);
            menu_click(&mut w, Group::Edit, 2); // Disabled Cut.
            assert!(w.menu.is_some());
            assert_ne!(w.menu.as_ref().unwrap().selected().unwrap(), 2);
            assert_eq!(format!("{:?}", w.ui.editor()), before);
            // First click outside a popup only dismisses; it does not move
            // the document caret or start a drag under the old menu.
            pointer_move(&mut w, 700, 500);
            pointer_button(&mut w, true);
            pointer_button(&mut w, false);
            assert!(w.menu.is_none());
            assert_eq!(format!("{:?}", w.ui.editor()), before);
            w.open_menu(Group::Edit).unwrap();
            w.chord("Down", false).unwrap(); // Redo/Cut/Copy/Paste disabled.
            let menu = w.menu.as_ref().unwrap();
            assert_eq!(
                menu.header_group()
                    .unwrap()
                    .items()
                    .get(menu.selected().unwrap()),
                Some(&Item::SelectAll)
            );
            w.chord("Return", false).unwrap();
            assert_eq!(
                w.ui.editor().document(tab).unwrap().selection(),
                td_ui::editor_model::Selection {
                    anchor: 0,
                    caret: 1
                }
            );
        }
    }

    #[test]
    fn menus_change_profiles_and_format_modes_through_controller_commands() {
        use crate::menu::Group;
        let (mut w, _peer) = file_dialog_fixture();
        pointer_enter(&mut w);
        let tab = w.ui.editor().active().unwrap();
        w.ui.dispatch(Event::Edit {
            tab,
            revision: 0,
            command: td_ui::editor_model::Command::Insert("one two three four five six".into()),
        })
        .unwrap();
        w.ui.dispatch(Event::Edit {
            tab,
            revision: 1,
            command: td_ui::editor_model::Command::FillColumn(20),
        })
        .unwrap();
        menu_click(&mut w, Group::Edit, 7);
        assert_eq!(w.ui.keys().profile(), Profile::Emacs);
        menu_click(&mut w, Group::Format, 0);
        assert!(!w.ui.tab_view(tab).unwrap().soft_wrap);
        menu_click(&mut w, Group::Format, 1);
        assert!(w.ui.editor().document(tab).unwrap().auto_fill());
        menu_click(&mut w, Group::Format, 2);
        assert!(w.ui.editor().document(tab).unwrap().text().contains('\n'));
        menu_click(&mut w, Group::Edit, 0);
        assert_eq!(
            w.ui.editor().document(tab).unwrap().text(),
            "one two three four five six"
        );
        menu_click(&mut w, Group::Edit, 1);
        assert!(w.ui.editor().document(tab).unwrap().text().contains('\n'));
        menu_click(&mut w, Group::Edit, 6);
        assert_eq!(w.ui.keys().profile(), Profile::Windows);
        menu_click(&mut w, Group::Help, 0);
        assert!(w.notice.as_deref().unwrap().contains("experimental"));
    }

    #[test]
    fn menus_reuse_file_prompts_and_close_confirmation_without_bypassing_them() {
        use crate::menu::Group;
        let directory = DialogDirectory::new();
        let path = directory.path("menu-file");
        let (mut w, _peer) = file_dialog_fixture();
        pointer_enter(&mut w);
        w.chord("x", false).unwrap();
        menu_click(&mut w, Group::File, 2); // Untitled Save -> Save As.
        assert!(w.prompt.is_some() && w.menu.is_none());
        path_text(&mut w, &path);
        finish_file(&mut w);
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
        menu_click(&mut w, Group::File, 0);
        assert_eq!(w.ui.editor().tabs().count(), 2);
        w.chord("y", false).unwrap();
        let before = format!("{:?}", w.ui.editor());
        menu_click(&mut w, Group::File, 4);
        assert!(w.closing.is_some());
        w.chord("F10", false).unwrap();
        assert!(w.menu.is_none());
        w.chord("Escape", false).unwrap();
        assert_eq!(format!("{:?}", w.ui.editor()), before);
        menu_click(&mut w, Group::File, 6);
        assert!(w.closing.is_some());
        w.chord("C-d", false).unwrap();
        assert!(w.client.closed());
        assert_eq!(std::fs::read(path).unwrap(), b"x");
    }

    #[test]
    fn menus_refuse_clipping_stale_targets_and_late_file_completions_dismiss_them() {
        use crate::menu::Group;
        let (mut w, _peer) = file_dialog_fixture();
        let tab = w.ui.editor().active().unwrap();
        w.chord("x", false).unwrap();
        w.open_menu(Group::Edit).unwrap();
        w.ui.dispatch(Event::Edit {
            tab,
            revision: 1,
            command: td_ui::editor_model::Command::Insert("y".into()),
        })
        .unwrap();
        let before = format!("{:?}", w.ui.editor());
        w.activate_menu(7).unwrap();
        assert!(w.menu.is_none());
        assert_eq!(w.ui.keys().profile(), Profile::Windows);
        assert_eq!(format!("{:?}", w.ui.editor()), before);
        configure(&mut w, 319, 600);
        w.open_menu(Group::File).unwrap();
        assert!(w.menu.is_none());
        assert!(w.notice.as_deref().unwrap().contains("Enlarge"));
        configure(&mut w, 800, 600);
        w.open_menu(Group::File).unwrap();
        configure(&mut w, 800, 160);
        assert!(w.menu.is_none());
        configure(&mut w, 800, 600);
        let directory = DialogDirectory::new();
        let path = directory.path("opened");
        std::fs::write(&path, b"disk").unwrap();
        w.files.as_mut().unwrap().open(path).unwrap();
        w.open_menu(Group::Format).unwrap();
        w.frames.submit(w.frames.capture(&w.ui).unwrap()).unwrap();
        finish_file(&mut w);
        assert!(w.menu.is_none());
        assert!(w.frames.is_dirty());
        assert_ne!(w.ui.editor().active(), Some(tab));
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "xy");
    }

    #[test]
    fn opening_and_cancelling_menus_changes_only_overlay_pixels() {
        let (mut w, peer) = file_dialog_fixture();
        w.notice = None;
        configure(&mut w, 800, 600);
        w.event(message(SHM, 0, &[1])).unwrap();
        w.draw().unwrap();
        drain(&peer);
        let pixels = w.client.pixels().to_vec();
        let before = format!("{:?}", w.ui.editor());
        done(&mut w);
        w.open_menu(crate::menu::Group::Edit).unwrap();
        w.draw().unwrap();
        drain(&peer);
        assert!(w.client.pixels() != pixels);
        assert_eq!(format!("{:?}", w.ui.editor()), before);
        done(&mut w);
        w.chord("Escape", false).unwrap();
        w.draw().unwrap();
        drain(&peer);
        assert!(w.client.pixels() == pixels);
        assert_eq!(format!("{:?}", w.ui.editor()), before);
    }

    #[test]
    fn keymap_replacement_dismisses_menus_and_repaints() {
        let (mut w, peer) = file_dialog_fixture();
        w.open_menu(crate::menu::Group::Edit).unwrap();
        w.frames.submit(w.frames.capture(&w.ui).unwrap()).unwrap();
        let device = w.client.keyboard().unwrap();
        send_map(&mut w, &peer, device, &map_file());
        assert!(w.menu.is_none());
        assert!(w.frames.is_dirty());
    }

    #[test]
    fn clipped_menu_preserves_emacs_prefix_and_escape_clears_an_underlying_notice() {
        let (mut w, _peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        configure(&mut w, 320, 160);
        w.chord("C-x", false).unwrap();
        w.chord("F10", false).unwrap();
        assert!(w.menu.is_none());
        assert!(w.ui.keys().pending());
        w.chord("C-s", false).unwrap();
        assert!(w.prompt.is_some());
        w.chord("Escape", false).unwrap();
        configure(&mut w, 800, 600);
        w.notify("Retained notice");
        w.chord("F10", false).unwrap();
        w.chord("F10", false).unwrap();
        assert!(w.menu.is_none() && w.notice.is_some());
        w.chord("F10", false).unwrap();
        w.chord("Escape", false).unwrap();
        assert!(w.menu.is_none() && w.notice.is_none());
    }

    #[test]
    fn menus_switch_groups_consume_wheel_and_dismiss_on_pointer_leave() {
        use crate::menu::Group;
        let (mut w, _peer) = file_dialog_fixture();
        pointer_enter(&mut w);
        let pointer = w.client.pointer().unwrap();
        w.chord("F10", false).unwrap();
        w.chord("Left", false).unwrap();
        assert_eq!(
            w.menu.as_ref().unwrap().header_group().unwrap(),
            Group::Directory
        );
        w.chord("Right", false).unwrap();
        assert_eq!(
            w.menu.as_ref().unwrap().header_group().unwrap(),
            Group::File
        );
        w.chord("Right", false).unwrap();
        assert_eq!(
            w.menu.as_ref().unwrap().header_group().unwrap(),
            Group::Edit
        );
        let tab = w.ui.editor().active().unwrap();
        let before = w.ui.tab_view(tab).unwrap();
        w.event(message(pointer, 8, &[0, 100])).unwrap();
        w.event(message(pointer, 4, &[0, 0, 10000])).unwrap();
        w.event(message(pointer, 5, &[])).unwrap();
        assert!(w.menu.is_some());
        assert_eq!(w.ui.tab_view(tab).unwrap(), before);
        assert!(w.pointer.wheel_target.is_none());
        w.frames.submit(w.frames.capture(&w.ui).unwrap()).unwrap();
        w.event(message(pointer, 1, &[20, SURFACE])).unwrap();
        assert!(w.menu.is_none() && w.frames.is_dirty());
        w.frames.submit(w.frames.capture(&w.ui).unwrap()).unwrap();
        w.event(message(pointer, 1, &[21, SURFACE])).unwrap();
        assert!(!w.frames.is_dirty());
    }

    struct DialogDirectory(PathBuf);
    impl DialogDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "td-editor-dialog-{}-{}",
                std::process::id(),
                NEXT_FILE.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn path(&self, leaf: &str) -> PathBuf {
            self.0.join(leaf)
        }
    }
    impl Drop for DialogDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn finish_file(w: &mut Window) {
        crate::test_wait::until("file completion", || {
            if !w.files.as_ref().unwrap().busy() {
                return true;
            }
            w.tick(w.clock + 1, false).unwrap();
            false
        });
    }

    fn path_text(w: &mut Window, path: &Path) {
        for c in path.to_str().unwrap().chars() {
            w.chord(&c.to_string(), false).unwrap();
        }
        w.chord("Return", false).unwrap();
    }

    fn finish_completion(w: &mut Window) {
        crate::test_wait::until("path completion", || {
            if !w
                .path_completion
                .as_ref()
                .is_some_and(|worker| worker.pending())
            {
                return true;
            }
            w.tick(w.clock + 1, false).unwrap();
            false
        });
    }

    #[test]
    fn copy_and_move_completion_uses_the_captured_directory_not_process_cwd() {
        for profile in [Profile::Windows, Profile::Emacs] {
            for key in ["C", "R"] {
                let directory = DialogDirectory::new();
                std::fs::create_dir(directory.path("source")).unwrap();
                std::fs::create_dir(directory.path("destination")).unwrap();
                std::fs::write(directory.path("source/file"), b"disk").unwrap();
                let (mut w, _peer) = file_dialog_fixture();
                configure(&mut w, 800, 600);
                w.ui.dispatch(Event::Profile(profile)).unwrap();
                w.files
                    .as_mut()
                    .unwrap()
                    .open(directory.path("source"))
                    .unwrap();
                finish_file(&mut w);
                w.chord(key, false).unwrap();
                let id = w.last_dialog_id;
                w.prompt.as_mut().unwrap().text.set_text("../dest").unwrap();
                w.path_chord("Tab", false);
                finish_completion(&mut w);
                assert!(w
                    .prompt
                    .as_ref()
                    .unwrap()
                    .text
                    .text()
                    .ends_with("/destination/"));
                assert_eq!(w.prompt.as_ref().unwrap().identity.as_ref().unwrap().id, id);
                assert_eq!(w.ui.editor().document(2).unwrap().revision(), 0);
                for c in "new".chars() {
                    w.path_chord(&c.to_string(), false);
                }
                w.path_chord("Return", false);
                finish_file(&mut w);
                assert!(w.prompt.is_none());
                assert_eq!(
                    std::fs::read(directory.path("destination/new")).unwrap(),
                    b"disk"
                );
                assert_eq!(directory.path("source/file").exists(), key == "C");
            }
        }
    }

    #[test]
    fn path_completion_extends_lists_cycles_descends_and_submits_without_editing() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let directory = DialogDirectory::new();
            std::fs::create_dir(directory.path("folder")).unwrap();
            std::fs::write(directory.path("folder/apple"), b"one").unwrap();
            std::fs::write(directory.path("folder/apricot"), b"two").unwrap();
            let (mut w, peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            configure(&mut w, 800, 600);
            assert!(w.file_request("open", 1, 0));
            w.prompt
                .as_mut()
                .unwrap()
                .text
                .set_text(directory.path("fo").to_str().unwrap())
                .unwrap();
            let before = format!("{:?}", w.ui.editor());
            w.chord("Tab", true).unwrap();
            w.chord("Down", false).unwrap();
            w.chord("Up", false).unwrap();
            assert!(w.path_completion.is_none());
            w.chord("Tab", false).unwrap();
            finish_completion(&mut w);
            assert!(w.prompt.as_ref().unwrap().text.text().ends_with("folder/"));
            w.chord("Tab", false).unwrap();
            finish_completion(&mut w);
            assert!(w
                .prompt
                .as_ref()
                .unwrap()
                .text
                .text()
                .ends_with("folder/ap"));
            let snapshot = prompt_snapshot(&mut w);
            assert!(snapshot.contains("completion=ready\tcompletion-count=2\t"));
            assert_eq!(snapshot.matches("completion-item=").count(), 2);
            let notice = w.path_notice().unwrap();
            assert!(notice.contains("apple") && notice.contains("apricot"));
            assert!(notice.lines().count() <= 6);
            assert!(notice.lines().all(|line| line.chars().count() <= 72));
            w.chord("S-Tab", false).unwrap();
            assert!(w.prompt.as_ref().unwrap().text.text().ends_with("apricot"));
            w.chord("Down", false).unwrap();
            assert!(w.prompt.as_ref().unwrap().text.text().ends_with("apple"));
            w.chord("Up", false).unwrap();
            assert!(w.prompt.as_ref().unwrap().text.text().ends_with("apricot"));
            assert_eq!(format!("{:?}", w.ui.editor()), before);
            w.chord("Return", false).unwrap();
            finish_file(&mut w);
            assert!(w.prompt.is_none());
            assert_eq!(w.ui.editor().document(2).unwrap().text(), "two");
            assert_eq!(
                std::fs::read(directory.path("folder/apricot")).unwrap(),
                b"two"
            );
            drain(&peer);
        }
    }

    #[test]
    fn completion_results_cannot_revive_edited_cancelled_replaced_or_stale_prompts() {
        use crate::path_completion::{scan, State};
        let directory = DialogDirectory::new();
        std::fs::write(directory.path("file"), b"keep").unwrap();
        let prefix = directory.path("fi").to_str().unwrap().to_string();
        for change in ["edit-away-back", "cancel", "replace", "stale"] {
            let (mut w, _peer) = file_dialog_fixture();
            assert!(w.file_request("open", 1, 0));
            w.prompt
                .as_mut()
                .unwrap()
                .text
                .set_text(&prefix.clone())
                .unwrap();
            w.prompt.as_mut().unwrap().completion = State::Pending(11);
            match change {
                "edit-away-back" => {
                    w.path_chord("x", false);
                    w.path_chord("Backspace", false);
                }
                "cancel" => w.path_chord("Escape", false),
                "replace" => {
                    w.path_chord("Escape", false);
                    assert!(w.file_request("open", 1, 0));
                    w.prompt
                        .as_mut()
                        .unwrap()
                        .text
                        .set_text(&prefix.clone())
                        .unwrap();
                    w.prompt.as_mut().unwrap().completion = State::Pending(12);
                }
                _ => {
                    w.ui.dispatch(Event::Edit {
                        tab: 1,
                        revision: 0,
                        command: td_ui::editor_model::Command::Insert("changed".into()),
                    })
                    .unwrap();
                }
            }
            w.completed_path(11, scan(&prefix));
            if let Some(prompt) = &w.prompt {
                assert_eq!(prompt.text.text(), prefix);
                assert!(!matches!(prompt.completion, State::Ready(_)));
                if change == "stale" {
                    assert!(matches!(prompt.completion, State::Failed(_)));
                }
            } else {
                assert_eq!(change, "cancel");
            }
            assert!(!w.files.as_ref().unwrap().busy());
        }
    }

    #[test]
    fn path_prompt_grid_scales_without_overlapping_six_rows() {
        use td_ui::raster::Scale;
        let font = crate::font::pinned().unwrap();
        let draw = |scale: u8| {
            let s = usize::from(scale);
            let geometry = Geometry::new(320 * s, 200 * s, Scale::new(scale).unwrap())
                .unwrap()
                .with_prompt_rows(6)
                .unwrap();
            let mut pixels = vec![0; 320 * 200 * 4 * s * s];
            let mut raster =
                Raster::new(&mut pixels, &font, geometry.surface(), 320 * 4 * s).unwrap();
            paint_prompt(&mut raster, geometry, "A\nB\nC\nD\nE\nF", 0..0);
            pixels
        };
        let base = draw(1);
        for scale in 2..=4 {
            let s = usize::from(scale);
            let actual = draw(scale);
            for y in 0..200 * s {
                for x in 0..320 * s {
                    let source = ((y / s) * 320 + x / s) * 4;
                    let target = (y * 320 * s + x) * 4;
                    assert_eq!(
                        &actual[target..target + 4],
                        &base[source..source + 4],
                        "scale={scale}, x={x}, y={y}"
                    );
                }
            }
        }
    }

    #[test]
    fn completion_errors_counter_exhaustion_and_narrow_notice_preserve_entry() {
        let (mut w, _peer) = file_dialog_fixture();
        assert!(w.file_request("save-as", 1, 0));
        w.prompt.as_mut().unwrap().text.set_text("literal").unwrap();
        w.last_completion = u64::MAX;
        w.path_chord("Tab", false);
        let prompt = w.prompt.as_ref().unwrap();
        assert_eq!(prompt.text.text(), "literal");
        assert!(prompt.completion.fields(3).contains("completion=error"));
        for columns in 1..=100 {
            let notice = prompt.completion_notice(columns, 3, "Paused: restore keyboard", false);
            assert!(notice
                .lines()
                .all(|line| line.chars().count() <= columns.min(72)));
            assert!(notice.chars().count() < 512);
            assert!(notice.lines().nth(1).unwrap().ends_with('|'));
        }
        w.path_chord("C-u", false);
        assert!(matches!(
            w.prompt.as_ref().unwrap().completion,
            crate::path_completion::State::Idle
        ));
        assert!(w.prompt.as_ref().unwrap().text.text().is_empty());
        w.path_chord("Escape", false);
        assert!(!w.files.as_ref().unwrap().busy());
    }

    #[test]
    fn startup_dictionary_and_documents_share_worker_without_scanning_or_mutation() {
        let directory = DialogDirectory::new();
        let words = directory.path("words");
        let text = directory.path("text");
        std::fs::write(&words, b"known\nother").unwrap();
        std::fs::write(&text, b"known wrong").unwrap();
        let (ui, files, spelling) = prepare_files(
            Profile::Emacs,
            vec![text.clone()],
            Some(words.clone()),
            None,
        )
        .unwrap();
        assert_eq!(spelling.dictionary_entries(), Some(2));
        assert!(!spelling.running());
        assert!(spelling.view(ui.editor()).0.contains("not checked"));
        assert_eq!(files.labels().count(), 1);
        assert!(!files.busy());
        assert_eq!(ui.editor().document(1).unwrap().text(), "known wrong");
        assert!(!ui.editor().document(1).unwrap().dirty());
        assert_eq!(std::fs::read(&text).unwrap(), b"known wrong");
        assert_eq!(std::fs::read(&words).unwrap(), b"known\nother");
        let (ui, files, spelling) =
            prepare_files(Profile::Windows, Vec::new(), None, None).unwrap();
        assert_eq!(spelling.dictionary_entries(), None);
        assert!(ui.editor().active().is_some());
        assert_eq!(files.labels().count(), 0);
        std::fs::write(&words, b"bad data").unwrap();
        assert!(
            prepare_files(Profile::Windows, Vec::new(), Some(words.clone()), None)
                .err()
                .unwrap()
                .contains("dictionary selection unchanged")
        );
        let missing = directory.path("missing");
        assert!(file_window(FileWindowOptions {
            profile: Profile::Windows,
            paths: Vec::new(),
            dictionary: Some(missing.clone()),
            control: None,
            remote: None,
        })
        .is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn native_command_prompt_completes_and_dispatches_shared_actions() {
        let (mut w, peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        let tab = w.ui.editor().active().unwrap();
        let device = w.client.keyboard().unwrap();
        w.chord("M-x", true).unwrap();
        assert!(w.command.is_none());
        w.event(message(device, 4, &[0, 8, 0, 0, 0])).unwrap(); // Mod1/Alt
        key(&mut w, device, 45); // physical M-x
        w.event(message(device, 4, &[0, 0, 0, 0, 0])).unwrap();
        assert!(w.command.is_some());
        assert!(w.pointer_modal());
        w.chord("a", false).unwrap();
        w.chord("Return", false).unwrap();
        assert!(w
            .entry_notice(&mut [0; 1024])
            .unwrap()
            .contains("Unknown/incomplete"));
        assert!(!w.ui.editor().document(tab).unwrap().auto_fill());
        w.chord("Tab", false).unwrap();
        assert!(w
            .entry_notice(&mut [0; 1024])
            .unwrap()
            .contains("auto-fill-mode|"));
        w.chord("Return", true).unwrap();
        assert!(!w.ui.editor().document(tab).unwrap().auto_fill());
        w.chord("Return", false).unwrap();
        assert!(w.command.is_none());
        assert!(w.ui.editor().document(tab).unwrap().auto_fill());
        assert_eq!(w.ui.editor().document(tab).unwrap().revision(), 0);
        w.chord("M-x", false).unwrap();
        for chord in ["s", "Tab", "Return"] {
            w.chord(chord, false).unwrap();
        }
        assert!(w.command.is_none());
        assert!(w
            .entry_notice(&mut [0; 1024])
            .unwrap()
            .contains("Fill Column"));
        for chord in ["4", "0", "Return"] {
            w.chord(chord, false).unwrap();
        }
        assert_eq!(w.ui.editor().document(tab).unwrap().fill_column(), 40);
        w.chord("M-x", false).unwrap();
        for chord in ["i", "Tab", "Return"] {
            w.chord(chord, false).unwrap();
        }
        assert!(w.command.is_none());
        assert!(w.notice.as_deref().unwrap().contains("no dictionary"));
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "");
        assert!(!w.ui.editor().document(tab).unwrap().dirty());
        drain(&peer);
    }

    #[test]
    fn native_replace_chord_menu_and_explicit_actions_share_undo_and_modal_guards() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Load(b"red red")).unwrap();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            let tab = w.ui.editor().active().unwrap();
            let device = w.client.keyboard().unwrap();
            w.open_menu(crate::menu::Group::Edit).unwrap();
            let index = crate::menu::Group::Edit
                .items()
                .iter()
                .position(|item| *item == crate::menu::Item::Replace)
                .unwrap();
            w.activate_menu(index).unwrap();
            assert!(w.replace.is_some());
            w.chord("Escape", false).unwrap();
            assert!(w.replace.is_none());
            if profile == Profile::Windows {
                configure(&mut w, 320, 336);
                w.event(message(device, 4, &[0, 4, 0, 0, 0])).unwrap();
                key(&mut w, device, 35); // physical Ctrl+H
                w.event(message(device, 4, &[0, 0, 0, 0, 0])).unwrap();
            } else {
                w.chord("C-h", false).unwrap();
                assert!(w.replace.is_none());
                w.open_menu(crate::menu::Group::Edit).unwrap();
                let index = crate::menu::Group::Edit
                    .items()
                    .iter()
                    .position(|item| *item == crate::menu::Item::Replace)
                    .unwrap();
                w.activate_menu(index).unwrap();
            }
            assert!(w.replace.is_some() && w.pointer_modal());
            for chord in ["r", "e", "d", "Tab", "b", "l", "u", "e"] {
                w.chord(chord, false).unwrap();
            }
            for chord in ["Return", "M-r", "M-a", "Escape"] {
                w.chord(chord, true).unwrap();
            }
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "red red");
            assert_eq!(w.ui.editor().document(tab).unwrap().selection().caret, 0);
            key(&mut w, device, 28); // physical Return selects only.
            assert_eq!(
                w.ui.editor().document(tab).unwrap().selection().range(),
                0..3
            );
            w.event(message(device, 4, &[0, 8, 0, 0, 0])).unwrap();
            key(&mut w, device, 19); // physical Alt+R
            w.event(message(device, 4, &[0, 0, 0, 0, 0])).unwrap();
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "blue red");
            w.chord("M-a", false).unwrap();
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "blue blue");
            assert_eq!(w.ui.editor().document(tab).unwrap().history_depth(), (2, 0));
            w.chord("C-g", false).unwrap();
            assert!(w.replace.is_none());
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "blue blue");
            w.chord(
                if profile == Profile::Windows {
                    "C-z"
                } else {
                    "C-/"
                },
                false,
            )
            .unwrap();
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "blue red");
            drain(&peer);
        }
    }

    #[test]
    fn replace_pauses_retains_entry_rejects_stale_targets_and_closes_without_editing() {
        let (mut w, peer) = file_dialog_fixture();
        w.replace_request(1, 0).unwrap();
        w.chord("x", false).unwrap();
        let device = w.client.keyboard().unwrap();
        w.event(message(device, 2, &[2, SURFACE])).unwrap();
        assert!(w
            .entry_notice(&mut [0; 1024])
            .unwrap()
            .contains("Replace paused"));
        assert!(w.entry_notice(&mut [0; 1024]).unwrap().contains("Find > x"));
        focus(&mut w, device);
        w.ui.dispatch(Event::New).unwrap();
        w.chord("M-a", false).unwrap();
        assert!(w.replace.is_none());
        assert!(w.notice.as_deref().unwrap().contains("Replace cancelled"));
        assert!(!w.ui.editor().document(1).unwrap().dirty());
        assert!(!w.ui.editor().document(2).unwrap().dirty());
        w.replace_request(2, 0).unwrap();
        w.close();
        assert!(w.replace.is_none());
        drain(&peer);
    }

    #[test]
    fn command_modal_cancel_focus_stale_target_and_close_do_not_execute() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.open_menu(crate::menu::Group::Help).unwrap();
            w.activate_menu(1).unwrap();
            for chord in ["a", "Tab"] {
                w.chord(chord, false).unwrap();
            }
            let device = w.client.keyboard().unwrap();
            w.event(message(device, 2, &[2, SURFACE])).unwrap();
            assert!(w
                .entry_notice(&mut [0; 1024])
                .unwrap()
                .contains("Command paused"));
            assert!(w
                .entry_notice(&mut [0; 1024])
                .unwrap()
                .contains("auto-fill-mode|"));
            focus(&mut w, device);
            w.chord("Escape", false).unwrap();
            assert!(w.command.is_none());
            assert!(!w.ui.editor().document(1).unwrap().auto_fill());
            w.command_request(1, 0).unwrap();
            for chord in ["a", "Tab"] {
                w.chord(chord, false).unwrap();
            }
            w.ui.dispatch(Event::New).unwrap();
            w.chord("Return", false).unwrap();
            assert!(w.command.is_none());
            assert!(w.notice.as_deref().unwrap().contains("Command cancelled"));
            assert!(!w.ui.editor().document(1).unwrap().auto_fill());
            assert!(!w.ui.editor().document(2).unwrap().auto_fill());
            w.command_request(2, 0).unwrap();
            for chord in ["a", "Tab"] {
                w.chord(chord, false).unwrap();
            }
            w.close();
            assert!(w.command.is_none());
            assert!(!w.ui.editor().document(2).unwrap().auto_fill());
            drain(&peer);
        }
    }

    #[test]
    fn named_fill_line_and_spelling_navigation_execute_through_the_prompt() {
        fn run(w: &mut Window, name: &str) {
            w.chord("M-x", false).unwrap();
            for scalar in name.chars() {
                w.chord(&scalar.to_string(), false).unwrap();
            }
            w.chord("Return", false).unwrap();
            assert!(w.command.is_none());
        }
        let (mut w, peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Load(b"known\nwrong wrong")).unwrap();
        w.ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        let tab = w.ui.editor().active().unwrap();
        run(&mut w, "fill-paragraph");
        assert_eq!(
            w.ui.editor().document(tab).unwrap().text(),
            "known wrong wrong"
        );
        run(&mut w, "goto-line");
        assert!(w
            .entry_notice(&mut [0; 1024])
            .unwrap()
            .contains("Go To Line"));
        for chord in ["1", "Return"] {
            w.chord(chord, false).unwrap();
        }
        assert!(w.number.is_none());
        assert_eq!(w.ui.editor().document(tab).unwrap().selection().caret, 0);
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        run(&mut w, "ispell-buffer");
        w.end_turn(w.clock + 1, false).unwrap();
        for (name, range) in [
            ("next-misspelling", 6..11),
            ("next-misspelling", 12..17),
            ("previous-misspelling", 6..11),
        ] {
            run(&mut w, name);
            assert_eq!(
                w.ui.editor().document(tab).unwrap().selection().range(),
                range
            );
        }
        assert_eq!(w.ui.editor().document(tab).unwrap().history_depth(), (1, 0));
        drain(&peer);
    }

    #[test]
    fn fill_column_menu_is_modal_bounded_per_tab_and_nonediting_in_both_profiles() {
        let index = crate::menu::Group::Format
            .items()
            .iter()
            .position(|item| *item == crate::menu::Item::FillColumn)
            .unwrap();
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            let tab = w.ui.editor().active().unwrap();
            w.ui.dispatch(Event::New).unwrap();
            let other = w.ui.editor().active().unwrap();
            w.ui.dispatch(Event::SelectTab(tab)).unwrap();
            w.open_menu(crate::menu::Group::Format).unwrap();
            w.activate_menu(index).unwrap();
            assert!(w
                .entry_notice(&mut [0; 1024])
                .unwrap()
                .contains("At open: 72"));
            w.chord("2", true).unwrap();
            for c in ["2", "4", "0", "0", "Return"] {
                w.chord(c, false).unwrap();
            }
            assert!(w.number.is_some());
            assert!(w
                .entry_notice(&mut [0; 1024])
                .unwrap()
                .contains("Invalid fill column"));
            assert_eq!(w.ui.editor().document(tab).unwrap().fill_column(), 72);
            w.chord("C-u", false).unwrap();
            w.chord("4", false).unwrap();
            w.chord("0", false).unwrap();
            let device = w.client.keyboard().unwrap();
            w.event(message(device, 2, &[2, SURFACE])).unwrap();
            assert!(w
                .entry_notice(&mut [0; 1024])
                .unwrap()
                .contains("Fill Column paused"));
            focus(&mut w, device);
            w.chord("Return", false).unwrap();
            assert!(w.number.is_none());
            assert_eq!(
                w.notice.as_deref(),
                Some("Fill column set; existing text is unchanged.")
            );
            let doc = w.ui.editor().document(tab).unwrap();
            assert_eq!(doc.fill_column(), 40);
            assert_eq!(doc.revision(), 0);
            assert!(!doc.dirty());
            assert_eq!(doc.history_depth(), (0, 0));
            assert_eq!(w.ui.editor().document(other).unwrap().fill_column(), 72);
            for cancel in ["Escape", "C-g"] {
                w.open_menu(crate::menu::Group::Format).unwrap();
                w.activate_menu(index).unwrap();
                w.chord("2", false).unwrap();
                w.chord(cancel, false).unwrap();
                assert!(w.number.is_none());
                assert_eq!(w.ui.editor().document(tab).unwrap().fill_column(), 40);
            }
            drain(&peer);
        }
    }

    #[test]
    fn spelling_dictionary_menu_loads_explicitly_and_failed_replacement_keeps_marks() {
        use crate::menu::Group;
        let directory = DialogDirectory::new();
        let path = directory.path("words");
        std::fs::write(&path, b"known").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Load(b"known wrong")).unwrap();
        let before = format!("{:?}", w.ui.editor());
        w.chord("F7", false).unwrap();
        assert!(w.notice.as_deref().unwrap().contains("no dictionary"));
        w.open_menu(Group::Format).unwrap();
        w.activate_menu(5).unwrap();
        assert!(matches!(
            w.prompt.as_ref().unwrap().action,
            PathAction::Dictionary
        ));
        w.chord("F7", false).unwrap();
        assert!(!w.spelling.running());
        path_text(&mut w, &path);
        finish_file(&mut w);
        assert!(!w.spelling.running());
        assert!(w.spelling.view(w.ui.editor()).0.contains("not checked"));
        assert_eq!(format!("{:?}", w.ui.editor()), before);
        assert_eq!(w.files.as_ref().unwrap().labels().count(), 0);
        w.open_menu(Group::Format).unwrap();
        w.activate_menu(4).unwrap();
        w.end_turn(w.clock + 1, false).unwrap();
        assert_eq!(
            w.spelling.view(w.ui.editor()).1,
            std::slice::from_ref(&(6..11))
        );
        std::fs::write(&path, b"bad data").unwrap();
        w.open_menu(Group::Format).unwrap();
        w.activate_menu(5).unwrap();
        path_text(&mut w, &path);
        finish_file(&mut w);
        assert!(w
            .notice
            .as_deref()
            .unwrap()
            .contains("dictionary selection unchanged"));
        assert_eq!(
            w.spelling.view(w.ui.editor()).1,
            std::slice::from_ref(&(6..11))
        );
        std::fs::write(&path, b"known").unwrap();
        w.open_menu(Group::Format).unwrap();
        w.activate_menu(5).unwrap();
        path_text(&mut w, &path);
        finish_file(&mut w);
        assert!(w.spelling.view(w.ui.editor()).1.is_empty());
        assert!(!w.spelling.running());
        assert_eq!(format!("{:?}", w.ui.editor()), before);
    }

    #[test]
    fn native_f7_paints_underlines_and_navigation_never_edits_or_wraps() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Load(b"known wrong\nwrong")).unwrap();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            let tab = w.ui.editor().active().unwrap();
            w.spelling
                .install(crate::spelling::Dictionary::parse(b"known").unwrap());
            let device = w.client.keyboard().unwrap();
            configure(&mut w, 800, 600);
            w.event(message(SHM, 0, &[1])).unwrap();
            w.chord("F7", true).unwrap();
            assert!(!w.spelling.running());
            key(&mut w, device, 65); // Physical F7 in both key profiles.
            assert!(w.spelling.running());
            assert!(w.spelling.view(w.ui.editor()).1.is_empty());
            w.end_turn(1, false).unwrap();
            assert_eq!(w.spelling.view(w.ui.editor()).1, &[6..11, 12..17]);
            w.draw().unwrap();
            drain(&peer);
            let area = w.ui.geometry().document();
            let offset = ((area.y as usize + 15) * 800 + area.x as usize + 6 * 8) * 4;
            assert_eq!(
                w.client.pixels().get(offset..offset + 4).unwrap(),
                (td_ui::raster::MISSPELLED | 0xff000000).to_le_bytes()
            );
            for expected in [6..11, 12..17] {
                w.open_menu(crate::menu::Group::Format).unwrap();
                w.activate_menu(6).unwrap();
                assert_eq!(
                    w.ui.editor().document(tab).unwrap().selection().range(),
                    expected
                );
            }
            w.spelling_selection(false).unwrap();
            assert_eq!(
                w.ui.editor().document(tab).unwrap().selection().range(),
                12..17
            );
            assert!(w.notice.as_deref().unwrap().contains("does not wrap"));
            w.spelling_selection(true).unwrap();
            assert_eq!(
                w.ui.editor().document(tab).unwrap().selection().range(),
                6..11
            );
            assert_eq!(w.ui.editor().document(tab).unwrap().revision(), 0);
            assert!(!w.ui.editor().document(tab).unwrap().dirty());
            key(&mut w, device, 30); // Editing invalidates without starting work.
            assert!(w.spelling.view(w.ui.editor()).1.is_empty());
            // Editing must not automatically start a replacement scan.
            assert!(!w.spelling.running());
        }
    }

    #[test]
    fn native_spelling_is_chunked_and_escape_or_edit_cancels_without_partial_marks() {
        for cancel in ["Escape", "C-g", "x"] {
            let (mut w, _peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Load("wrong ".repeat(2000).as_bytes()))
                .unwrap();
            w.spelling
                .install(crate::spelling::Dictionary::parse(b"known").unwrap());
            w.chord("F7", false).unwrap();
            for _ in 0..256 {
                w.tick(1, false).unwrap();
            }
            assert!(w.spelling.running());
            assert!(w.spelling.view(w.ui.editor()).1.is_empty());
            w.end_turn(1, false).unwrap();
            assert!(w.spelling.running());
            for previous in [false, true] {
                w.spelling_selection(previous).unwrap();
                let notice = w.notice.as_deref().unwrap();
                assert!(notice.contains("still checking"));
                assert!(!notice.contains("F7"));
                assert!(w.spelling.running());
            }
            assert!(w.spelling.view(w.ui.editor()).1.is_empty());
            assert!(w.client.connection().wait() <= Duration::from_millis(1));
            w.chord(cancel, false).unwrap();
            w.end_turn(2, false).unwrap();
            assert!(!w.spelling.running());
            assert!(w.spelling.view(w.ui.editor()).1.is_empty());
            w.end_turn(3, false).unwrap();
            assert!(!w.spelling.running());
        }
    }

    #[test]
    fn scratch_spelling_notice_does_not_recommend_disabled_dictionary_loading() {
        let (mut w, _peer, _) = seat_fixture();
        w.chord("F7", false).unwrap();
        let notice = w.notice.as_deref().unwrap();
        assert!(notice.contains("no dictionary"));
        assert!(notice.contains("use --window"));
        assert!(!notice.contains("Format > Dictionary"));
        assert!(!w.spelling.running());
    }

    #[test]
    fn spelling_cancel_is_window_wide_while_dismissing_a_menu() {
        let (mut w, _peer) = file_dialog_fixture();
        w.ui.dispatch(Event::Load("wrong ".repeat(2000).as_bytes()))
            .unwrap();
        w.spelling
            .install(crate::spelling::Dictionary::parse(b"known").unwrap());
        w.chord("F7", false).unwrap();
        w.end_turn(1, false).unwrap();
        assert!(w.spelling.running());
        let before = format!("{:?}", w.ui.editor());
        w.open_menu(crate::menu::Group::Format).unwrap();
        w.chord("Escape", false).unwrap();
        assert!(w.menu.is_none());
        assert!(!w.spelling.running());
        assert_eq!(format!("{:?}", w.ui.editor()), before);
    }

    #[test]
    fn close_tab_save_as_can_cancel_or_complete_without_closing_other_tabs() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let (mut w, peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            let first = w.ui.editor().active().unwrap();
            w.chord("a", false).unwrap();
            let before = w.ui.editor().document(first).unwrap().selection();
            w.ui.dispatch(Event::New).unwrap();
            let other = w.ui.editor().active().unwrap();
            w.ui.dispatch(Event::SelectTab(first)).unwrap();
            let close_tab = |w: &mut Window| {
                if profile == Profile::Emacs {
                    w.chord("C-x", false).unwrap();
                    w.chord("k", false).unwrap();
                } else {
                    w.chord("C-w", false).unwrap();
                }
            };
            close_tab(&mut w);
            assert!(w.closing.is_some());
            w.chord("C-s", false).unwrap();
            assert!(w.prompt.is_some());
            assert!(w.path_notice().unwrap().contains("cancels ALL closing"));
            w.close(); // repeated WM close does not replace the close-tab flow
            assert!(w.prompt.is_some());
            w.chord("Escape", false).unwrap();
            assert!(w.closing.is_none() && w.prompt.is_none());
            assert!(w.notice.as_deref().unwrap().starts_with("Close cancelled;"));
            assert_eq!(w.ui.editor().tabs().count(), 2);
            assert_eq!(w.ui.editor().document(first).unwrap().selection(), before);
            close_tab(&mut w);
            w.chord("C-s", false).unwrap();
            let directory = DialogDirectory::new();
            let path = directory.path("saved");
            path_text(&mut w, &path);
            assert!(w.closing_save);
            w.event(message(WM, 0, &[991])).unwrap();
            assert!(drain(&peer).0.contains(&message(WM, 3, &[991])));
            configure(&mut w, 640, 480);
            w.chord("C-d", false).unwrap();
            w.chord("x", false).unwrap();
            assert_eq!(w.ui.editor().document(first).unwrap().text(), "a");
            assert!(!w.client.closed());
            finish_file(&mut w);
            assert_eq!(std::fs::read(path).unwrap(), b"a");
            assert!(w.ui.editor().document(first).is_err());
            assert_eq!(w.ui.editor().active(), Some(other));
            assert!(!w.client.closed() && w.closing.is_none());
            assert!(!w.files.as_ref().unwrap().associated(first));
        }
    }

    #[test]
    fn window_close_cancel_preserves_discard_approvals_as_dirty_tabs() {
        let (mut w, _peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        let first = w.ui.editor().active().unwrap();
        w.ui.dispatch(Event::New).unwrap();
        w.chord("b", false).unwrap();
        let second = w.ui.editor().active().unwrap();
        w.close();
        assert!(w.closing_notice().unwrap().contains("Ctrl+S: Save"));
        w.client.input_mut().synchronized = false;
        assert!(w
            .closing_notice()
            .unwrap()
            .contains("tap and release Shift"));
        w.client.input_mut().synchronized = true;
        w.chord("C-d", false).unwrap();
        assert!(!w.client.closed());
        assert_eq!(
            w.closing
                .as_ref()
                .unwrap()
                .next(w.ui.editor())
                .unwrap()
                .unwrap()
                .tab,
            first
        );
        assert!(w.ui.editor().document(second).unwrap().dirty());
        w.chord("C-d", true).unwrap();
        assert!(!w.client.closed());
        w.chord("C-g", false).unwrap();
        assert!(w.closing.is_none());
        assert_eq!(w.ui.editor().active(), Some(second));
        assert_eq!(w.ui.editor().tabs().count(), 2);
        assert_eq!(w.ui.editor().document(first).unwrap().text(), "a");
        assert_eq!(w.ui.editor().document(second).unwrap().text(), "b");
        w.close();
        w.chord("C-d", false).unwrap();
        w.chord("C-d", false).unwrap();
        assert!(w.client.closed());
    }

    #[test]
    fn file_close_never_confirms_a_clipped_question_and_survives_input_loss() {
        let (mut w, peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        let tab = w.ui.editor().active().unwrap();
        w.close();
        for (width, height) in [(1, 1), (208, 480), (272, 167)] {
            w.ui.dispatch(Event::Resize {
                width,
                height,
                scale: 1,
            })
            .unwrap();
            assert!(w
                .closing_notice()
                .unwrap()
                .starts_with(&format!("Tab {tab}\n")));
            w.chord("C-d", false).unwrap();
            w.chord("C-s", false).unwrap();
            assert!(!w.client.closed() && w.closing.is_some() && w.prompt.is_none());
            assert!(!w.files.as_ref().unwrap().busy());
        }
        w.ui.dispatch(Event::Resize {
            width: 272,
            height: 168,
            scale: 1,
        })
        .unwrap();
        let notice = w.closing_notice().unwrap();
        assert_eq!(notice.lines().count(), 6);
        assert!(notice.lines().all(|line| line.chars().count() <= 32));
        let seat = w.client.seat().unwrap();
        w.event(message(seat, 0, &[0])).unwrap();
        assert!(w.closing.is_some() && w.client.keyboard().is_none());
        assert!(w.closing_notice().unwrap().contains("Input unavailable"));
        w.chord("C-d", false).unwrap();
        assert!(!w.client.closed());
        w.event(message(seat, 0, &[3])).unwrap();
        let device = w.client.keyboard().unwrap();
        send_map(&mut w, &peer, device, &map_file());
        assert!(w.closing_notice().unwrap().contains("Input pending"));
        focus(&mut w, device);
        assert!(w.closing_notice().unwrap().contains("Ctrl+D"));
        w.chord("Escape", false).unwrap();
        assert!(w.closing.is_none() && !w.client.closed());
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "a");
    }

    #[test]
    fn later_save_failure_aborts_window_close_but_keeps_prior_saves() {
        let directory = DialogDirectory::new();
        let first_path = directory.path("first");
        let second_path = directory.path("second");
        std::fs::write(&first_path, b"first").unwrap();
        std::fs::write(&second_path, b"second").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.files
            .as_mut()
            .unwrap()
            .initial_open(&mut w.ui, first_path.clone())
            .unwrap();
        let first = w.ui.editor().active().unwrap();
        w.chord("a", false).unwrap();
        w.files
            .as_mut()
            .unwrap()
            .initial_open(&mut w.ui, second_path.clone())
            .unwrap();
        let second = w.ui.editor().active().unwrap();
        w.chord("b", false).unwrap();
        w.ui.dispatch(Event::SelectTab(first)).unwrap();
        w.close();
        w.chord("C-s", false).unwrap();
        finish_file(&mut w);
        assert!(!w.client.closed() && w.closing.is_some());
        assert_eq!(std::fs::read(&first_path).unwrap(), b"afirst");
        assert_eq!(w.ui.editor().tabs().count(), 3);
        std::fs::write(&second_path, b"external").unwrap();
        w.chord("C-s", false).unwrap();
        finish_file(&mut w);
        assert!(!w.client.closed() && w.closing.is_none());
        assert!(!w.ui.editor().document(first).unwrap().dirty());
        assert!(w.ui.editor().document(second).unwrap().dirty());
        assert_eq!(w.ui.editor().document(second).unwrap().text(), "bsecond");
        assert_eq!(std::fs::read(second_path).unwrap(), b"external");
        assert!(w.notice.as_ref().unwrap().contains("Disk conflict"));
        assert!(w
            .notice
            .as_ref()
            .unwrap()
            .starts_with("Close cancelled; tabs retained."));
        assert_eq!(w.ui.editor().tabs().count(), 3);
        assert!(w
            .conflict_notice()
            .unwrap()
            .contains("Close cancelled; Save failed."));
        w.chord("C-r", false).unwrap();
        w.chord("C-d", false).unwrap();
        finish_file(&mut w);
        assert!(w.closing.is_none() && !w.client.closed());
        assert_eq!(w.ui.editor().active(), Some(first));
        assert_eq!(w.ui.editor().document(second).unwrap().text(), "external");
        assert!(!w.ui.editor().document(second).unwrap().dirty());
        assert_eq!(w.ui.editor().document(first).unwrap().text(), "afirst");
    }

    #[test]
    fn conflict_reload_and_save_as_are_explicit_in_both_profiles() {
        for profile in [Profile::Windows, Profile::Emacs] {
            let directory = DialogDirectory::new();
            let path = directory.path("text");
            std::fs::write(&path, b"old").unwrap();
            let (mut w, peer) = file_dialog_fixture();
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            w.files
                .as_mut()
                .unwrap()
                .initial_open(&mut w.ui, path.clone())
                .unwrap();
            let tab = w.ui.editor().active().unwrap();
            w.chord("a", false).unwrap();
            std::fs::write(&path, b"disk").unwrap();
            let save = |w: &mut Window| {
                if profile == Profile::Emacs {
                    w.chord("C-x", false).unwrap();
                }
                w.chord("C-s", false).unwrap();
                finish_file(w);
            };
            save(&mut w);
            assert!(w.conflict.is_some());
            let notice = w.conflict_notice().unwrap();
            assert!(notice.starts_with(&format!("Tab {tab}\n")));
            assert!(notice.lines().all(|line| line.chars().count() <= 32));
            w.chord("C-d", false).unwrap(); // not a discard question yet
            assert!(!w.files.as_ref().unwrap().busy());
            w.chord("C-r", true).unwrap();
            assert!(!w.conflict.as_ref().unwrap().needs_discard());
            w.chord("C-r", false).unwrap();
            assert!(w.conflict.as_ref().unwrap().needs_discard());
            w.chord("Escape", false).unwrap();
            assert!(w.conflict.is_none());
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "aold");
            save(&mut w);
            w.chord("C-r", false).unwrap();
            w.chord("C-d", true).unwrap();
            assert!(!w.files.as_ref().unwrap().busy());
            w.chord("C-d", false).unwrap();
            assert!(w.reloading.is_some() && w.conflict.is_none());
            w.event(message(WM, 0, &[992])).unwrap();
            assert!(drain(&peer).0.contains(&message(WM, 3, &[992])));
            configure(&mut w, 640, 480);
            w.chord("x", false).unwrap();
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "aold");
            finish_file(&mut w);
            assert!(w.reloading.is_none());
            assert_eq!(w.ui.editor().document(tab).unwrap().text(), "disk");
            assert_eq!(w.ui.editor().document(tab).unwrap().history_depth(), (0, 0));
            assert!(!w.ui.editor().document(tab).unwrap().dirty());
            w.chord("b", false).unwrap();
            save(&mut w); // the next job adopts the prepared baseline
            assert_eq!(std::fs::read(&path).unwrap(), b"bdisk");
            w.chord("c", false).unwrap();
            std::fs::write(&path, b"outside").unwrap();
            save(&mut w);
            w.chord("C-s", false).unwrap(); // modal Save As in either profile
            assert!(w.conflict.is_none() && w.prompt.is_some());
            let copy = directory.path("copy");
            path_text(&mut w, &copy);
            finish_file(&mut w);
            assert_eq!(std::fs::read(copy).unwrap(), b"bcdisk");
            assert_eq!(std::fs::read(path).unwrap(), b"outside");
        }
    }

    #[test]
    fn conflict_captions_fit_and_unready_or_stale_questions_never_confirm() {
        let (mut w, peer) = file_dialog_fixture();
        w.chord("a", false).unwrap();
        let tab = w.ui.editor().active().unwrap();
        let target = Target { tab, revision: 1 };
        w.conflict = Some(Conflict::new(w.ui.editor(), target).unwrap());
        let caption = |w: &Window| {
            let notice = w.conflict_notice().unwrap();
            assert!(notice.lines().count() <= 6, "{notice}");
            assert!(
                notice.lines().all(|line| line.chars().count() <= 32),
                "{notice}"
            );
        };
        caption(&w);
        w.reloading = Some(Target {
            tab: u64::MAX,
            revision: 1,
        });
        caption(&w);
        w.reloading = None;
        w.client.input_mut().synchronized = false;
        caption(&w);
        w.chord("C-r", false).unwrap();
        assert!(!w.conflict.as_ref().unwrap().needs_discard());
        w.client.input_mut().synchronized = true;
        w.client.input_mut().focused = false;
        caption(&w);
        w.chord("C-r", false).unwrap();
        assert!(!w.conflict.as_ref().unwrap().needs_discard());
        w.client.input_mut().focused = true;
        let seat = w.client.seat().unwrap();
        w.event(message(seat, 0, &[1])).unwrap();
        caption(&w);
        w.chord("C-r", false).unwrap();
        assert!(!w.conflict.as_ref().unwrap().needs_discard());
        w.event(message(seat, 0, &[3])).unwrap();
        let device = w.client.keyboard().unwrap();
        send_map(&mut w, &peer, device, &map_file());
        focus(&mut w, device);
        let map = w.client.input_mut().map.take();
        caption(&w);
        w.chord("C-r", false).unwrap();
        assert!(!w.conflict.as_ref().unwrap().needs_discard());
        w.client.input_mut().map = map;
        w.ui.dispatch(Event::Resize {
            width: 208,
            height: 480,
            scale: 1,
        })
        .unwrap();
        caption(&w);
        w.chord("C-r", false).unwrap();
        assert!(!w.conflict.as_ref().unwrap().needs_discard());
        w.ui.dispatch(Event::Resize {
            width: 272,
            height: 168,
            scale: 1,
        })
        .unwrap();
        w.chord("C-r", false).unwrap();
        caption(&w);
        assert!(w.conflict.as_ref().unwrap().needs_discard());
        w.ui.dispatch(Event::Edit {
            tab,
            revision: 1,
            command: td_ui::editor_model::Command::Insert("b".into()),
        })
        .unwrap();
        caption(&w);
        w.chord("C-d", false).unwrap();
        assert!(w.conflict.is_none() && !w.files.as_ref().unwrap().busy());
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "ab");
    }

    #[test]
    fn conflict_read_cancel_then_edits_keeps_text_and_old_baseline() {
        let directory = DialogDirectory::new();
        let path = directory.path("text");
        std::fs::write(&path, b"old").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        w.files
            .as_mut()
            .unwrap()
            .initial_open(&mut w.ui, path.clone())
            .unwrap();
        let tab = w.ui.editor().active().unwrap();
        w.chord("a", false).unwrap();
        std::fs::write(&path, b"disk").unwrap();
        w.chord("C-s", false).unwrap();
        finish_file(&mut w);
        w.ui.dispatch(Event::Resize {
            width: 208,
            height: 480,
            scale: 1,
        })
        .unwrap();
        w.chord("C-r", false).unwrap();
        assert!(!w.conflict.as_ref().unwrap().needs_discard());
        w.ui.dispatch(Event::Resize {
            width: 272,
            height: 168,
            scale: 1,
        })
        .unwrap();
        w.chord("C-r", false).unwrap();
        w.chord("C-d", false).unwrap();
        assert!(w.reloading.is_some());
        w.close();
        assert!(w.closing.is_none() && !w.client.closed());
        w.chord("Escape", false).unwrap();
        assert!(w.reloading.is_none());
        w.chord("b", false).unwrap();
        finish_file(&mut w);
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "abold");
        assert!(w.ui.editor().document(tab).unwrap().dirty());
        w.chord("C-s", false).unwrap();
        finish_file(&mut w);
        assert!(w.conflict.is_some());
        assert_eq!(std::fs::read(path).unwrap(), b"disk");
    }

    #[test]
    fn cancel_closing_during_save_allows_edits_without_later_auto_close() {
        let directory = DialogDirectory::new();
        let path = directory.path("new");
        let (mut w, _peer) = file_dialog_fixture();
        w.files
            .as_mut()
            .unwrap()
            .initial_open(&mut w.ui, path.clone())
            .unwrap();
        let tab = w.ui.editor().active().unwrap();
        w.close();
        w.chord("C-s", false).unwrap();
        assert!(w.closing_save);
        w.chord("C-g", false).unwrap();
        assert!(w.closing.is_none() && !w.closing_save);
        assert!(w.files.as_ref().unwrap().busy());
        w.chord("x", false).unwrap();
        finish_file(&mut w);
        assert!(!w.client.closed());
        assert_eq!(std::fs::read(path).unwrap(), b"");
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "x");
        assert!(w.ui.editor().document(tab).unwrap().dirty());
    }

    #[test]
    fn path_entry_is_literal_bounded_and_modal() {
        let (mut w, _peer) = fixture();
        w.ui.dispatch(Event::Focus(true)).unwrap();
        w.files = Some(crate::session::Session::start().unwrap());
        let tab = w.ui.editor().active().unwrap();
        let before = w.ui.editor().document(tab).unwrap().text().to_owned();
        w.notify("old notice");
        w.chord("C-o", false).unwrap();
        assert!(w.notice.is_none());
        for chord in ["~", "/", "$", "(", ";", "Space", "λ"] {
            w.chord(chord, false).unwrap();
        }
        assert_eq!(w.prompt.as_ref().unwrap().text.text(), "~/$(; λ");
        w.chord("Backspace", false).unwrap();
        w.chord("C-u", false).unwrap();
        assert!(w.prompt.as_ref().unwrap().text.text().is_empty());
        w.chord("Return", false).unwrap();
        assert!(w.prompt.is_some());
        w.prompt
            .as_mut()
            .unwrap()
            .text
            .set_text(&"a".repeat(4095))
            .unwrap();
        w.chord("λ", false).unwrap();
        assert_eq!(w.prompt.as_ref().unwrap().text.text().len(), 4095);
        w.chord("x", false).unwrap();
        w.chord("y", false).unwrap();
        assert_eq!(w.prompt.as_ref().unwrap().text.text().len(), 4096);
        assert!(w.prompt.as_ref().unwrap().notice().ends_with("x|"));
        w.chord("C-n", false).unwrap();
        assert_eq!(w.ui.editor().active(), Some(tab));
        w.chord("Escape", false).unwrap();
        assert!(w.notice.is_none());
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), before);
        assert!(!w.files.as_ref().unwrap().busy());
    }

    #[test]
    fn the_path_question_is_edited_at_its_caret_with_the_profiles_keys() {
        for (profile, start, back) in [
            (Profile::Windows, "Home", "Left"),
            (Profile::Emacs, "C-a", "C-b"),
        ] {
            let (mut w, _peer) = file_dialog_fixture();
            configure(&mut w, 800, 600);
            w.ui.dispatch(Event::Profile(profile)).unwrap();
            assert!(w.file_request("open", 1, 0));
            let text = |w: &Window| w.prompt.as_ref().unwrap().text.text().to_owned();
            for chord in ["b", "c", start, "/", "a", "/"] {
                w.chord(chord, false).unwrap();
            }
            assert_eq!(text(&w), "/a/bc");
            assert!(w.path_notice().unwrap().ends_with("\n/a/|bc"));
            for chord in ["Delete", "End", back, "Backspace", "x"] {
                w.chord(chord, false).unwrap();
            }
            assert_eq!(text(&w), "/axc");
            // What is selected shows as such, and what is typed replaces it.
            w.chord("S-Left", false).unwrap();
            w.chord("S-Left", false).unwrap();
            let notice = w.path_notice().unwrap();
            let selected = w.path_selection(Some(&notice));
            let shown: String = notice.chars().skip(selected.start).collect();
            assert_eq!((&*shown, selected.len()), ("axc", 2));
            w.chord("b", false).unwrap();
            assert_eq!(text(&w), "/bc");
            assert!(w.path_selection(w.path_notice().as_deref()).is_empty());
            // A held key types once.
            w.chord("z", true).unwrap();
            w.chord(back, true).unwrap();
            assert!(w.path_notice().unwrap().ends_with("\n/b|c"));
            w.chord("C-u", false).unwrap();
            assert_eq!(text(&w), "");
        }
    }

    #[test]
    fn completing_a_path_takes_the_whole_of_it_and_leaves_the_caret_at_its_end() {
        let directory = DialogDirectory::new();
        std::fs::write(directory.path("report"), b"x").unwrap();
        std::fs::write(directory.path("line\nbreak"), b"x").unwrap();
        let (mut w, _peer) = file_dialog_fixture();
        configure(&mut w, 800, 600);
        assert!(w.file_request("open", 1, 0));
        let prompt = |w: &Window| {
            let field = &w.prompt.as_ref().unwrap().text;
            (field.text().to_owned(), field.caret(), field.selection())
        };
        let typed = directory.path("re").to_str().unwrap().to_owned();
        let field = &mut w.prompt.as_mut().unwrap().text;
        field.set_text(&typed).unwrap();
        for chord in ["Home", "S-Right", "Tab"] {
            w.chord(chord, false).unwrap();
        }
        finish_completion(&mut w);
        let whole = directory.path("report").to_str().unwrap().to_owned();
        let end = whole.chars().count();
        assert_eq!(prompt(&w), (whole, end, None));
        // A name the entry cannot hold is refused, the text left as it was.
        let typed = directory.path("li").to_str().unwrap().to_owned();
        let field = &mut w.prompt.as_mut().unwrap().text;
        field.set_text(&typed).unwrap();
        w.prompt.as_mut().unwrap().completion = crate::path_completion::State::Idle;
        w.chord("Tab", false).unwrap();
        finish_completion(&mut w);
        assert_eq!(prompt(&w).0, typed);
        assert!(w.path_notice().unwrap().contains("control characters"));
    }

    #[test]
    fn a_paste_goes_into_the_path_question_that_asked_for_it_and_nowhere_else() {
        let (mut w, peer, _keyboard, device) = clipboard_fixture();
        configure(&mut w, 800, 600);
        w.labels.clear();
        w.files = Some(crate::session::Session::start().unwrap());
        w.ui.dispatch(Event::Load(b"document")).unwrap();
        let tab = w.ui.editor().active().unwrap();
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        drain(&peer);
        let ask = |w: &mut Window| {
            assert!(w.file_request("open", tab, 0));
            for chord in ["/", "x", "Left"] {
                w.chord(chord, false).unwrap();
            }
            w.chord("C-v", false).unwrap();
            assert!(w.clipboard.incoming.is_some());
            drain(&peer).1.pop().unwrap()
        };
        let send = |w: &mut Window, mut writer: std::fs::File, text: &[u8]| {
            writer.write_all(text).unwrap();
            drop(writer);
            w.tick(1, true).unwrap();
        };
        let shown = |w: &Window| w.prompt.as_ref().unwrap().text.text().to_owned();

        let writer = ask(&mut w);
        // Return waits for the text that was asked for.
        w.chord("Return", false).unwrap();
        assert!(!w.files.as_ref().unwrap().busy());
        send(&mut w, writer, b"tmp/a b\r\n");
        assert_eq!(shown(&w), "/tmp/a bx");
        assert!(w.notice.is_none());
        w.chord("Escape", false).unwrap();

        let writer = ask(&mut w);
        send(&mut w, writer, b"one\ntwo");
        assert_eq!(shown(&w), "/x");
        assert!(w.path_notice().unwrap().starts_with("Paste refused: "));
        assert!(w.path_notice().unwrap().ends_with("\n/|x"));
        w.chord("End", false).unwrap();
        assert!(w.path_notice().unwrap().starts_with("Open"));
        w.chord("Escape", false).unwrap();

        // The question gone, or another asked, its paste goes nowhere.
        let writer = ask(&mut w);
        w.prompt = None;
        send(&mut w, writer, b"lost");
        assert!(w.clipboard.incoming.is_none());
        let writer = ask(&mut w);
        w.prompt = None;
        assert!(w.file_request("open", tab, 0));
        send(&mut w, writer, b"lost");
        assert!(w.clipboard.incoming.is_none());
        assert_eq!(shown(&w), "");
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), "document");
    }

    #[test]
    fn file_window_requires_a_v5_seat_and_uses_its_own_title() {
        for version in [None, Some(4), Some(5)] {
            let (client, peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_millis(10)))
                .unwrap();
            let mut w = Window::new(client, shm()).unwrap();
            w.files = Some(crate::session::Session::start().unwrap());
            for event in [
                global(1, "wl_compositor", 4),
                global(2, "wl_shm", 1),
                global(3, "xdg_wm_base", 1),
            ] {
                w.event(event).unwrap();
            }
            if let Some(version) = version {
                w.event(global(4, "wl_seat", version)).unwrap();
            }
            let result = w.event(message(SYNC, 0, &[0]));
            if version != Some(5) {
                assert!(result
                    .unwrap_err()
                    .contains("file window requires wl_seat v5+"));
                assert!(w.client.seat().is_none());
                assert!(drain(&peer).0.iter().all(|m| m.object != TOPLEVEL));
            } else {
                result.unwrap();
                assert!(w.client.seat().is_some());
                let (messages, _) = drain(&peer);
                let title = messages
                    .iter()
                    .find(|m| m.object == TOPLEVEL && m.opcode == 2)
                    .unwrap();
                let mut cursor = Cursor::new(&title.payload);
                assert_eq!(
                    cursor.string().unwrap(),
                    "td-editor — experimental file window"
                );
                cursor.finish().unwrap();
            }
        }
    }

    #[test]
    fn path_entry_reports_input_loss_without_erasing_the_path() {
        let (mut w, peer, device) = seat_fixture();
        send_map(&mut w, &peer, device, &map_file());
        focus(&mut w, device);
        w.files = Some(crate::session::Session::start().unwrap());
        w.chord("C-o", false).unwrap();
        w.chord("x", false).unwrap();
        assert!(!w.path_notice().unwrap().contains("paused"));
        w.client.input_mut().synchronized = false;
        assert!(w.path_notice().unwrap().contains("tap and release Shift"));
        w.client.input_mut().map = None;
        assert!(w.path_notice().unwrap().contains("keyboard unavailable"));
        assert_eq!(w.prompt.as_ref().unwrap().text.text(), "x");
        w.chord("Escape", false).unwrap();
        assert!(w.path_notice().is_none());
    }

    #[test]
    fn open_completion_never_repeats_into_the_new_active_tab() {
        for already_open in [false, true] {
            let (mut w, peer, device) = seat_fixture();
            send_map(&mut w, &peer, device, &map_file());
            focus(&mut w, device);
            w.files = Some(crate::session::Session::start().unwrap());
            let directory = std::env::temp_dir().join(format!(
                "td-editor-repeat-{}-{}",
                std::process::id(),
                NEXT_FILE.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&directory).unwrap();
            let path = directory.join("new");
            let old = w.ui.editor().active().unwrap();
            if already_open {
                w.files
                    .as_mut()
                    .unwrap()
                    .initial_open(&mut w.ui, path.clone())
                    .unwrap();
                w.ui.dispatch(Event::SelectTab(old)).unwrap();
            }
            w.files.as_mut().unwrap().open(path).unwrap();
            w.client.input_mut().timing(1000, 0, w.clock).unwrap();
            // No event-loop tick between submission and this held physical press.
            w.event(message(device, 3, &[0, 0, 30, 1])).unwrap();
            crate::test_wait::until("Open completion", || {
                if !w.files.as_ref().unwrap().busy() {
                    return true;
                }
                w.tick(w.clock + 1, true).unwrap();
                false
            });
            let new = w.ui.editor().active().unwrap();
            assert_ne!(new, old);
            assert_eq!(w.ui.editor().document(new).unwrap().text(), "");
            w.tick(w.clock + 1000, true).unwrap();
            assert_eq!(w.ui.editor().document(new).unwrap().text(), "");
            // The held key still needs a release before a fresh press may type.
            w.event(message(device, 3, &[0, 0, 30, 1])).unwrap();
            assert_eq!(w.ui.editor().document(new).unwrap().text(), "");
            key(&mut w, device, 30);
            w.event(message(device, 3, &[0, 0, 30, 1])).unwrap();
            assert_eq!(w.ui.editor().document(new).unwrap().text(), "a");
            std::fs::remove_dir(directory).unwrap();
        }
    }

    #[test]
    fn replacement_map_and_capability_loss_cancel_input_without_losing_text() {
        let (mut w, peer, device) = seat_fixture();
        send_map(&mut w, &peer, device, &map_file());
        focus(&mut w, device);
        w.event(message(device, 3, &[0, 0, 30, 1])).unwrap();
        let tab = w.ui.editor().active().unwrap();
        let text = w.ui.editor().document(tab).unwrap().text().to_owned();
        let invalid = backing_file(&shm(), 4).unwrap();
        send_map(&mut w, &peer, device, &invalid);
        assert!(w.client.input().map.is_none());
        assert!(!w.ui.focused());
        w.tick(1000, true).unwrap();
        key(&mut w, device, 48);
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), text);
        send_map(&mut w, &peer, device, &map_file());
        w.event(message(device, 4, &[0, 0, 0, 0, 0])).unwrap();
        key(&mut w, device, 48);
        assert_ne!(w.ui.editor().document(tab).unwrap().text(), text);
        let seat = w.client.seat().unwrap();
        w.event(message(seat, 0, &[1])).unwrap();
        assert_eq!(drain(&peer).0, [message(device, 0, &[])]);
        assert!(!w.ui.focused());
        assert!(w.client.keyboard().is_none());
        send_map(&mut w, &peer, device, &map_file()); // in-flight retired event
        assert!(w.client.input().map.is_none());
        assert_eq!(w.client.descriptors(), 0);
        w.event(message(seat, 0, &[3])).unwrap();
        assert_ne!(
            w.client.keyboard(),
            Some(device),
            "ID cannot be reused before delete_id"
        );
        w.event(message(DISPLAY, 1, &[device])).unwrap();
        assert_eq!(w.client.kind(device).unwrap(), Kind::Free);
    }

    #[test]
    fn dirty_close_requires_fresh_explicit_discard_and_cancel_restores_session() {
        let (mut w, peer, device) = seat_fixture();
        send_map(&mut w, &peer, device, &map_file());
        focus(&mut w, device);
        key(&mut w, device, 30);
        let tab = w.ui.editor().active().unwrap();
        let revision = w.ui.editor().document(tab).unwrap().revision();
        let before = w.ui.editor().document(tab).unwrap().text().to_owned();
        w.chord("C-s", false).unwrap();
        assert!(w.notice.as_ref().unwrap().contains("save is not connected"));
        w.chord("C-w", false).unwrap();
        assert!(w.ui.editor().document(tab).unwrap().dirty());
        w.event(message(TOPLEVEL, 1, &[])).unwrap();
        assert!(!w.client.closed() && w.quitting);
        w.chord("C-d", true).unwrap();
        assert!(!w.client.closed());
        key(&mut w, device, 48); // modal blocks editing
        w.chord("Escape", false).unwrap();
        assert!(!w.quitting && !w.client.closed());
        let doc = w.ui.editor().document(tab).unwrap();
        assert_eq!(doc.text(), before);
        assert_eq!(doc.revision(), revision);
        w.event(message(TOPLEVEL, 1, &[])).unwrap();
        w.event(message(WM, 0, &[77])).unwrap();
        assert_eq!(drain(&peer).0, [message(WM, 3, &[77])]);
        w.event(message(device, 4, &[0, 4, 0, 0, 0])).unwrap();
        key(&mut w, device, 32); // Ctrl+D
        assert!(w.client.closed());
    }

    #[test]
    fn malformed_keyboard_events_do_not_mutate_state() {
        let (mut w, _peer, device) = seat_fixture();
        for event in [
            message(device, 1, &[0, SURFACE, 3076]),
            message(device, 1, &[0, SURFACE, 3]),
            message(device, 3, &[0, 0, 30, 2]),
            message(device, 3, &[0, 0, 30, 1, 999]),
            message(device, 4, &[0, 1]),
            message(device, 99, &[]),
        ] {
            let generation = w.ui.generation();
            assert!(w.event(event).is_err());
            assert_eq!(w.ui.generation(), generation);
        }
    }

    #[test]
    fn modal_cancel_preserves_selection_prefix_and_next_input() {
        use td_ui::editor_model::{Command, Selection};
        for profile in [Profile::Windows, Profile::Emacs] {
            for cancel in ["Escape", "C-g"] {
                let (mut w, peer, device) = seat_fixture();
                send_map(&mut w, &peer, device, &map_file());
                focus(&mut w, device);
                w.ui.dispatch(Event::Profile(profile)).unwrap();
                key(&mut w, device, 30);
                let tab = w.ui.editor().active().unwrap();
                let revision = w.ui.editor().document(tab).unwrap().revision();
                w.ui.dispatch(Event::Edit {
                    tab,
                    revision,
                    command: Command::Select(Selection {
                        anchor: 0,
                        caret: 2,
                    }),
                })
                .unwrap();
                let original = w.ui.editor().document(tab).unwrap().text().to_owned();
                let view = w.ui.tab_view(tab).unwrap();
                let generation = w.ui.generation();
                let notice = w.notice.clone();
                w.close();
                w.chord(cancel, false).unwrap();
                assert!(!w.quitting && !w.client.closed());
                assert_eq!(w.ui.generation(), generation, "{profile:?}/{cancel}");
                assert_eq!(w.ui.tab_view(tab).unwrap(), view);
                assert_eq!(w.notice, notice);
                let doc = w.ui.editor().document(tab).unwrap();
                assert_eq!(
                    doc.selection(),
                    Selection {
                        anchor: 0,
                        caret: 2
                    }
                );
                assert_eq!(doc.text(), original);
                key(&mut w, device, 48);
                assert_eq!(
                    w.ui.editor().document(tab).unwrap().text(),
                    format!("b{}", &original[2..])
                );

                if profile == Profile::Emacs {
                    w.chord("C-x", false).unwrap();
                    assert!(w.ui.keys().pending());
                    w.close();
                    w.chord(cancel, false).unwrap();
                    assert!(
                        w.ui.keys().pending(),
                        "cancel consumed the preexisting prefix"
                    );
                    w.chord("C-s", false).unwrap();
                    assert!(!w.ui.keys().pending());
                    assert!(w
                        .notice
                        .as_ref()
                        .unwrap()
                        .starts_with("save is not connected"));
                }
            }
        }
    }

    #[test]
    fn seat_removal_drains_retired_events_and_keeps_scratch_text() {
        let (mut w, peer, device) = seat_fixture();
        send_map(&mut w, &peer, device, &map_file());
        focus(&mut w, device);
        key(&mut w, device, 30);
        let tab = w.ui.editor().active().unwrap();
        let text = w.ui.editor().document(tab).unwrap().text().to_owned();
        let seat = w.client.seat().unwrap();
        let pointer = w.client.pointer().unwrap();
        w.event(message(REGISTRY, 1, &[4])).unwrap();
        assert!(w.client.seat().is_none() && w.client.keyboard().is_none() && !w.client.closed());
        assert_eq!(
            drain(&peer).0,
            [
                message(device, 0, &[]),
                message(pointer, 1, &[]),
                message(seat, 3, &[])
            ]
        );
        w.event(message(seat, 0, &[2])).unwrap();
        send_map(&mut w, &peer, device, &map_file());
        assert!(w.client.keyboard().is_none() && w.client.input().map.is_none());
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), text);
        w.event(message(DISPLAY, 1, &[device])).unwrap();
        w.event(message(DISPLAY, 1, &[seat])).unwrap();
    }

    #[test]
    fn close_question_reports_unavailable_and_pending_input_until_restored() {
        let (mut w, peer, device) = seat_fixture();
        send_map(&mut w, &peer, device, &map_file());
        assert!(w
            .notice
            .as_ref()
            .unwrap()
            .contains("waiting for focus/modifier"));
        focus(&mut w, device);
        assert!(w.notice.as_ref().unwrap().starts_with("Keymap ready"));
        key(&mut w, device, 30);
        let tab = w.ui.editor().active().unwrap();
        let text = w.ui.editor().document(tab).unwrap().text().to_owned();
        w.close();
        assert!(w.close_notice().contains("Ctrl+D: Discard and quit"));
        let invalid = backing_file(&shm(), 4).unwrap();
        send_map(&mut w, &peer, device, &invalid);
        assert!(w.close_notice().contains("keyboard unavailable"));
        assert!(w.close_notice().contains("loses ALL scratch text"));
        assert!(!w.close_notice().contains("Ctrl+D"));
        w.close();
        assert!(!w.client.closed());
        send_map(&mut w, &peer, device, &map_file());
        assert!(w.close_notice().contains("input not ready"));
        assert!(w
            .notice
            .as_ref()
            .unwrap()
            .contains("waiting for focus/modifier"));
        key(&mut w, device, 48);
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), text);
        w.event(message(device, 4, &[0, 0, 0, 0, 0])).unwrap();
        assert!(w.notice.as_ref().unwrap().starts_with("Keymap ready"));
        assert!(w.close_notice().contains("Ctrl+D: Discard and quit"));
        key(&mut w, device, 1);
        assert!(!w.quitting && !w.client.closed());
        assert_eq!(w.ui.editor().document(tab).unwrap().text(), text);
    }

    #[test]
    fn full_loop_waits_for_rights_sent_after_the_complete_keymap_event() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(crate::test_wait::LIVENESS))
            .unwrap();
        let worker = std::thread::spawn(move || {
            let mut w = Window::new(client, shm()).unwrap();
            let result = run(&mut w);
            (result, w)
        });
        let mut handshake = [0; 24];
        peer.read_exact(&mut handshake).unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let mut sender = Connection::new(peer.try_clone().unwrap()).unwrap();
        for event in [
            global(1, "wl_compositor", 4),
            global(2, "wl_shm", 1),
            global(3, "xdg_wm_base", 1),
            global(4, "wl_seat", 7),
            message(SYNC, 0, &[0]),
        ] {
            let mut body = Builder::new();
            for word in event.payload.as_chunks::<4>().0 {
                body.u32(u32::from_ne_bytes(*word));
            }
            sender.send(event.object, event.opcode, body, None).unwrap();
        }
        let start = Instant::now();
        let seat = loop {
            assert!(start.elapsed() < crate::test_wait::LIVENESS);
            let (messages, _) = drain(&peer);
            if let Some(id) = messages.iter().find_map(|m| {
                if m.object != REGISTRY {
                    return None;
                }
                let mut c = Cursor::new(&m.payload);
                if c.u32().unwrap() != 4 {
                    return None;
                }
                c.string().unwrap();
                c.u32().unwrap();
                Some(c.u32().unwrap())
            }) {
                break id;
            }
        };
        sender.words(seat, 0, &[2]).unwrap();
        let device = loop {
            assert!(start.elapsed() < crate::test_wait::LIVENESS);
            let (messages, _) = drain(&peer);
            if let Some(m) = messages.iter().find(|m| m.object == seat && m.opcode == 1) {
                break Cursor::new(&m.payload).u32().unwrap();
            }
        };
        let file = map_file();
        let mut map = Builder::new();
        map.u32(1);
        map.u32(file.metadata().unwrap().len() as u32);
        let bytes = map.message(device, 0).unwrap();
        for byte in bytes {
            peer.write_all(&[byte]).unwrap();
        }
        std::thread::sleep(Duration::from_millis(30));
        let mut ping = Builder::new();
        ping.u32(987);
        sender.send(WM, 0, ping, Some(&file)).unwrap();
        for event in [
            message(device, 1, &[0, SURFACE, 0]),
            message(device, 4, &[0, 0, 0, 0, 0]),
            message(device, 5, &[0, 0]),
            message(device, 3, &[0, 0, 30, 1]),
            message(device, 3, &[0, 0, 30, 0]),
            message(TOPLEVEL, 1, &[]),
            message(device, 4, &[0, 4, 0, 0, 0]),
            message(device, 3, &[0, 0, 32, 1]),
        ] {
            let mut body = Builder::new();
            for word in event.payload.as_chunks::<4>().0 {
                body.u32(u32::from_ne_bytes(*word));
            }
            sender.send(event.object, event.opcode, body, None).unwrap();
        }
        let (result, w) = worker.join().unwrap();
        result.unwrap();
        assert!(w.client.closed() && w.quitting);
        assert!(w
            .ui
            .editor()
            .document(w.ui.editor().active().unwrap())
            .unwrap()
            .text()
            .starts_with("atd-editor"));
        assert_eq!(w.client.descriptors(), 0);
        assert!(drain(&peer).0.contains(&message(WM, 3, &[987])));
    }

    #[test]
    fn an_oversize_configure_is_refused_before_acknowledgement() {
        let (mut w, peer) = fixture();
        configure(&mut w, 1, 1);
        drain(&peer);
        w.event(message(TOPLEVEL, 0, &[8193, 1, 0])).unwrap();
        assert!(w
            .event(message(XDG_SURFACE, 0, &[1]))
            .unwrap_err()
            .contains("Wayland configure geometry"));
        assert_eq!(w.ui.geometry().dimensions(), (1, 1));
        assert!(drain(&peer).0.is_empty(), "no acknowledgement");
    }

    #[test]
    fn initial_constructors_fill_reserved_ids_before_dynamic_seat_and_clipboard() {
        // Scratch construction uses the same initialize path as file windows.
        let (stream, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let mut w = Window::new(stream, shm()).unwrap();
        for event in [
            global(1, "wl_compositor", 4),
            global(2, "wl_shm", 1),
            global(3, "xdg_wm_base", 1),
            global(4, "wl_seat", 7),
            global(5, "wl_data_device_manager", 3),
        ] {
            w.event(event).unwrap();
        }
        w.event(message(SYNC, 0, &[0])).unwrap();
        let (requests, descriptors) = drain(&peer);
        let manager = requests
            .iter()
            .filter(|request| request.object == REGISTRY)
            .find_map(|request| {
                let mut payload = Cursor::new(&request.payload);
                payload.u32().unwrap();
                (payload.string().unwrap() == "wl_data_device_manager").then(|| {
                    payload.u32().unwrap();
                    payload.u32().unwrap()
                })
            })
            .unwrap();
        assert!(descriptors.is_empty());
        let mut created = Vec::new();
        for request in requests {
            let mut payload = Cursor::new(&request.payload);
            if request.object == REGISTRY {
                payload.u32().unwrap();
                payload.string().unwrap();
                payload.u32().unwrap();
                created.push(payload.u32().unwrap());
                payload.finish().unwrap();
            } else if matches!(
                (request.object, request.opcode),
                (COMPOSITOR, 0) | (WM, 2) | (XDG_SURFACE, 1)
            ) || (request.object == manager && request.opcode == 1)
            {
                created.push(payload.u32().unwrap());
                if (request.object, request.opcode) == (WM, 2)
                    || (request.object == manager && request.opcode == 1)
                {
                    payload.u32().unwrap();
                }
                payload.finish().unwrap();
            } else {
                assert!(
                    matches!(
                        (request.object, request.opcode),
                        (TOPLEVEL, 2 | 3) | (SURFACE, 6)
                    ),
                    "unexpected initialization request"
                );
                if request.object == TOPLEVEL {
                    payload.string().unwrap();
                }
                payload.finish().unwrap();
            }
        }
        assert_eq!(created, (4..=12).collect::<Vec<_>>());
    }

    #[test]
    #[ignore = "requires an independently launched Weston; set TD_EDITOR_TEST_WAYLAND to its absolute socket"]
    fn weston_presents_the_reference_buffer() {
        let path = std::env::var_os("TD_EDITOR_TEST_WAYLAND").expect("explicit Weston test socket");
        let mut w = Window::new(
            connect(Endpoint::Path(path.into())).unwrap(),
            std::env::temp_dir(),
        )
        .unwrap();
        w.client.words(DISPLAY, 1, &[REGISTRY]).unwrap();
        w.client.words(DISPLAY, 0, &[SYNC]).unwrap();
        let start = Instant::now();
        while w.frames.wait(1).unwrap().is_none() {
            assert!(
                start.elapsed() < INITIAL_DEADLINE,
                "Weston presentation timeout"
            );
            while let Some(m) = w.client.connection().take().unwrap() {
                w.event(m).unwrap();
            }
            w.draw().unwrap();
            if w.frames.wait(1).unwrap().is_none() {
                w.client.connection().read_more().unwrap();
            }
        }
        assert!(!w.client.buffers().is_empty());
        assert!(!w.client.pixels().is_empty());
    }
}
