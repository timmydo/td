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
use crate::clipboard::{Incoming, Outgoing, OwnedText, Text, MAX_BYTES};
pub use crate::driven::PointerPhase;
use crate::font::Font;
use crate::keys::{self, Help, Overlay, Section, Step};
use crate::pointer::{self, Wheel};
use crate::prose::Faces;
use crate::raster::{Raster, Scale, Surface};
use crate::theme::{self, Theme};
use crate::theme_file::Kept;
use crate::typeface::Typeface;
use crate::wire::Message;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

type Result<T> = std::result::Result<T, String>;

/// The extent a toplevel is laid out for until the compositor's first
/// configure names one.
pub const DEFAULT_WIDTH: usize = 800;
pub const DEFAULT_HEIGHT: usize = 600;

/// The left button, as `wl_pointer.button` names it.
const LEFT: u32 = 0x110;
/// The right button, which asks for a context menu.
const RIGHT: u32 = 0x111;
/// The middle button, which a handler may take (`Handler::middle`).
const MIDDLE: u32 = 0x112;

/// The longest a turn waits while a clipboard transfer is pending: its
/// endpoint is not in the loop's wait, so the transfer is stepped at
/// this pace.
const TRANSFER_WAIT: u64 = 10;

/// What a handler answers: keep going, or close the window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Flow {
    Continue,
    Quit,
}

/// What the window hands the handler. Pointer positions are the
/// surface's physical pixels, signed so travel past an edge is
/// representable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Input<'a> {
    /// A press as the keymap spells it (`a`, `C-x`, `S-Right`), `repeat`
    /// for a delivery the repeat clock made.
    Key {
        chord: &'a str,
        repeat: bool,
    },
    /// The left button; `extend` is Shift and `follow` Control held at
    /// the press, read from the keyboard's synchronized modifier state
    /// while the window has focus, and both false on a move or a release.
    /// A handler follows the link under a `follow` press (`links`, `open`)
    /// and takes the press as a plain one where there is none.
    Pointer {
        phase: PointerPhase,
        x: i64,
        y: i64,
        extend: bool,
        follow: bool,
    },
    /// The right button's press, at the pointer, while the left is not
    /// held and the key list is closed: the handler opens the context
    /// menu of what lies there. Its release is nothing, and holding it
    /// is no drag: a menu it opens is chosen from by a click.
    Context {
        x: i64,
        y: i64,
    },
    /// The pointer left, or the device went, while the button was held:
    /// the handler ends its drag without a release.
    CancelPointer,
    /// The pointer's position while Control is held and the pointer has
    /// entered the surface (a held button's grab keeps it entered past an
    /// edge), the window focused, so a handler can mark the link a
    /// Control-press there would follow; `None` once any of that ends.
    /// Delivered on a change only, button held or not.
    Hover(Option<(i64, i64)>),
    /// Wheel travel per frame in cell rows and columns.
    Wheel {
        rows: isize,
        columns: isize,
    },
    /// The surface the handler paints and lays out for.
    Resize(Surface),
    Focus(bool),
    /// The compositor asks the window to close: `Flow::Quit` closes it,
    /// and `Flow::Continue` keeps it, for a handler with something to
    /// ask about first; the request comes again when it is repeated.
    Close,
    /// The selection's text, whole, that `Clipboard::paste` asked for.
    Paste(&'a str),
    /// The selection's picture, whole and undecoded, that
    /// `Clipboard::paste_image` asked for, and the MIME it came as
    /// (`data::PNG` or `data::JPEG`, in the offer's spelling).
    PasteImage {
        mime: &'a str,
        bytes: &'a [u8],
    },
}

/// Why the clipboard refused a copy or a paste; `Display` says it for a
/// status line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The seat has no data device: the compositor offers no clipboard.
    NoDevice,
    /// The window has no keyboard focus, which a selection follows.
    NoFocus,
    /// The request is not answering a key or button press of the user's,
    /// whose serial a selection is set at.
    NoSerial,
    /// The text offered last is still being sent.
    Sending,
    /// A paste is still arriving.
    Pasting,
    /// The selection offers no text.
    NoSelection,
    /// The selection offers no picture a paste could ask for.
    NoImage,
    /// The text is past `clipboard::MAX_BYTES`.
    TooLong,
    /// No private endpoint for the paste could be made: the process is
    /// at its descriptor limit.
    NoEndpoint,
    /// This adapter does not accept budget-owned clipboard text.
    UnsupportedOwnership,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoDevice => "the compositor offers no clipboard",
            Self::NoFocus => "the window has no keyboard focus",
            Self::NoSerial => "the clipboard answers a key or button press only",
            Self::Sending => "the last copy is still being sent",
            Self::Pasting => "a paste is still arriving",
            Self::NoSelection => "the clipboard holds no text",
            Self::NoImage => "the clipboard holds no picture",
            Self::TooLong => "the text is too long for the clipboard",
            Self::NoEndpoint => "no endpoint for the paste could be made",
            Self::UnsupportedOwnership => "the clipboard adapter cannot retain owned text",
        })
    }
}

/// The clipboard as a handler reaches it with each input: a copy offers
/// text as the seat's selection, a paste asks the selection for its
/// text, which arrives as `Input::Paste` once it is whole, or for its
/// picture, which arrives as `Input::PasteImage`. The window's
/// is `WindowClipboard`; a test or a headless run hands `NoClipboard`,
/// which refuses everything.
pub trait Clipboard {
    /// Whether the seat has a data device.
    fn available(&self) -> bool;
    /// Whether the selection offers text a paste could ask for.
    fn has_text(&self) -> bool;
    /// Whether a paste is arriving.
    fn pasting(&self) -> bool;
    /// Offers `text` as the seat's selection at the serial of the press
    /// being delivered, the window focused; a paste in flight is dropped.
    /// The text is kept for the sends that follow until the compositor
    /// cancels the source or another copy replaces it.
    fn copy(&mut self, text: Arc<str>) -> std::result::Result<(), Refusal>;
    /// Offers text without converting or discarding its budget ownership.
    /// Adapters must explicitly support this; the default refuses intact.
    fn copy_owned(&mut self, _text: OwnedText) -> std::result::Result<(), Refusal> {
        Err(Refusal::UnsupportedOwnership)
    }
    /// Asks the selection for its text over a fresh private endpoint, the
    /// window focused; it arrives as `Input::Paste` when whole, or a
    /// notice says why not.
    fn paste(&mut self) -> std::result::Result<(), Refusal>;
    /// Whether the selection offers a picture `paste_image` could ask
    /// for; none without a clipboard.
    fn has_image(&self) -> bool {
        false
    }
    /// Asks the selection for its picture as `paste` asks for text; it
    /// arrives as `Input::PasteImage` when whole. Refused as `NoImage`
    /// where `has_image` is false.
    fn paste_image(&mut self) -> std::result::Result<(), Refusal> {
        Err(Refusal::NoImage)
    }
}

/// No clipboard: every request is refused as `Refusal::NoDevice`.
pub struct NoClipboard;

impl Clipboard for NoClipboard {
    fn available(&self) -> bool {
        false
    }
    fn has_text(&self) -> bool {
        false
    }
    fn pasting(&self) -> bool {
        false
    }
    fn copy(&mut self, _: Arc<str>) -> std::result::Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
    fn copy_owned(&mut self, _: OwnedText) -> std::result::Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
    fn paste(&mut self) -> std::result::Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
    fn paste_image(&mut self) -> std::result::Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
}

/// The window's half of the clipboard, over its client and its transfers.
pub struct WindowClipboard<'w> {
    client: &'w mut Client<Object>,
    board: &'w mut Board,
    clock: u64,
}

impl Clipboard for WindowClipboard<'_> {
    fn available(&self) -> bool {
        self.client.clipboard()
    }

    fn has_text(&self) -> bool {
        self.client.selection_mime().is_some()
    }

    fn has_image(&self) -> bool {
        self.client.selection_image_mime().is_some()
    }

    fn pasting(&self) -> bool {
        self.board.incoming.is_some()
    }

    fn copy(&mut self, text: Arc<str>) -> std::result::Result<(), Refusal> {
        self.offer(Text::Legacy(text))
    }

    fn copy_owned(&mut self, text: OwnedText) -> std::result::Result<(), Refusal> {
        self.offer(Text::Owned(text))
    }

    fn paste(&mut self) -> std::result::Result<(), Refusal> {
        self.begin_paste(false)
    }

    fn paste_image(&mut self) -> std::result::Result<(), Refusal> {
        self.begin_paste(true)
    }
}

impl WindowClipboard<'_> {
    fn offer(&mut self, text: Text) -> std::result::Result<(), Refusal> {
        if self.board.error.is_some() {
            return Err(Refusal::NoDevice);
        }
        if !self.client.clipboard() {
            return Err(Refusal::NoDevice);
        }
        if !self.client.input().focused {
            return Err(Refusal::NoFocus);
        }
        let serial = self.board.serial.ok_or(Refusal::NoSerial)?;
        if self.board.outgoing.is_some() {
            return Err(Refusal::Sending);
        }
        if text.len() > MAX_BYTES {
            return Err(Refusal::TooLong);
        }
        // A request the connection refused ends the loop once the input
        // is handled, as the editor's window ends on it; nothing is kept
        // behind a source that may not be live.
        if let Err(e) = self.client.offer_selection(serial) {
            self.board.text = None;
            self.board.error = Some(e);
            return Err(Refusal::NoDevice);
        }
        self.board.text = Some(text);
        if self.board.incoming.take().is_some() {
            self.board.notice = Some("paste cancelled: a copy replaced the selection".into());
        }
        Ok(())
    }

    /// A paste of the selection's text, or its picture.
    fn begin_paste(&mut self, image: bool) -> std::result::Result<(), Refusal> {
        if self.board.error.is_some() {
            return Err(Refusal::NoDevice);
        }
        if !self.client.clipboard() {
            return Err(Refusal::NoDevice);
        }
        if !self.client.input().focused {
            return Err(Refusal::NoFocus);
        }
        if self.board.incoming.is_some() {
            return Err(Refusal::Pasting);
        }
        if image && self.client.selection_image_mime().is_none() {
            return Err(Refusal::NoImage);
        }
        if !image && self.client.selection_mime().is_none() {
            return Err(Refusal::NoSelection);
        }
        // An endpoint the process cannot make is the paste's refusal,
        // not the connection's failure: the window goes on, as the
        // editor's does.
        let begun = if image {
            Incoming::begin_image(self.clock)
        } else {
            Incoming::begin(self.clock)
        };
        let (incoming, peer) = match begun {
            Ok(pair) => pair,
            Err(e) => {
                self.board.notice = Some(format!("paste refused: clipboard endpoint: {e}").into());
                return Err(Refusal::NoEndpoint);
            }
        };
        // A picture keeps the MIME its receive named, so what arrives is
        // delivered as what was asked for.
        let asked = if image {
            self.client.receive_image(&peer).map(Some)
        } else {
            self.client.receive(&peer).map(|()| None)
        };
        let mime = match asked {
            Ok(mime) => mime,
            Err(e) => {
                self.board.error = Some(e);
                return Err(Refusal::NoDevice);
            }
        };
        drop(peer);
        self.board.incoming = Some((incoming, mime));
        Ok(())
    }
}

/// The transfers and the text behind the live source, the window's.
#[derive(Default)]
struct Board {
    text: Option<Text>,
    outgoing: Option<Outgoing>,
    /// The paste in flight, with the picture MIME it asked for (none for
    /// text), kept together so neither outlives the other.
    incoming: Option<(Incoming, Option<String>)>,
    /// The serial of the press being delivered, for a copy it asks.
    serial: Option<u32>,
    /// A notice a request raised, given to the handler once the input
    /// it came from is handled.
    notice: Option<std::borrow::Cow<'static, str>>,
    /// A connection error a request met, which ends the loop once the
    /// input it came from is handled.
    error: Option<String>,
}

/// The program behind a widget window. It names the toplevel, reads the
/// window's inputs, is polled each turn, and paints the surface when it
/// says it must.
pub trait Handler {
    /// Keep a mapped window alive while frame or cursor storage is full.
    fn retry_live_pool_writes(&self) -> bool {
        false
    }
    /// Called after an unobscured handler frame was submitted. A deferred paint has
    /// not been shown and cannot establish when an action became visible.
    fn frame_submitted(&mut self, _surface: Surface) {}

    fn app_id(&self) -> &str;
    /// The toplevel's title, read at binding and again before every
    /// present, so a handler may retitle the window from its state.
    fn title(&self) -> &str;
    /// An input, with the clipboard to copy to or paste from while it
    /// is handled.
    fn input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> Flow;
    /// Each turn, with monotonic milliseconds since the loop began: read
    /// what arrived elsewhere, run timers.
    fn poll(&mut self, now: u64) -> Flow;
    /// How long the loop may wait before the next poll. The client's own
    /// wait, at most `wayland::IDLE_WAIT` and shorter under an armed
    /// repeat or a pending clipboard transfer, bounds it from above; the
    /// floor is one millisecond.
    fn wait_ms(&self, now: u64) -> u64;
    /// Whether the surface must be painted again before the next present.
    fn needs_redraw(&self) -> bool;
    /// Paints the surface whole into a raster over it; the window presents
    /// it. A paint, not a frame: the window calls it again when the client
    /// had no buffer to present the last one in, so it must be repeatable.
    /// A paint that fails ends the loop with its error: a program that
    /// cannot paint its surface has nothing to show.
    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<()>;
    /// A diagnostic from the window: a refused keymap or press, an extent
    /// the raster refused, a clipboard transfer that failed or was
    /// cancelled.
    fn notice(&mut self, _message: &str) {}
    /// Where the pointer is over the surface while it is entered with no
    /// button held and the key list closed, and `None` once any of that
    /// ends (it leaves, the device or seat goes, the left button is held,
    /// the list opens; a context press does not end it, the handler hearing
    /// `Context`): for what a hover shows, a tooltip, never a drag, which
    /// `Pointer` carries. Worked out as `Hover` is, after each event and
    /// before it, so a release or the list closing tells the pointer's
    /// place again without its moving. Delivered on a change only; a
    /// handler with no use for it leaves it as it is.
    fn motion(&mut self, _at: Option<(i64, i64)>) {}
    /// A middle-button press at a point of the surface, while the left
    /// button is not held and the key list is closed, as `Context` is
    /// the right's; its release is nothing. Not an `Input`, so a handler
    /// that does not take it is unchanged: by default it does nothing.
    fn middle(&mut self, _x: i64, _y: i64) -> Flow {
        Flow::Continue
    }
    /// Takes a request to withdraw the text the handler copied, asked
    /// after every input and after every poll before that turn steps a
    /// send, so a lock or a timer can take a secret back. An edge, not a
    /// state: answer true once per request, as by taking a flag, since
    /// true while locked would withdraw every later copy too. The window
    /// cancels a send in flight, drops the text it kept and destroys its
    /// source, which clears the selection if it still names it. Bytes a
    /// send already wrote are the requester's; a paste is not touched.
    fn take_withdrawal(&mut self) -> bool {
        false
    }
    /// Takes a request to clear the frames the window keeps, asked with
    /// `take_withdrawal` and, like it, an edge answered once per request,
    /// as a lock does. The window zeroes the raster's pixels and every
    /// buffer the compositor has released at once, and a buffer still
    /// attached when it is released; the next frame is painted as usual.
    /// What the compositor copied of a frame is beyond the window.
    fn take_scrub(&mut self) -> bool {
        false
    }
    /// The keys the program binds, as the key list shows them above the
    /// window's own: read each time the list opens, so a program may list
    /// what its current view binds first.
    fn keys(&self) -> Vec<Section> {
        Vec::new()
    }
    /// Takes a request to show the key list, asked after every input: a
    /// program's own help key, or a press on its `keys::BUTTON`, opens
    /// the window's list with it. An edge, answered once per request. A
    /// program sets it from the live pointer or the physical keyboard
    /// only, never from its control socket or a replay.
    fn take_show_keys(&mut self) -> bool {
        false
    }
}

/// The window owns no Wayland objects of its own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Object {}

impl Tag for Object {
    fn retired(self) -> bool {
        match self {}
    }
}

pub struct Window<'h, H: Handler> {
    client: Client<Object>,
    handler: &'h mut H,
    font: Font,
    /// The outline face glyphs are executed through, when the window was
    /// given one; else the bitmap face draws them.
    typeface: Option<Typeface>,
    /// The proportional faces prose glyphs are drawn from, when the window
    /// was given them; else prose draws as cells.
    prose: Option<Faces>,
    /// The theme every frame is painted in, and the file it is kept in
    /// when the window was given one.
    theme: Kept,
    clock: u64,
    surface: Surface,
    /// The configured extent; a refused one is put back to the surface's.
    size: (usize, usize),
    /// The pointer's last position in surface pixels.
    pointer: (i64, i64),
    /// Whether the left button is held: motion is a drag until release.
    held: bool,
    /// The position the handler was last told Control is held over.
    hover: Option<(i64, i64)>,
    /// The position the handler was last told the pointer moves over.
    moved: Option<(i64, i64)>,
    wheel: Wheel,
    dirty: bool,
    input_paused: bool,
    /// The title the toplevel was last given, re-read from the handler
    /// before each present.
    title: String,
    /// Whether the handler was last told it has keyboard focus.
    focused: bool,
    board: Board,
    /// The key list over the frame.
    keys: Overlay,
}

impl<'h, H: Handler> Window<'h, H> {
    pub fn new(handler: &'h mut H, stream: UnixStream, temporary: PathBuf) -> Result<Self> {
        let surface = Surface::new(DEFAULT_WIDTH, DEFAULT_HEIGHT, Scale::default())
            .map_err(|why| why.to_string())?;
        let mut client = Client::new(stream, temporary)?;
        if handler.retry_live_pool_writes() {
            client.retry_live_pool_writes();
        }
        Ok(Self {
            client,
            handler,
            font: crate::font::pinned()?,
            typeface: None,
            prose: None,
            theme: Kept::default(),
            clock: 0,
            surface,
            size: (DEFAULT_WIDTH, DEFAULT_HEIGHT),
            pointer: (0, 0),
            held: false,
            hover: None,
            moved: None,
            wheel: Wheel::default(),
            dirty: true,
            input_paused: false,
            title: String::new(),
            focused: false,
            board: Board::default(),
            keys: Overlay::default(),
        })
    }

    /// Draws the window's text in `typeface`'s outline face, fitted to the
    /// grid at the surface's scale, instead of the bitmap face.
    pub fn with_typeface(mut self, typeface: Typeface) -> Self {
        self.typeface = Some(typeface);
        self
    }

    /// Draws the window's prose glyphs (`raster::TextFamily`) from
    /// `faces`, sized at the surface's scale, instead of as cells.
    pub fn with_prose(mut self, faces: Faces) -> Self {
        self.prose = Some(faces);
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
        self.keys.help()
    }

    pub fn handler(&self) -> &H {
        self.handler
    }
    pub fn handler_mut(&mut self) -> &mut H {
        self.handler
    }
    pub fn surface(&self) -> Surface {
        self.surface
    }

    /// Hands the handler an input, unless the window is closed: a handler
    /// that quit hears nothing more, not even the resize or focus loss
    /// that followed the input it quit on. A clipboard request the
    /// connection refused is the loop's error once the input is handled.
    fn deliver(&mut self, input: Input<'_>) -> Result<()> {
        self.deliver_with(|handler, clipboard| handler.input(input, clipboard))
    }

    /// `deliver`, the handler told by `tell`, and the same edges asked
    /// after it.
    fn deliver_with(
        &mut self,
        tell: impl FnOnce(&mut H, &mut dyn Clipboard) -> Flow,
    ) -> Result<()> {
        if self.client.closed() {
            return Ok(());
        }
        let Window {
            client,
            handler,
            board,
            clock,
            ..
        } = self;
        let mut clipboard = WindowClipboard {
            client,
            board,
            clock: *clock,
        };
        let flow = tell(handler, &mut clipboard);
        if let Some(notice) = self.board.notice.take() {
            self.handler.notice(&notice);
        }
        if let Some(error) = self.board.error.take() {
            return Err(error);
        }
        // A refused withdrawal ends the loop, but not before the frames
        // are cleared.
        let withdrawn = self.withdraw();
        self.scrub()?;
        withdrawn?;
        if flow == Flow::Quit {
            self.client.close();
        }
        // After the close, so a handler that quit opens nothing.
        if self.handler.take_show_keys() {
            self.show_keys()?;
        }
        Ok(())
    }

    /// Hands the handler an input answering a press of the user's, whose
    /// serial a copy it asks for is made at.
    fn deliver_at(&mut self, serial: u32, input: Input<'_>) -> Result<()> {
        self.board.serial = Some(serial);
        let delivered = self.deliver(input);
        self.board.serial = None;
        delivered
    }

    /// Keyboard focus as the handler is told it: a change only, so a
    /// keyboard that was never there is not a loss. A paste in flight
    /// follows the focus the selection did.
    fn focus(&mut self, focused: bool) -> Result<()> {
        if self.focused == focused {
            return Ok(());
        }
        self.focused = focused;
        if !focused && self.board.incoming.take().is_some() {
            self.handler.notice("paste cancelled: focus lost");
        }
        self.deliver(Input::Focus(focused))
    }

    /// Ends a held button without a release.
    fn cancel_pointer(&mut self) -> Result<()> {
        if self.held {
            self.held = false;
            self.deliver(Input::CancelPointer)?;
        }
        Ok(())
    }

    /// Tells the handler where the pointer is with no button held, or
    /// that it no longer is: a change only.
    fn moved(&mut self) {
        let at = (!self.input_paused
            && self.client.entered().is_some()
            && !self.held
            && !self.keys.is_open())
        .then_some(self.pointer);
        if at == self.moved || self.client.closed() {
            return;
        }
        self.moved = at;
        self.handler.motion(at);
    }

    /// Tells the handler where the pointer is while Control is held over
    /// the surface, as the keyboard's synchronized state reports it while
    /// the window has focus, or that it no longer is: a change only.
    fn hover(&mut self) -> Result<()> {
        let at = (!self.input_paused
            && self.client.entered().is_some()
            && self.client.input().held().control)
            .then_some(self.pointer);
        if at == self.hover {
            return Ok(());
        }
        self.hover = at;
        self.deliver(Input::Hover(at))
    }

    /// Lays the surface out for the configured extent, a zero axis keeping
    /// the current one; an extent the raster refuses keeps the last
    /// surface, is reported to the handler and delivers nothing. A
    /// configure that names the extent the surface already has, which
    /// compositors send for activation and tiling changes, tells the
    /// handler nothing.
    fn resize(&mut self, width: i32, height: i32) -> Result<()> {
        if width > 0 {
            self.size.0 = width as usize;
        }
        if height > 0 {
            self.size.1 = height as usize;
        }
        if self.size == (self.surface.width, self.surface.height) {
            return Ok(());
        }
        match Surface::new(self.size.0, self.size.1, Scale::default()) {
            Ok(surface) => self.surface = surface,
            Err(why) => {
                // The surface is as it was, so the handler hears of the
                // refusal and of no new extent.
                self.size = (self.surface.width, self.surface.height);
                self.handler
                    .notice(&format!("window extent refused: {why}"));
                return Ok(());
            }
        }
        self.dirty = true;
        self.keys.lay_out(self.surface);
        self.cancel_pointer()?;
        let surface = self.surface;
        self.deliver(Input::Resize(surface))
    }

    /// Opens the key list from its top with the handler's keys as they
    /// are now, then the window's own. A drag under way ends first, as
    /// the list takes the pointer; a closed window opens nothing.
    fn show_keys(&mut self) -> Result<()> {
        if self.client.closed() {
            return Ok(());
        }
        self.cancel_pointer()?;
        self.keys.open(self.handler.keys(), self.surface);
        self.dirty = true;
        self.moved();
        Ok(())
    }

    /// A chord the open key list takes in the handler's stead.
    fn help_key(&mut self, chord: &str) -> Step {
        let step = self.keys.key(chord, self.surface);
        if step != Step::Kept {
            self.dirty = true;
        }
        step
    }

    fn next_theme(&mut self) {
        self.dirty = true;
        if let Err(why) = self.theme.advance() {
            self.handler.notice(&why);
        }
    }

    fn keyboard(&mut self, event: KeyboardEvent) -> Result<()> {
        match event {
            KeyboardEvent::Key { .. } if self.input_paused => {}
            KeyboardEvent::Key {
                serial,
                key,
                stroke,
            } => {
                // The window's own chord: the next theme, painted at once
                // and kept, the handler never hearing the press.
                if stroke.chord == theme::CHORD {
                    self.next_theme();
                    return Ok(());
                }
                // The key list, open, takes every other press, its reading
                // keys repeating as the handler's would; `keys::CHORD`
                // opens it.
                if self.keys.is_open() {
                    let step = self.help_key(&stroke.chord);
                    if stroke.repeat && step == Step::Moved {
                        self.client.arm(key, self.clock);
                    }
                    return Ok(());
                }
                if stroke.chord == keys::CHORD {
                    return self.show_keys();
                }
                self.deliver_at(
                    serial,
                    Input::Key {
                        chord: &stroke.chord,
                        repeat: false,
                    },
                )?;
                // A key that opened the list repeats nowhere.
                if stroke.repeat && !self.client.closed() && !self.keys.is_open() {
                    self.client.arm(key, self.clock);
                }
            }
            KeyboardEvent::Focus(focused) => self.focus(focused)?,
            KeyboardEvent::Keymap(Err(why)) | KeyboardEvent::Refused(why) => {
                if why.is_empty() {
                    self.handler.notice("keyboard: storage refused");
                } else {
                    self.handler.notice(&format!("keyboard: {why}"));
                }
            }
            // The widget window has no hint layer yet: held roles reach a
            // handler only under a key and a press, and Control as `hover`.
            KeyboardEvent::Keymap(Ok(())) | KeyboardEvent::Ready | KeyboardEvent::Held(_) => {}
        }
        Ok(())
    }

    /// The left button's press, at its serial, with Shift and Control as
    /// the keyboard's synchronized state reports them while the window
    /// has focus (a keyboard the window lacks holds neither), or its
    /// release, at none: a selection is set at a press.
    fn button(&mut self, serial: u32, phase: PointerPhase) -> Result<()> {
        let (x, y) = self.pointer;
        let held = if phase == PointerPhase::Press {
            self.client.input().held()
        } else {
            Default::default()
        };
        let input = Input::Pointer {
            phase,
            x,
            y,
            extend: held.shift,
            follow: held.control,
        };
        if phase == PointerPhase::Press {
            self.deliver_at(serial, input)
        } else {
            self.deliver(input)
        }
    }

    fn pointer(&mut self, event: pointer::Event) -> Result<()> {
        use pointer::Event as P;
        match event {
            // Coordinates arrive in 24.8 fixed point.
            P::Enter { x, y, .. } | P::Motion(x, y) => {
                self.pointer = (i64::from(x).div_euclid(256), i64::from(y).div_euclid(256));
                if self.held {
                    let (x, y) = self.pointer;
                    self.deliver(Input::Pointer {
                        phase: PointerPhase::Move,
                        x,
                        y,
                        extend: false,
                        follow: false,
                    })?;
                }
            }
            _ if self.input_paused => {}
            P::Leave(_) => {
                self.wheel = Wheel::default();
                self.cancel_pointer()?;
            }
            P::Button {
                serial,
                button: LEFT,
                pressed,
            } if self.client.entered().is_some() => {
                // A press closes the key list over the frame and reaches
                // nobody else; nothing is held, so neither does the
                // release after it. A reading key held through it stops
                // repeating, so it reaches no handler once the list is gone.
                if pressed && self.keys.is_open() {
                    if self.keys.press() == Step::Closed {
                        self.client.cancel_repeat();
                        self.dirty = true;
                    }
                    return Ok(());
                }
                if pressed && !self.held {
                    self.held = true;
                    self.button(serial, PointerPhase::Press)?;
                } else if !pressed && self.held {
                    self.held = false;
                    self.button(serial, PointerPhase::Release)?;
                }
            }
            // A right press asks for a context menu, unless a drag is
            // under way or the key list is open, which only the left
            // button closes, as in every window. Its release is nothing.
            P::Button {
                serial,
                button: RIGHT,
                pressed: true,
            } if self.client.entered().is_some() => {
                if !self.held && !self.keys.is_open() {
                    let (x, y) = self.pointer;
                    self.deliver_at(serial, Input::Context { x, y })?;
                }
            }
            // A middle press is the handler's `middle` where the pointer
            // is, under the same conditions; its release is nothing. A
            // handler that does not take it hears nothing of it.
            P::Button {
                serial,
                button: MIDDLE,
                pressed: true,
            } if self.client.entered().is_some() => {
                if !self.held && !self.keys.is_open() {
                    let (x, y) = self.pointer;
                    self.board.serial = Some(serial);
                    let delivered = self.deliver_with(|handler, _| handler.middle(x, y));
                    self.board.serial = None;
                    delivered?;
                }
            }
            P::Axis(..) | P::Source(_) | P::Stop(_) | P::Discrete(..)
                if self.client.entered().is_some() =>
            {
                self.wheel.update(event)?;
            }
            P::Frame => {
                let (rows, columns) = self.wheel.frame();
                if rows != 0 && self.keys.is_open() {
                    self.keys.wheel(rows, self.surface);
                    self.dirty = true;
                } else if (rows != 0 || columns != 0) && !self.keys.is_open() {
                    self.deliver(Input::Wheel { rows, columns })?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The client's clipboard outcomes: the window's half of each.
    fn clipboard(&mut self, event: ClipboardEvent) {
        match event {
            ClipboardEvent::Selection => {
                if self.board.incoming.take().is_some() {
                    self.handler
                        .notice("paste cancelled: the selection changed");
                }
            }
            ClipboardEvent::Send(right) => {
                if self.board.outgoing.is_some() {
                    // A busy send drops exactly its right.
                    drop(right);
                    return;
                }
                // The live source and the text are set together by `copy`
                // and cleared together on cancel, release and withdrawal.
                let Some(text) = self.board.text.as_ref() else {
                    self.handler
                        .notice("clipboard send: no text behind the source");
                    return;
                };
                let Ok(text) = text.try_clone() else {
                    self.handler.notice("clipboard send refused: memory limit");
                    return;
                };
                match Outgoing::begin_text(right, text, self.clock) {
                    Ok(transfer) => self.board.outgoing = Some(transfer),
                    Err(_) => self.handler.notice("clipboard send refused"),
                }
            }
            // A send already begun keeps its own copy of the text.
            ClipboardEvent::Cancelled => self.board.text = None,
            ClipboardEvent::Released => self.release_clipboard(),
        }
    }

    /// Takes back what the handler copied when it asks: the send in
    /// flight, the text kept for later sends, and the live source. A
    /// closed window is not asked; its source goes with its connection.
    /// A connection that refuses the destroy ends the loop.
    fn withdraw(&mut self) -> Result<()> {
        if self.client.closed() || !self.handler.take_withdrawal() {
            return Ok(());
        }
        if let Some(transfer) = self.board.outgoing.take() {
            if transfer.cancel().is_err() {
                self.handler.notice("clipboard send cancellation failed");
            }
        }
        self.board.text = None;
        self.client.withdraw_selection().map(drop)
    }

    /// Clears the frames kept when the handler asks. A closed window is
    /// not asked.
    fn scrub(&mut self) -> Result<()> {
        if self.client.closed() || !self.handler.take_scrub() {
            return Ok(());
        }
        self.client.scrub_frames()
    }

    /// The data device went with its seat or its manager: the transfers
    /// end and the text behind the source is dropped.
    fn release_clipboard(&mut self) {
        if self.board.incoming.take().is_some() {
            self.handler
                .notice("paste cancelled: the clipboard went away");
        }
        if let Some(transfer) = self.board.outgoing.take() {
            if transfer.cancel().is_err() {
                self.handler
                    .notice("clipboard send cancelled: destination restore failed");
            }
        }
        self.board.text = None;
    }

    /// Steps the pending transfers at the turn's clock: a paste that is
    /// whole reaches the handler, a send that is done is over, and a
    /// failure of either is a notice. Only an idle turn, its queue
    /// drained, admits a paste, so a focus loss, a selection change or
    /// a close still queued is seen first; an expired transfer ends
    /// whatever the turn.
    fn transfers(&mut self, now: u64, idle: bool) -> Result<()> {
        let due = |expired: bool| idle || expired;
        if self
            .board
            .incoming
            .as_ref()
            .is_some_and(|(incoming, _)| due(incoming.expired(now)))
        {
            if let Some((mut incoming, image)) = self.board.incoming.take() {
                match incoming.step(now) {
                    Ok(false) => self.board.incoming = Some((incoming, image)),
                    Ok(true) => match image {
                        Some(mime) => match incoming.finish_bytes() {
                            Ok(bytes) if self.focused => self.deliver(Input::PasteImage {
                                mime: &mime,
                                bytes: &bytes,
                            })?,
                            Ok(_) => self.handler.notice("paste cancelled: focus lost"),
                            Err(e) => self.handler.notice(&format!("paste failed: {e}")),
                        },
                        None => match incoming.finish() {
                            Ok(text) if self.focused => self.deliver(Input::Paste(&text))?,
                            Ok(_) => self.handler.notice("paste cancelled: focus lost"),
                            Err(e) => self.handler.notice(&format!("paste failed: {e}")),
                        },
                    },
                    Err(e) => self.handler.notice(&format!("paste failed: {e}")),
                }
            }
        }
        if self
            .board
            .outgoing
            .as_ref()
            .is_some_and(|outgoing| due(outgoing.expired(now)))
        {
            if let Some(mut outgoing) = self.board.outgoing.take() {
                match outgoing.step(now) {
                    Ok(false) => self.board.outgoing = Some(outgoing),
                    Ok(true) => {}
                    Err(_) => self.handler.notice("clipboard send failed"),
                }
            }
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
                self.title = self.handler.title().to_string();
                self.client.set_title(&self.title)?;
                self.client.set_app_id(self.handler.app_id())?;
                self.client.commit()?;
                // The surface the window was laid out for, so the handler
                // has seen an extent before it is first asked to paint,
                // even when the compositor's configure names none.
                let surface = self.surface;
                self.deliver(Input::Resize(surface))?;
            }
            Handled::Configure { size, serial } => {
                if let Some((width, height)) = size {
                    self.resize(width, height)?;
                }
                self.client.acknowledge(serial)?;
            }
            // A paste in flight is dropped with the request, as the
            // editor drops its own: a handler that keeps the window
            // asks again.
            Handled::CloseRequested => {
                if self.board.incoming.take().is_some() {
                    self.handler.notice("paste cancelled: close requested");
                }
                self.deliver(Input::Close)?;
            }
            Handled::Keyboard(event) => self.keyboard(event)?,
            Handled::Pointer(event) => self.pointer(event)?,
            Handled::Clipboard(event) => self.clipboard(event),
            // The widget window never asks for the primary selection.
            Handled::Primary(_) => {}
            Handled::Capabilities { keyboard, pointer } => {
                if !pointer {
                    self.wheel = Wheel::default();
                    self.cancel_pointer()?;
                }
                if !keyboard {
                    self.focus(false)?;
                }
            }
            // The client released the data device with the seat.
            Handled::SeatRemoved => {
                self.wheel = Wheel::default();
                self.cancel_pointer()?;
                self.release_clipboard();
                self.focus(false)?;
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
            // Input already in the socket can precede the recovered frame.
            // The compositor orders its callback among those input events.
            Handled::FrameDone => self.input_paused = false,
            Handled::Done | Handled::GlobalRemoved { .. } => {}
        }
        // Whatever moved the pointer, Control, focus or the devices: the
        // motion first, then the hover.
        self.moved();
        self.hover()
    }

    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        self.clock = now;
        // Polled first, so a lock its timers decide withdraws a copy
        // before this turn steps a send of it.
        if !self.client.closed() {
            let flow = self.handler.poll(now);
            let withdrawn = self.withdraw();
            self.scrub()?;
            withdrawn?;
            if flow == Flow::Quit {
                self.client.close();
            }
            if self.handler.take_show_keys() {
                self.show_keys()?;
            }
        }
        self.transfers(now, idle)?;
        if idle && !self.client.closed() {
            if let Some(stroke) = self.client.repeat(now)? {
                if self.keys.is_open() {
                    // A repeat that stops moving the list stops; the next
                    // press arms another.
                    if self.help_key(&stroke.chord) != Step::Moved {
                        self.client.cancel_repeat();
                    }
                } else {
                    self.deliver(Input::Key {
                        chord: &stroke.chord,
                        repeat: true,
                    })?;
                }
            }
        }
        let mut wait = self.client.wait_ms(now).min(self.handler.wait_ms(now));
        if self.board.incoming.is_some() || self.board.outgoing.is_some() {
            wait = wait.min(TRANSFER_WAIT);
        }
        self.client
            .connection()
            .set_wait(Duration::from_millis(wait.max(1)));
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        if self.handler.needs_redraw() {
            self.dirty = true;
        }
        if !self.dirty || !self.client.can_present() {
            return Ok(());
        }
        // The title goes out before the frame's commit; a retitle made
        // while painting rides the next frame.
        if self.handler.title() != self.title {
            self.title = self.handler.title().to_string();
            self.client.set_title(&self.title)?;
        }
        // The handler paints only into a buffer: a frame refused for
        // want of one asks for no paint and leaves the window dirty.
        let surface = self.surface;
        let Window {
            client,
            handler,
            font,
            typeface,
            prose,
            theme,
            keys,
            ..
        } = self;
        let presented = client.present(surface.width, surface.height, &mut |pixels| {
            let mut raster = Raster::new(pixels, font, surface, surface.width * 4)
                .map_err(|why| why.to_string())?
                .with_typeface(typeface.as_mut())
                .with_prose(prose.as_mut())
                .with_theme(theme.theme());
            handler.paint(&mut raster, surface)?;
            keys.emit(surface, surface.bounds(), &mut |draw| raster.draw(draw));
            Ok(())
        })?;
        if presented {
            self.dirty = false;
            if !self.keys.is_open() {
                self.handler.frame_submitted(surface);
            }
        } else if !self.input_paused && self.client.frame_deferred() {
            self.input_paused = true;
            // A paint can advance a handler's hit targets before the file
            // write fails. Discard gestures aimed at the old frame.
            self.client.cancel_repeat();
            self.wheel = Wheel::default();
            self.cancel_pointer()?;
            if self.board.incoming.take().is_some() {
                self.handler.notice("paste cancelled: frame storage full");
            }
            self.moved();
            self.hover()?;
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
