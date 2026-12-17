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

use crate::client::{App, Client, Tag};
use crate::clipboard::{Incoming, Outgoing, PasteError, Text};
use crate::keys::Help;
use crate::prose::Faces;
use crate::raster::Surface;
use crate::theme::Theme;
use crate::theme_file::Kept;
use crate::typeface::Typeface;
use crate::wire::Message;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;
use td_widgets::clipboard::{Access, Device};
use td_widgets::session::{Destination, Host, Reader, Session, Themes};
use td_widgets::window::{Presenter, Submission};

type Result<T> = std::result::Result<T, String>;

static WINDOW_STORAGE: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

pub use td_widgets::window::{
    Clipboard, Flow, FrameText, Handler, Input, NativeAction, NoClipboard, PointerPhase, Refusal,
    DEFAULT_HEIGHT, DEFAULT_WIDTH,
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
    type Peer = std::fs::File;
    fn begin_error(error: td_widgets::transfer::BeginError) -> PasteError {
        error.into()
    }
    fn open(
        &mut self,
        receiver: td_widgets::transfer::Receiver,
    ) -> std::result::Result<(Incoming, Self::Peer), PasteError> {
        Incoming::with_receiver(receiver)
    }
    fn receive_text(&mut self, peer: &Self::Peer) -> Result<()> {
        self.receive(peer)
    }
    fn receive_image(&mut self, peer: &Self::Peer) -> Result<String> {
        Client::receive_image(self, peer)
    }
}

/// Optional visible text and desktop search requests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Object {
    VisibleText,
}

impl Tag for Object {
    fn retired(self) -> bool {
        false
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

impl Reader<PasteError> for Incoming {
    fn expired(&self, now: u64) -> bool {
        Incoming::expired(self, now)
    }
    fn read_step(
        &mut self,
        storage: &dyn td_alloc::Reservations,
        now: u64,
    ) -> std::result::Result<bool, PasteError> {
        Incoming::read_step(self, storage, now)
    }
    fn into_bytes(self) -> std::result::Result<Vec<u8>, PasteError> {
        Incoming::into_bytes(self)
    }
}

impl Destination for Outgoing {
    type Right = std::os::fd::OwnedFd;
    type Error = std::io::Error;
    fn begin(right: Self::Right, text: Text, now: u64) -> Option<Self> {
        Outgoing::begin_text(right, text, now).ok()
    }
    fn expired(&self, now: u64) -> bool {
        Outgoing::expired(self, now)
    }
    fn step(&mut self, now: u64) -> std::io::Result<bool> {
        Outgoing::step(self, now)
    }
    fn cancel(self) -> std::io::Result<()> {
        Outgoing::cancel(self)
    }
}

impl Themes for Kept {
    fn current(&self) -> &'static Theme {
        self.theme()
    }
    fn advance(&mut self) -> Result<()> {
        Kept::advance(self)
    }
}

impl Host for Client<Object> {
    fn enable_pool_retry(&mut self) {
        self.retry_live_pool_writes();
    }
    fn acknowledge(&mut self, serial: u32) -> Result<()> {
        Client::acknowledge(self, serial)
    }
    fn wait_ms(&self, now: u64) -> u64 {
        Client::wait_ms(self, now)
    }
    fn set_wait(&mut self, millis: u64) {
        self.connection().set_wait(Duration::from_millis(millis));
    }
    fn repeat_chord_into<'a>(
        &mut self,
        now: u64,
        storage: &'a mut [u8; crate::keyboard::KEY_BYTES],
    ) -> Result<Option<&'a str>> {
        Client::repeat_chord_into(self, now, storage)
    }
    fn arm(&mut self, key: u32, now: u64) {
        Client::arm(self, key, now);
    }
    fn cancel_repeat(&mut self) {
        Client::cancel_repeat(self);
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
        describe: bool,
        paint: &mut td_widgets::window::PaintFrame<'_>,
    ) -> Result<Submission> {
        Ok(
            if self.present_described(
                surface.width,
                surface.height,
                describe.then_some(Object::VisibleText),
                &mut |pixels, _, text| paint(pixels, text).map(|()| crate::client::Changed::All),
            )? {
                Submission::Presented
            } else if self.frame_deferred() {
                Submission::Deferred
            } else {
                Submission::NoBuffer
            },
        )
    }
}

pub struct Window<'h, H: Handler> {
    session: Session<'h, H, Client<Object>, Kept>,
}

impl<'h, H: Handler> Window<'h, H> {
    pub fn new(handler: &'h mut H, stream: UnixStream, temporary: PathBuf) -> Result<Self> {
        let client = Client::new(stream, temporary)?;
        Ok(Self {
            session: Session::new_in(&WINDOW_STORAGE, handler, client, Kept::default())?,
        })
    }

    /// Draws the window's text in `typeface`'s outline face, fitted to the
    /// grid at the surface's scale, instead of the bitmap face.
    pub fn with_typeface(mut self, typeface: Typeface) -> Self {
        self.session.view.painter.typeface = Some(typeface);
        self
    }

    /// Draws the window's prose glyphs (`raster::TextFamily`) from
    /// `faces`, sized at the surface's scale, instead of as cells.
    pub fn with_prose(mut self, faces: Faces) -> Self {
        self.session.view.painter.prose = Some(faces);
        self
    }

    /// Paints in the theme the file at `path` names and keeps the chord's
    /// choice there. No file is the default theme; a file that cannot be
    /// read or names no theme is the default too, with a notice, and the
    /// chord's next choice replaces it.
    pub fn with_theme_file(mut self, path: PathBuf) -> Self {
        let (theme, notice) = Kept::load(path);
        if let Some(notice) = notice {
            self.session.handler.notice(&notice);
        }
        self.session.theme = theme;
        self
    }

    pub fn theme(&self) -> &'static Theme {
        self.session.theme.theme()
    }

    /// The key list's state: whether it is shown, and from which line.
    pub fn help(&self) -> Help {
        self.session.view.help()
    }

    pub fn handler(&self) -> &H {
        self.session.handler
    }
    pub fn handler_mut(&mut self) -> &mut H {
        self.session.handler
    }
    pub fn surface(&self) -> Surface {
        self.session.view.frame.surface()
    }
}

impl<H: Handler> App for Window<'_, H> {
    type Tag = Object;

    fn client(&mut self) -> &mut Client<Object> {
        &mut self.session.client
    }

    fn needs_descriptor(&self, _: &Message) -> Result<bool> {
        Ok(false)
    }

    fn descriptor_wait(&mut self) {}

    fn tick(&mut self, now: u64) -> Result<()> {
        self.session.tick(now);
        Ok(())
    }

    fn event(&mut self, message: Message) -> Result<()> {
        if matches!(
            self.session.client.kind(message.object),
            Ok(crate::client::Kind::App(Object::VisibleText))
        ) {
            if message.opcode == 2 {
                return self
                    .session
                    .client
                    .answer_desktop(&message, 2, |request, out| {
                        self.session
                            .view
                            .desktop_action(self.session.handler, request, out)
                    });
            }
            return self.session.client.answer_search(&message, |query, out| {
                self.session.handler.desktop_search(query, out)
            });
        }
        self.session.dispatch(&message, Client::handle)
    }

    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        self.session.end_turn(now, idle)
    }

    fn draw(&mut self) -> Result<()> {
        self.session.draw()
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
