//! The widget window: the `App` that presents what a program paints into
//! a raster over the surface and drives the program's [`Handler`] with
//! what the window receives — keypresses as the keymap's chords, the left
//! button's press, drag and release in surface pixels with Shift and
//! Control, the right button's press asking for a context menu, the
//! pointer while Control is held, wheel travel in rows and
//! columns, the surface laid out again on configure,
//! focus, the close request and the text of a paste it asked for — and
//! polls it each turn under the wait it asks for, so a program whose work
//! arrives on a channel from another thread is served without a
//! descriptor of its own in the loop. The window owns the client, the
//! pinned face, the pointer, the clipboard's transfers and the theme it
//! paints in, which `theme::CHORD` moves on and the program's theme file
//! keeps, and the key list `keys::CHORD` shows over the frame; the handler
//! owns everything else, its widgets and their compositions included,
//! and copies and pastes through the [`Clipboard`] handed it with each
//! input.

use crate::client::{App, Client, ClipboardEvent, Handled, KeyboardEvent, Tag};
use crate::clipboard::{Incoming, Outgoing, PasteError};
use crate::keys::Help;
use crate::pointer;
use crate::prose::Faces;
use crate::raster::Surface;
use crate::theme::Theme;
use crate::theme_file::Kept;
use crate::typeface::Typeface;
use crate::wire::Message;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;
use td_widgets::clipboard::{Access, Cancel, Device, StartError, Transfers};
use td_widgets::session::{Host, Session};
use td_widgets::window::{Action, Presenter, Submission, Turn, TurnTarget, View};

type Result<T> = std::result::Result<T, String>;

static WINDOW_STORAGE: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

pub use td_widgets::window::{
    Clipboard, Flow, Handler, Input, NoClipboard, PointerPhase, Refusal, DEFAULT_HEIGHT,
    DEFAULT_WIDTH,
};

/// The window's half of the clipboard, over its client and its transfers.
pub type WindowClipboard<'w> = td_widgets::clipboard::WindowClipboard<'w, Client<Object>>;

impl Device for Client<Object> {
    type Incoming = Incoming;
    type Outgoing = Outgoing;
    type Error = PasteError;

    fn access(&self) -> Access {
        Access {
            device: self.clipboard(),
            focused: self.input().focused,
        }
    }
    fn has_text(&self) -> bool {
        self.selection_mime().is_some()
    }
    fn has_image(&self) -> bool {
        self.selection_image_mime().is_some()
    }
    fn publish(&mut self, serial: u32) -> Result<()> {
        self.offer_selection(serial).map(drop)
    }
    fn request_text(
        &mut self,
        storage: &dyn td_alloc::Reservations,
        now: u64,
    ) -> std::result::Result<Incoming, StartError<PasteError>> {
        let (incoming, peer) = Incoming::open_text(storage, now, crate::clipboard::MAX_BYTES)
            .map_err(StartError::Endpoint)?;
        self.receive(&peer).map_err(StartError::Transport)?;
        Ok(incoming)
    }
    fn request_image(
        &mut self,
        storage: &dyn td_alloc::Reservations,
        now: u64,
    ) -> std::result::Result<(Incoming, String), StartError<PasteError>> {
        let (incoming, peer) = Incoming::open_image(storage, now).map_err(StartError::Endpoint)?;
        let mime = self.receive_image(&peer).map_err(StartError::Transport)?;
        Ok((incoming, mime))
    }
}

type Board = Transfers<Incoming, Outgoing>;

/// The window owns no Wayland objects of its own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Object {}

impl Tag for Object {
    fn retired(self) -> bool {
        match self {}
    }
}

impl td_widgets::window::Control for Client<Object> {
    fn closed(&self) -> bool {
        Client::closed(self)
    }
    fn withdraw(&mut self) -> Result<()> {
        self.withdraw_selection().map(drop)
    }
    fn scrub(&mut self) -> Result<()> {
        self.scrub_frames()
    }
    fn close(&mut self) {
        Client::close(self);
    }
}

impl Host for Client<Object> {
    type SendError = std::io::Error;
    fn cancel_send(transfer: Outgoing) -> std::io::Result<()> {
        transfer.cancel()
    }
    fn pointer_state(&self) -> (bool, crate::keyboard::Held) {
        (self.entered().is_some(), self.input().held())
    }
}

impl Presenter for Client<Object> {
    fn ready(&self) -> bool {
        self.can_present()
    }

    fn title(&mut self, title: &str) -> Result<()> {
        self.set_title(title)
    }

    fn app_id(&mut self, id: &str) -> Result<()> {
        self.set_app_id(id)
    }
    fn commit(&mut self) -> Result<()> {
        Client::commit(self)
    }

    fn submit(
        &mut self,
        surface: Surface,
        paint: &mut dyn FnMut(&mut [u8]) -> Result<()>,
    ) -> Result<Submission> {
        Ok(if self.present(surface.width, surface.height, paint)? {
            Submission::Presented
        } else if self.frame_deferred() {
            Submission::Deferred
        } else {
            Submission::NoBuffer
        })
    }
}

pub struct Window<'h, H: Handler> {
    client: Client<Object>,
    handler: &'h mut H,
    view: View,
    /// The theme every frame is painted in, and the file it is kept in
    /// when the window was given one.
    theme: Kept,
    clock: u64,
    board: Board,
}

impl<'h, H: Handler> Window<'h, H> {
    pub fn new(handler: &'h mut H, stream: UnixStream, temporary: PathBuf) -> Result<Self> {
        let mut client = Client::new(stream, temporary)?;
        if handler.retry_live_pool_writes() {
            client.retry_live_pool_writes();
        }
        Ok(Self {
            client,
            handler,
            view: View::new_in(&WINDOW_STORAGE)?,
            theme: Kept::default(),
            clock: 0,
            board: Board::default(),
        })
    }

    /// Draws the window's text in `typeface`'s outline face, fitted to the
    /// grid at the surface's scale, instead of the bitmap face.
    pub fn with_typeface(mut self, typeface: Typeface) -> Self {
        self.view.painter.typeface = Some(typeface);
        self
    }

    /// Draws the window's prose glyphs (`raster::TextFamily`) from
    /// `faces`, sized at the surface's scale, instead of as cells.
    pub fn with_prose(mut self, faces: Faces) -> Self {
        self.view.painter.prose = Some(faces);
        self
    }

    /// Paints in the theme the file at `path` names and keeps the chord's
    /// choice there. No file is the default theme; a file that cannot be
    /// read or names no theme is the default too, with a notice, and the
    /// chord's next choice replaces it.
    pub fn with_theme_file(mut self, path: PathBuf) -> Self {
        let (theme, notice) = Kept::load(path);
        if let Some(notice) = notice {
            self.handler.notice(&notice);
        }
        self.theme = theme;
        self
    }

    pub fn theme(&self) -> &'static Theme {
        self.theme.theme()
    }

    /// The key list's state: whether it is shown, and from which line.
    pub fn help(&self) -> Help {
        self.view.help()
    }

    pub fn handler(&self) -> &H {
        self.handler
    }
    pub fn handler_mut(&mut self) -> &mut H {
        self.handler
    }
    pub fn surface(&self) -> Surface {
        self.view.frame.surface()
    }

    fn session(&mut self) -> Session<'_, H, Client<Object>> {
        Session {
            client: &mut self.client,
            handler: self.handler,
            view: &mut self.view,
            board: &mut self.board,
            clock: self.clock,
            storage: &WINDOW_STORAGE,
        }
    }

    fn lose_focus(&mut self) -> Result<()> {
        let action = self.view.focus(false);
        self.act(action)
    }

    fn next_theme(&mut self) {
        if let Err(why) = self.theme.advance() {
            self.handler.notice(&why);
        }
    }

    fn act(&mut self, action: Action<'_>) -> Result<()> {
        match action {
            Action::Middle(x, y) => self
                .session()
                .deliver_with(None, |handler, _| handler.middle(x, y))?,
            Action::Theme => self.next_theme(),
            Action::OpenKeys => self.session().show_keys()?,
            Action::Arm(key) => self.client.arm(key, self.clock),
            Action::CancelRepeat => self.client.cancel_repeat(),
            Action::Ignore => {}
            Action::Deliver { serial, input, arm } => {
                if matches!(input, Input::Focus(false)) {
                    self.session().cancel_paste(Cancel::Focus);
                }
                self.session()
                    .deliver_with(serial, |handler, clipboard| handler.input(input, clipboard))?;
                if let Some(key) = self.view.arm_after_input(self.client.closed(), arm) {
                    self.client.arm(key, self.clock);
                }
            }
        }
        Ok(())
    }

    fn keyboard(&mut self, event: KeyboardEvent) -> Result<()> {
        let action = self
            .view
            .keyboard_in(&WINDOW_STORAGE, &event, |why| self.handler.notice(why));
        self.act(action)
    }

    fn pointer(&mut self, event: pointer::Event) -> Result<()> {
        let action = self.view.pointer_in(
            &WINDOW_STORAGE,
            event,
            self.client.entered().is_some(),
            self.client.input().held(),
        )?;
        self.act(action)
    }

    /// The client's clipboard outcomes: the window's half of each.
    fn clipboard(&mut self, event: ClipboardEvent) {
        self.board.event(
            event,
            |right, text| Outgoing::begin_text(right, text, self.clock).ok(),
            Outgoing::cancel,
            |why| self.handler.notice(why),
        );
    }

    /// The data device went with its seat or its manager: the transfers
    /// end and the text behind the source is dropped.
    fn release_clipboard(&mut self) {
        self.board
            .release(Outgoing::cancel, |why| self.handler.notice(why));
    }
}

impl<H: Handler> TurnTarget for Window<'_, H> {
    fn closed(&self) -> bool {
        self.client.closed()
    }

    fn poll(&mut self, now: u64) -> Result<()> {
        let flow = self.handler.poll(now);
        self.session().after_handler(flow, Ok(()))
    }

    fn schedule_wait(&mut self, now: u64) {
        let wait = Turn::wait_ms(
            self.client.wait_ms(now),
            self.handler.wait_ms(now),
            self.board.pending(),
        );
        self.client
            .connection()
            .set_wait(Duration::from_millis(wait));
    }

    fn receive_paste(&mut self, now: u64, turn: Turn) -> Result<()> {
        match self.board.paste.receive(
            turn,
            self.view.focused(),
            |incoming| incoming.expired(now),
            |incoming| incoming.read_step(&WINDOW_STORAGE, now),
            Incoming::into_bytes,
        ) {
            Ok(None) => {}
            Ok(Some(payload)) => self.session().deliver(payload.input())?,
            Err(notice) => self.handler.notice(notice.render(&mut [0; 128])),
        }
        Ok(())
    }

    fn send_copy(&mut self, now: u64, turn: Turn) {
        self.board.write(
            turn,
            |outgoing| outgoing.expired(now),
            |outgoing| outgoing.step(now),
            |why| self.handler.notice(why),
        );
    }

    fn repeat_key(&mut self, now: u64) -> Result<()> {
        let mut storage = [0; crate::keyboard::KEY_BYTES];
        if let Some(chord) = self.client.repeat_chord_into(now, &mut storage)? {
            let action = self.view.repeat_key(chord);
            self.act(action)?;
        }
        Ok(())
    }
}

impl<H: Handler> App for Window<'_, H> {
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
        Ok(())
    }

    fn event(&mut self, message: Message) -> Result<()> {
        match self.client.handle(&message, self.clock)? {
            Handled::Bound => {
                let resize = self
                    .view
                    .bind_in(&WINDOW_STORAGE, &mut self.client, self.handler)?;
                self.session().deliver(resize)?;
            }
            Handled::Configure { size, serial } => {
                if let Some(surface) = self
                    .view
                    .configure_in(&WINDOW_STORAGE, size, |why| self.handler.notice(why))
                {
                    self.session().cancel_pointer()?;
                    self.session().deliver(Input::Resize(surface))?;
                }
                self.client.acknowledge(serial)?;
            }
            // A paste in flight is dropped with the request, as the
            // editor drops its own: a handler that keeps the window
            // asks again.
            Handled::CloseRequested => {
                self.session().cancel_paste(Cancel::Close);
                self.session().deliver(Input::Close)?;
            }
            Handled::Keyboard(event) => self.keyboard(event)?,
            Handled::Pointer(event) => self.pointer(event)?,
            Handled::Clipboard(event) => self.clipboard(event),
            // The widget window never asks for the primary selection.
            Handled::Primary(_) => {}
            Handled::Capabilities { keyboard, pointer } => {
                if !pointer {
                    self.session().reset_pointer()?;
                }
                if !keyboard {
                    self.lose_focus()?;
                }
            }
            // The client released the data device with the seat.
            Handled::SeatRemoved => {
                self.session().reset_pointer()?;
                self.release_clipboard();
                self.lose_focus()?;
            }
            Handled::GlobalRemoved { required: true, .. } => {
                return Err(td_alloc::string_in(
                    &WINDOW_STORAGE,
                    "required Wayland global was removed",
                )
                .unwrap_or_default())
            }
            Handled::Unhandled => {
                return Err(td_widgets::client::unexpected_event_in(
                    &WINDOW_STORAGE,
                    &message,
                ))
            }
            // Input already in the socket can precede the recovered frame.
            // The compositor orders its callback among those input events.
            Handled::FrameDone => self.view.frame.frame_done(),
            Handled::Done | Handled::GlobalRemoved { .. } => {}
        }
        // Whatever moved the pointer, Control, focus or the devices: the
        // motion first, then the hover.
        self.session().update_pointer()
    }

    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        self.clock = now;
        let turn = if idle { Turn::Idle } else { Turn::Busy };
        turn.finish(self, now)
    }

    fn draw(&mut self) -> Result<()> {
        if self.client.closed() {
            return Ok(());
        }
        if self.view.draw_in(
            &WINDOW_STORAGE,
            &mut self.client,
            self.handler,
            self.theme.theme(),
        )? {
            // A paint can advance a handler's hit targets before the file
            // write fails. Discard gestures aimed at the old frame.
            self.client.cancel_repeat();
            self.session().reset_pointer()?;
            self.session().cancel_paste(Cancel::Deferred);
            self.session().update_pointer()?;
        }
        Ok(())
    }
}

/// Runs `handler` in a window over `stream`, its pool files under
/// `temporary`, until the window closes, its text in `typeface` when given
/// one and its colours in the theme its program's file under the
/// configuration home names (`theme_file::host_path`); the handler stays
/// the caller's whichever way the loop ends.
pub fn run<H: Handler>(
    handler: &mut H,
    stream: UnixStream,
    temporary: PathBuf,
    typeface: Option<Typeface>,
) -> Result<()> {
    run_with_prose(handler, stream, temporary, typeface, None)
}

/// `run`, its prose glyphs drawn from `prose` when given them.
pub fn run_with_prose<H: Handler>(
    handler: &mut H,
    stream: UnixStream,
    temporary: PathBuf,
    typeface: Option<Typeface>,
    prose: Option<Faces>,
) -> Result<()> {
    let theme_path = crate::theme_file::host_path(handler.app_id());
    let mut window = Window::new(handler, stream, temporary)?;
    if let Some(typeface) = typeface {
        window = window.with_typeface(typeface);
    }
    if let Some(prose) = prose {
        window = window.with_prose(prose);
    }
    if let Some(path) = theme_path {
        window = window.with_theme_file(path);
    }
    crate::client::run(&mut window)
}
#[cfg(test)]
mod tests {
    use crate::clipboard::PasteError;
    use std::io;
    use td_widgets::clipboard::Notice;

    #[test]
    fn paste_notices_keep_static_reasons_and_numeric_io_failures() {
        let mut scratch = [0; 128];
        assert_eq!(
            Notice::Failed(PasteError::Reason("clipboard text is not UTF-8")).render(&mut scratch),
            "paste failed: clipboard text is not UTF-8"
        );
        assert_eq!(
            Notice::<PasteError>::Endpoint(io::Error::from_raw_os_error(24).into())
                .render(&mut scratch),
            "paste refused: clipboard endpoint: os error 24"
        );
        assert_eq!(
            Notice::<PasteError>::Failed(io::Error::from(io::ErrorKind::OutOfMemory).into())
                .render(&mut scratch),
            "paste failed: storage refused"
        );
    }
}
