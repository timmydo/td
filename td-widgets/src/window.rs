//! Window handler and events independent of the display connection.

pub use crate::clipboard::{Clipboard, NoClipboard, Refusal};
pub use crate::driven::PointerPhase;
use crate::keys::Section;
use crate::raster::{Raster, Surface};
use td_std::{string::String, vec::Vec};

/// The extent a toplevel is laid out for until the compositor's first
/// configure names one.
pub const DEFAULT_WIDTH: usize = 800;
pub const DEFAULT_HEIGHT: usize = 600;

/// What a handler answers: keep going, or close the window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Flow {
    Continue,
    Quit,
}

/// Whether the client drained the event queue this turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Turn {
    Idle,
    Busy,
}

/// Work to attempt in order while the window remains open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    Poll,
    Paste,
    Send,
    Repeat,
    Wait,
}

/// Handler and endpoint operations for the end of a window turn.
pub trait TurnTarget {
    fn closed(&self) -> bool;
    fn poll(&mut self, now: u64) -> Result<(), String>;
    fn receive_paste(&mut self, now: u64, turn: Turn) -> Result<(), String>;
    fn send_copy(&mut self, now: u64, turn: Turn);
    fn repeat_key(&mut self, now: u64) -> Result<(), String>;
    fn schedule_wait(&mut self, now: u64);
}

impl Turn {
    /// Any callback may close the window. Check before each step so
    /// withdrawal or quit takes effect before the next transfer.
    pub fn finish(self, target: &mut impl TurnTarget, now: u64) -> Result<(), String> {
        for step in self.steps() {
            if target.closed() {
                break;
            }
            match step {
                Step::Poll => target.poll(now)?,
                Step::Paste => target.receive_paste(now, self)?,
                Step::Send => target.send_copy(now, self),
                Step::Repeat => target.repeat_key(now)?,
                Step::Wait => target.schedule_wait(now),
            }
        }
        Ok(())
    }

    /// Process queued focus, selection and close events before delivery,
    /// but never extend a deadline because the queue stays busy.
    pub fn transfer_due(self, expired: bool) -> bool {
        self == Self::Idle || expired
    }

    /// Poll before sending so a timer can withdraw a copy. Both kinds
    /// of turn visit transfers to enforce their deadlines.
    pub fn steps(self) -> impl Iterator<Item = Step> {
        [Step::Poll, Step::Paste, Step::Send]
            .into_iter()
            .chain((self == Self::Idle).then_some(Step::Repeat))
            .chain(core::iter::once(Step::Wait))
    }

    /// Transfer endpoints are outside the connection's poll set.
    pub fn wait_ms(client: u64, handler: u64, transferring: bool) -> u64 {
        let wait = client.min(handler);
        if transferring {
            wait.clamp(1, 10)
        } else {
            wait.max(1)
        }
    }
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

/// Optional, bounded description of one buffer in the public desktop.
pub struct FrameText {
    bytes: [u8; 4096],
    len: usize,
    scratch: td_draw::readback::TextScratch,
}

impl Default for FrameText {
    fn default() -> Self {
        Self {
            bytes: [0; 4096],
            len: 0,
            scratch: Default::default(),
        }
    }
}

struct Visible<'a>(&'a dyn td_draw::Composition);

impl td_draw::Composition for Visible<'_> {
    fn surface(&self) -> Surface {
        self.0.surface()
    }
    fn emit(&self, damage: td_draw::Rect, sink: &mut dyn FnMut(td_draw::Draw)) {
        self.0.emit(damage, &mut |draw| {
            if let td_draw::Primitive::Glyph { style, scalar, .. } = &draw.primitive {
                if (style.ink & 0xffffff) == (style.background & 0xffffff)
                    || !crate::reportable::reportable(*scalar)
                {
                    return;
                }
            }
            sink(draw);
        });
    }
}

impl FrameText {
    pub fn search_result(&mut self, text: &str, limit: usize) {
        use core::fmt::Write;
        if limit == 0 || text.is_empty() {
            return;
        }
        let before = self.as_str().len();
        for c in text
            .get(..text.floor_char_boundary(text.len().min(limit - 1)))
            .unwrap_or_default()
            .chars()
        {
            if (c == '\n' || crate::reportable::reportable(c)) && self.write_char(c).is_err() {
                break;
            }
        }
        if self.as_str().len() > before && !self.as_str().ends_with('\n') {
            let _ = self.write_char('\n');
        }
    }
    pub fn excerpt(&mut self, query: &str, text: &str) -> bool {
        if query.is_empty() {
            return false;
        }
        let Some(at) = text
            .as_bytes()
            .windows(query.len())
            .position(|b| b.eq_ignore_ascii_case(query.as_bytes()))
        else {
            return false;
        };
        let begin = text.ceil_char_boundary(at.saturating_sub(96));
        let end = text.floor_char_boundary((at + query.len() + 128).min(text.len()));
        self.search_result(text.get(begin..end).unwrap_or_default(), 512);
        true
    }
    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..self.len)
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }

    /// Only name a row actually within the list's viewport.
    pub fn selection(&mut self, first: usize, selected: usize, total: usize, rows: usize) {
        use core::fmt::Write;
        if (first..total.min(first.saturating_add(rows))).contains(&selected) {
            let _ = writeln!(self, "Selected list row {} from top", selected - first + 1);
        }
    }

    /// Read back the same clipped composition as the raster.
    pub fn composition(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        frame: &dyn td_draw::Composition,
    ) {
        use core::fmt::Write;
        let mut scratch = core::mem::take(&mut self.scratch);
        if let Ok(text) = scratch.read(admission, &Visible(frame)) {
            for ch in text.chars() {
                if self.write_char(ch).is_err() {
                    break;
                }
            }
        }
        self.scratch = scratch;
    }
}

impl core::fmt::Write for FrameText {
    fn write_str(&mut self, value: &str) -> core::fmt::Result {
        let end = value.floor_char_boundary(self.bytes.len() - self.len);
        let part = value.get(..end).ok_or(core::fmt::Error)?;
        if part.contains('\0') {
            return Err(core::fmt::Error);
        }
        self.bytes
            .get_mut(self.len..self.len + end)
            .ok_or(core::fmt::Error)?
            .copy_from_slice(part.as_bytes());
        self.len += end;
        if end < value.len() {
            return Err(core::fmt::Error);
        }
        Ok(())
    }
}

/// Only these identifiers may be advertised to the desktop agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeAction {
    Next,
    Previous,
    Open,
    Back,
    OpenLink,
    Search,
    Compose,
    Reply,
    Recipient,
    Subject,
    FirstLine,
    Insert,
    Newline,
    Save,
    Send,
}

impl NativeAction {
    pub fn named(name: &str) -> Option<Self> {
        use NativeAction::*;
        const ALL: &[NativeAction] = &[
            Next, Previous, Open, Back, OpenLink, Search, Compose, Reply, Insert, Newline, Save,
            Send, Recipient, Subject, FirstLine,
        ];
        ALL.iter().copied().find(|a| a.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Previous => "previous",
            Self::Open => "open",
            Self::Back => "back",
            Self::OpenLink => "open_link",
            Self::Search => "search",
            Self::Compose => "compose",
            Self::Reply => "reply",
            Self::Recipient => "recipient",
            Self::Subject => "subject",
            Self::FirstLine => "body",
            Self::Insert => "insert",
            Self::Newline => "newline",
            Self::Save => "save",
            Self::Send => "send",
        }
    }

    pub fn accepts(self, text: &str) -> bool {
        if !text.bytes().all(|b| (32..=126).contains(&b)) {
            return false;
        }
        match self {
            Self::Search => !text.trim().is_empty() && text.len() <= 128,
            Self::Recipient | Self::Subject | Self::FirstLine => {
                !text.trim().is_empty() && text.len() <= 240
            }
            Self::Insert => (1..=240).contains(&text.len()),
            _ => text.is_empty(),
        }
    }
}

/// The program behind a widget window. It names the toplevel, reads the
/// window's inputs, is polled each turn, and paints the surface when it
/// says it must.
pub trait Handler {
    /// The window changed palette, including an unsaved choice.
    fn theme_changed(&mut self, _theme: &'static crate::theme::Theme) {}
    fn desktop_actions(&self) -> &'static [NativeAction] {
        &[]
    }
    fn desktop_action(&mut self, _action: NativeAction, _text: &str) -> &'static str {
        "Action unavailable."
    }
    fn desktop_search(&mut self, _query: &str, _out: &mut FrameText) {}
    fn describes_frame(&self) -> bool {
        false
    }
    fn paint_described(
        &mut self,
        raster: &mut Raster<'_, '_>,
        surface: Surface,
        _text: Option<&mut FrameText>,
    ) -> Result<(), String> {
        self.paint(raster, surface)
    }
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

    /// A translated keyboard press or its repeat, with the original
    /// Wayland key number. Only the press has a clipboard serial.
    fn physical_key(
        &mut self,
        _evdev: u32,
        chord: &str,
        repeat: bool,
        _held: td_keyboard::keyboard::Held,
        board: &mut dyn Clipboard,
    ) -> Flow {
        self.input(Input::Key { chord, repeat }, board)
    }

    /// One matching release for a delivered press. No activation serial.
    fn key_released(&mut self, _evdev: u32, _held: td_keyboard::keyboard::Held) {}

    /// Forget outstanding physical presses without synthesizing releases.
    fn cancel_keys(&mut self) {}

    /// A wheel frame delivered while Control is held. Scroll as usual
    /// unless the handler has a separate gesture for it.
    fn control_wheel(
        &mut self,
        rows: isize,
        columns: isize,
        clipboard: &mut dyn Clipboard,
    ) -> Flow {
        self.input(Input::Wheel { rows, columns }, clipboard)
    }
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
    /// A blink alone changes no target, selection or document.
    fn caret_redraw(&self) -> bool {
        false
    }
    /// Paints the surface whole into a raster over it; the window presents
    /// it. A paint, not a frame: the window calls it again when the client
    /// had no buffer to present the last one in, so it must be repeatable.
    /// A paint that fails ends the loop with its error: a program that
    /// cannot paint its surface has nothing to show.
    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String>;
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

/// Window operations a handler can request after input or polling.
pub trait Control {
    fn closed(&self) -> bool;
    fn withdraw(&mut self) -> Result<(), String>;
    fn scrub(&mut self) -> Result<(), String>;
    fn close(&mut self);
}

/// Finish cleanup even on a failed request, then decide whether the
/// caller should open help. A failed connection takes no more writes.
pub fn finish_callback<I, O, E>(
    control: &mut impl Control,
    handler: &mut impl Handler,
    transfers: &mut crate::clipboard::Transfers<I, O>,
    cancel: impl FnOnce(O) -> Result<(), E>,
    flow: Flow,
    result: Result<(), String>,
) -> Result<bool, String> {
    if control.closed() {
        return result.map(|()| false);
    }
    let withdraw = handler.take_withdrawal();
    if flow == Flow::Quit {
        transfers.paste.cancel();
    }
    if withdraw || flow == Flow::Quit {
        transfers.withdraw(cancel, |why| handler.notice(why));
    }
    let result = if withdraw {
        result.and_then(|()| control.withdraw())
    } else {
        result
    };
    if handler.take_scrub() {
        control.scrub()?;
    }
    result?;
    if flow == Flow::Quit {
        control.close();
    }
    Ok(handler.take_show_keys() && !control.closed())
}

/// Window fonts and the composition order shared by presented frames.
pub struct Painter {
    font: crate::font::Font,
    pub typeface: Option<crate::typeface::Typeface>,
    pub prose: Option<crate::prose::Faces>,
}

impl Painter {
    pub fn new_in(admission: &dyn td_alloc::Reservations) -> Result<Self, String> {
        Ok(Self {
            font: crate::font::pinned_in(admission)?,
            typeface: None,
            prose: None,
        })
    }

    /// The caller supplies a tight XRGB buffer for the accepted surface.
    /// Draw the key list only after the content succeeded.
    pub fn paint_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        (pixels, table): (&mut [u8], Option<&mut [u8]>),
        frame: &Frame,
        theme: &'static crate::theme::Theme,
        keys: &mut crate::keys::Overlay,
        paint: impl FnOnce(&mut Raster<'_, '_>, Surface) -> Result<(), String>,
    ) -> Result<(), String> {
        let surface = frame.surface();
        let mut raster = Raster::new(pixels, &self.font, surface, surface.width * 4)
            .map_err(|why| {
                td_alloc::format_in(admission, format_args!("{why}")).unwrap_or_default()
            })?
            .with_typeface(self.typeface.as_mut())
            .with_prose(self.prose.as_mut())
            .with_theme(theme);
        if let Some(table) = table {
            raster.defer_text(table);
        }
        paint(&mut raster, surface)?;
        keys.emit(surface, surface.bounds(), &mut |draw| raster.draw(draw));
        Ok(())
    }
}

/// The last title accepted by the transport. An empty first title still
/// needs a request. Failed sends leave the last accepted spelling intact.
#[derive(Default)]
pub struct Title {
    last: String,
    sent: bool,
}

impl Title {
    pub fn send_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        title: &str,
        send: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.sent && self.last == title {
            return Ok(());
        }
        if title.len() > crate::wire::MAX_MESSAGE {
            return Err(
                td_alloc::string_in(admission, "Wayland event is too large").unwrap_or_default()
            );
        }
        let growth = title.len().saturating_sub(self.last.len());
        td_alloc::reserve_string_in(admission, &mut self.last, growth)
            .map_err(|_| String::new())?;
        send(title)?;
        self.last.clear();
        td_alloc::push_str_in(admission, &mut self.last, title).map_err(|_| String::new())?;
        self.sent = true;
        Ok(())
    }
}

pub type PaintFrame<'a> =
    dyn FnMut(&mut [u8], Option<&mut FrameText>, Option<&mut [u8]>) -> Result<(), String> + 'a;

/// The host lends a frame buffer only when it can attempt submission.
pub trait Presenter {
    fn ready(&self) -> bool;
    fn title(&mut self, title: &str) -> Result<(), String>;
    fn app_id(&mut self, id: &str) -> Result<(), String>;
    fn commit(&mut self) -> Result<(), String>;
    fn submit(
        &mut self,
        surface: Surface,
        describe: bool,
        paint: &mut PaintFrame<'_>,
    ) -> Result<Submission, String>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Submission {
    Presented,
    NoBuffer,
    Deferred,
}

/// An input's authority travels with it. Only a physical press can
/// supply a serial or arm another repeat after handler delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action<'a> {
    Deliver {
        serial: Option<u32>,
        input: Input<'a>,
        arm: Option<u32>,
    },
    Middle(i64, i64),
    Theme,
    OpenKeys,
    Arm(u32),
    CancelRepeat,
    Ignore,
}

/// Geometry, title, content and key list must advance together.
pub struct View {
    desktop_revision: u64,
    pub frame: Frame,
    pub painter: Painter,
    keys: crate::keys::Overlay,
    pub pointer: Pointer,
    title: Title,
    focused: bool,
}

impl View {
    pub fn new_in(admission: &dyn td_alloc::Reservations) -> Result<Self, String> {
        let frame = Frame::new().map_err(|why| {
            td_alloc::format_in(admission, format_args!("{why}")).unwrap_or_default()
        })?;
        Ok(Self {
            frame,
            desktop_revision: 0,
            painter: Painter::new_in(admission)?,
            keys: Default::default(),
            pointer: Pointer::default(),
            title: Title::default(),
            focused: false,
        })
    }

    pub fn help(&self) -> crate::keys::Help {
        self.keys.help()
    }

    /// Focus as reported to the handler, distinct from a keyboard's
    /// current modifier snapshot.
    pub fn focused(&self) -> bool {
        self.focused
    }

    pub fn focus(&mut self, focused: bool) -> Action<'static> {
        if self.focused == focused {
            return Action::Ignore;
        }
        self.focused = focused;
        Action::Deliver {
            serial: None,
            input: Input::Focus(focused),
            arm: None,
        }
    }

    pub fn keyboard_in<'a>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        event: &'a crate::client::KeyboardEvent,
        notice: impl FnOnce(&str),
    ) -> Action<'a> {
        use crate::client::KeyboardEvent;
        match event {
            KeyboardEvent::Key {
                serial,
                key,
                stroke,
            } => self.key(*serial, *key, stroke),
            KeyboardEvent::Focus(focused) => self.focus(*focused),
            KeyboardEvent::Keymap(Err(why)) | KeyboardEvent::Refused(why) => {
                let message = if why.is_empty() {
                    None
                } else {
                    td_alloc::format_in(admission, format_args!("keyboard: {why}")).ok()
                };
                notice(message.as_deref().unwrap_or("keyboard: storage refused"));
                Action::Ignore
            }
            KeyboardEvent::Keymap(Ok(())) | KeyboardEvent::Ready | KeyboardEvent::Held(_) => {
                Action::Ignore
            }
        }
    }

    pub fn pointer_context(
        &self,
        entered: bool,
        modifiers: td_keyboard::keyboard::Held,
    ) -> PointerContext {
        PointerContext {
            entered,
            paused: self.frame.paused(),
            keys_open: self.keys.is_open(),
            modifiers,
        }
    }

    pub fn pointer_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        event: crate::pointer::Event,
        entered: bool,
        modifiers: td_keyboard::keyboard::Held,
    ) -> Result<Action<'static>, String> {
        let context = self.pointer_context(entered, modifiers);
        let action = self
            .pointer
            .update(event, context)
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        Ok(match action {
            Some(PointerAction::Deliver(input)) => Action::Deliver {
                serial: None,
                input,
                arm: None,
            },
            Some(PointerAction::Press(serial, input)) => Action::Deliver {
                serial: Some(serial),
                input,
                arm: None,
            },
            Some(PointerAction::Middle(x, y)) => Action::Middle(x, y),
            Some(PointerAction::CloseKeys) if self.keys.press() == crate::keys::Step::Closed => {
                self.frame.invalidate();
                Action::CancelRepeat
            }
            Some(PointerAction::ScrollKeys(rows)) => {
                self.keys.wheel(rows, self.frame.surface());
                self.frame.invalidate();
                Action::Ignore
            }
            _ => Action::Ignore,
        })
    }

    pub fn key<'a>(
        &mut self,
        serial: u32,
        key: u32,
        stroke: &'a td_keyboard::keyboard::Stroke,
    ) -> Action<'a> {
        match self
            .frame
            .press(&mut self.keys, &stroke.chord, stroke.repeat)
        {
            Press::Theme => Action::Theme,
            Press::OpenKeys => Action::OpenKeys,
            Press::Arm => Action::Arm(key),
            Press::Ignore => Action::Ignore,
            Press::Deliver => Action::Deliver {
                serial: Some(serial),
                input: Input::Key {
                    chord: &stroke.chord,
                    repeat: false,
                },
                arm: stroke.repeat.then_some(key),
            },
        }
    }

    pub fn repeat_key<'a>(&mut self, chord: &'a str) -> Action<'a> {
        match self.frame.route_repeat(&mut self.keys, chord) {
            Repeat::Consumed => Action::Ignore,
            Repeat::Cancel => Action::CancelRepeat,
            Repeat::Deliver => Action::Deliver {
                serial: None,
                input: Input::Key {
                    chord,
                    repeat: true,
                },
                arm: None,
            },
        }
    }

    /// A handler may have opened help or quit while handling the press.
    pub fn arm_after_input(&self, closed: bool, key: Option<u32>) -> Option<u32> {
        key.filter(|_| !closed && !self.keys.is_open())
    }

    /// Publish the initial surface and report its extent even when the
    /// first configure has no size of its own.
    pub fn bind_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        presenter: &mut impl Presenter,
        handler: &impl Handler,
    ) -> Result<Input<'static>, String> {
        self.title_in(admission, presenter, handler.title())?;
        presenter.app_id(handler.app_id())?;
        presenter.commit()?;
        Ok(Input::Resize(self.frame.surface()))
    }

    pub fn open_keys_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        sections: Vec<Section>,
    ) -> Result<(), td_alloc::Error> {
        self.keys
            .open_in(admission, sections, self.frame.surface())?;
        self.frame.invalidate();
        Ok(())
    }

    /// Keep the old geometry and scroll position together on refusal.
    pub fn configure_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        size: Option<(i32, i32)>,
        notice: impl FnOnce(&str),
    ) -> Option<Surface> {
        let (width, height) = size?;
        let mut proposed = Frame { ..self.frame };
        let surface = match proposed.configure(width, height) {
            Ok(surface) => surface?,
            Err(why) => {
                let mut scratch = [0; 64];
                notice(
                    td_alloc::format_into(
                        &mut scratch,
                        format_args!("window extent refused: {why}"),
                    )
                    .unwrap_or("window extent refused"),
                );
                return None;
            }
        };
        if self.keys.lay_out_in(admission, surface).is_err() {
            notice("window extent refused: key list storage");
            return None;
        }
        self.frame = proposed;
        Some(surface)
    }

    fn title_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        presenter: &mut impl Presenter,
        title: &str,
    ) -> Result<(), String> {
        self.title.send_in(admission, title, |s| presenter.title(s))
    }

    pub fn desktop_action(
        &mut self,
        handler: &mut impl Handler,
        request: &str,
        out: &mut FrameText,
    ) {
        use core::fmt::Write;
        let parsed = request.split_once(' ').and_then(|(rev, rest)| {
            let (name, text) = rest.split_once(' ').unwrap_or((rest, ""));
            let action = handler
                .desktop_actions()
                .iter()
                .copied()
                .find(|a| a.name() == name)?;
            (rev.parse::<u64>().ok()? == self.desktop_revision
                && self.desktop_revision != 0
                && action.accepts(text))
            .then_some((action, text))
        });
        let result = match parsed {
            Some((action, text))
                if !self.frame.paused()
                    && !self.frame.needs_redraw()
                    && !handler.needs_redraw()
                    && !self.keys.is_open()
                    && handler.describes_frame() =>
            {
                self.frame.invalidate();
                handler.desktop_action(action, text)
            }
            _ => "Action unavailable or view changed. Read the window again.",
        };
        let _ = writeln!(out, "{result}");
    }

    /// Return true on entering the storage pause, so the caller cancels
    /// gestures once. A retitle during paint rides the next attempt.
    pub fn draw_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        presenter: &mut impl Presenter,
        handler: &mut impl Handler,
        theme: &'static crate::theme::Theme,
    ) -> Result<bool, String> {
        if handler.needs_redraw() {
            self.frame.invalidate();
        }
        let blink = !self.frame.needs_redraw() && handler.caret_redraw();
        if !(self.frame.needs_redraw() || blink) || !presenter.ready() {
            return Ok(false);
        }
        self.title_in(admission, presenter, handler.title())?;
        let describe = !self.keys.is_open() && handler.describes_frame();
        let revision = if blink {
            self.desktop_revision
        } else {
            self.desktop_revision.wrapping_add(1).max(1)
        };
        let result = presenter.submit(
            self.frame.surface(),
            describe,
            &mut |pixels, mut text, table| {
                if let Some(out) = text.as_deref_mut().filter(|_| describe) {
                    use core::fmt::Write;
                    let actions = handler.desktop_actions();
                    if !actions.is_empty() {
                        let _ = write!(out, "Actions {revision}");
                        for action in actions {
                            let _ = write!(out, " {}", action.name());
                        }
                        let _ = writeln!(out);
                    }
                }
                self.painter.paint_in(
                    admission,
                    (pixels, table),
                    &self.frame,
                    theme,
                    &mut self.keys,
                    |raster, extent| handler.paint_described(raster, extent, text),
                )
            },
        )?;
        match result {
            Submission::Presented => {
                self.desktop_revision = revision;
                if let Some(surface) = self.frame.submitted(self.keys.is_open()) {
                    handler.frame_submitted(surface);
                }
            }
            Submission::Deferred => return Ok(self.frame.deferred()),
            Submission::NoBuffer => {}
        }
        Ok(false)
    }
}

/// Display-independent geometry and presentation state. Input remains
/// paused until the compositor acknowledges a recovered frame.
pub struct Frame {
    surface: Surface,
    dirty: bool,
    paused: bool,
}

impl Frame {
    pub fn new() -> Result<Self, crate::raster::Error> {
        Ok(Self {
            surface: Surface::new(DEFAULT_WIDTH, DEFAULT_HEIGHT, Default::default())?,
            dirty: true,
            paused: false,
        })
    }

    pub fn surface(&self) -> Surface {
        self.surface
    }

    /// A nonpositive axis keeps its current size. Validate both axes
    /// together before publishing any change.
    pub fn configure(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<Option<Surface>, crate::raster::Error> {
        let axis = |requested: i32, current| {
            if requested > 0 {
                requested as usize
            } else {
                current
            }
        };
        let surface = Surface::new(
            axis(width, self.surface.width),
            axis(height, self.surface.height),
            self.surface.scale,
        )?;
        if surface == self.surface {
            return Ok(None);
        }
        self.surface = surface;
        self.invalidate();
        Ok(Some(surface))
    }

    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    pub fn needs_redraw(&self) -> bool {
        self.dirty
    }

    /// Successful submission clears dirtiness. Only an unobscured
    /// submission is evidence the handler's content was presented.
    pub fn submitted(&mut self, keys_open: bool) -> Option<Surface> {
        self.dirty = false;
        (!keys_open).then_some(self.surface)
    }

    /// Signal gesture cancellation only on the first deferred paint.
    pub fn deferred(&mut self) -> bool {
        self.dirty = true;
        !core::mem::replace(&mut self.paused, true)
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn frame_done(&mut self) {
        self.paused = false;
    }
}

/// A physical press can arm repeat and authorize a handler copy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Press {
    Theme,
    OpenKeys,
    Arm,
    Deliver,
    Ignore,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Repeat {
    Consumed,
    Cancel,
    Deliver,
}

impl Frame {
    fn help_key(&mut self, keys: &mut crate::keys::Overlay, chord: &str) -> crate::keys::Step {
        let step = keys.key(chord, self.surface);
        if step != crate::keys::Step::Kept {
            self.invalidate();
        }
        step
    }

    pub fn press(
        &mut self,
        keys: &mut crate::keys::Overlay,
        chord: &str,
        repeatable: bool,
    ) -> Press {
        if self.paused {
            return Press::Ignore;
        }
        if chord == crate::theme::CHORD {
            self.invalidate();
            return Press::Theme;
        }
        if keys.is_open() {
            return if self.help_key(keys, chord) == crate::keys::Step::Moved && repeatable {
                Press::Arm
            } else {
                Press::Ignore
            };
        }
        if chord == crate::keys::CHORD {
            Press::OpenKeys
        } else {
            Press::Deliver
        }
    }

    /// A timer tick has no press authority. Stop at the list boundary.
    pub fn route_repeat(&mut self, keys: &mut crate::keys::Overlay, chord: &str) -> Repeat {
        if self.paused {
            return Repeat::Cancel;
        }
        if !keys.is_open() {
            return Repeat::Deliver;
        }
        if self.help_key(keys, chord) == crate::keys::Step::Moved {
            Repeat::Consumed
        } else {
            Repeat::Cancel
        }
    }
}

/// Window state at one pointer event.
#[derive(Clone, Copy, Debug, Default)]
pub struct PointerContext {
    pub entered: bool,
    pub paused: bool,
    pub keys_open: bool,
    pub modifiers: td_keyboard::keyboard::Held,
}

/// A serial accompanies only a press that can authorize a copy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerAction {
    Deliver(Input<'static>),
    Press(u32, Input<'static>),
    Middle(i64, i64),
    CloseKeys,
    ScrollKeys(isize),
}

#[derive(Debug, Default)]
pub struct Pointer {
    at: (i64, i64),
    held: bool,
    wheel: crate::pointer::Wheel,
    last_motion: Option<(i64, i64)>,
    last_hover: Option<(i64, i64)>,
}

impl Pointer {
    /// End a drag on a resize or when the key list opens.
    pub fn cancel(&mut self) -> bool {
        core::mem::take(&mut self.held)
    }

    /// Forget the wheel frame too when the device, seat or frame goes away.
    pub fn reset(&mut self) -> bool {
        self.wheel = crate::pointer::Wheel::default();
        self.cancel()
    }

    pub fn motion(&self, context: PointerContext) -> Option<(i64, i64)> {
        (context.entered && !context.paused && !self.held && !context.keys_open).then_some(self.at)
    }

    pub fn hover(&self, context: PointerContext) -> Option<(i64, i64)> {
        (context.entered && !context.paused && context.modifiers.control).then_some(self.at)
    }

    /// A change carries the new position, including None when motion
    /// ends. Resetting a gesture must not erase the previous report.
    pub fn motion_change(&mut self, context: PointerContext) -> Option<Option<(i64, i64)>> {
        let at = self.motion(context);
        (core::mem::replace(&mut self.last_motion, at) != at).then_some(at)
    }

    /// Control hover is independent of button-free motion.
    pub fn hover_change(&mut self, context: PointerContext) -> Option<Option<(i64, i64)>> {
        let at = self.hover(context);
        (core::mem::replace(&mut self.last_hover, at) != at).then_some(at)
    }

    /// Track position even while paused so resumed motion uses the latest
    /// coordinates. Reset outstanding gestures when pausing input.
    pub fn update(
        &mut self,
        event: crate::pointer::Event,
        context: PointerContext,
    ) -> Result<Option<PointerAction>, &'static str> {
        use crate::pointer::Event as P;
        use PointerAction::*;
        use PointerPhase::{Move, Release};
        const LEFT: u32 = 0x110;
        const RIGHT: u32 = 0x111;
        const MIDDLE: u32 = 0x112;
        let (x, y) = self.at;
        Ok(match event {
            P::Enter { x, y, .. } | P::Motion(x, y) => {
                let x = i64::from(x).div_euclid(256);
                let y = i64::from(y).div_euclid(256);
                self.at = (x, y);
                (self.held && !context.paused).then_some(Deliver(Input::Pointer {
                    phase: Move,
                    x,
                    y,
                    extend: false,
                    follow: false,
                }))
            }
            _ if context.paused => None,
            P::Leave(_) => self.reset().then_some(Deliver(Input::CancelPointer)),
            P::Button {
                serial,
                button,
                pressed,
            } if context.entered => match (button, pressed) {
                (LEFT, true) if context.keys_open => Some(CloseKeys),
                (LEFT, true) if !self.held => {
                    self.held = true;
                    Some(PointerAction::Press(
                        serial,
                        Input::Pointer {
                            phase: PointerPhase::Press,
                            x,
                            y,
                            extend: context.modifiers.shift,
                            follow: context.modifiers.control,
                        },
                    ))
                }
                (LEFT, false) if self.held => {
                    self.held = false;
                    Some(Deliver(Input::Pointer {
                        phase: Release,
                        x,
                        y,
                        extend: false,
                        follow: false,
                    }))
                }
                (RIGHT, true) if !self.held && !context.keys_open => {
                    Some(PointerAction::Press(serial, Input::Context { x, y }))
                }
                (MIDDLE, true) if !self.held && !context.keys_open => Some(Middle(x, y)),
                _ => None,
            },
            P::Axis(..) | P::Source(_) | P::Stop(_) | P::Discrete(..) if context.entered => {
                self.wheel.try_update(event)?;
                None
            }
            P::Frame => {
                let (rows, columns) = self.wheel.frame();
                if context.keys_open {
                    (rows != 0).then_some(ScrollKeys(rows))
                } else {
                    (rows != 0 || columns != 0).then_some(Deliver(Input::Wheel { rows, columns }))
                }
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pointer::Event::*;

    #[test]
    fn descriptions_ignore_invisible_glyphs_and_reuse_readback() -> Result<(), crate::raster::Error>
    {
        use td_draw::{Composition, Draw, GlyphStyle, Primitive, Rect};
        struct Sample(Surface);
        impl Composition for Sample {
            fn surface(&self) -> Surface {
                self.0
            }
            fn emit(&self, clip: Rect, sink: &mut dyn FnMut(Draw)) {
                for (i, scalar) in "aX\0\u{202e}b".chars().enumerate() {
                    let style =
                        GlyphStyle::regular(if scalar == 'X' { 0xff000000 } else { 0xffffff }, 0);
                    sink(Draw {
                        clip,
                        primitive: Primitive::Glyph {
                            x: (i * 2) as i64,
                            y: 32,
                            scalar,
                            style: style.with_family(td_draw::TextFamily::Sans),
                        },
                    });
                    sink(Draw {
                        clip,
                        primitive: Primitive::Glyph {
                            x: (i * 8) as i64,
                            y: 0,
                            scalar,
                            style,
                        },
                    });
                }
            }
        }
        let sample = Sample(Surface::new(160, 64, Default::default())?);
        let mut text = FrameText::default();
        assert!(text.excerpt("word", "\0word\0"));
        assert_eq!(text.as_str(), "word\n");
        text.clear();
        text.search_result("\r", 3);
        assert!(text.as_str().is_empty());
        text.search_result("abcde", 4);
        text.search_result("xyz", 5);
        assert_eq!(text.as_str(), "abc\nxyz\n");
        text.clear();
        for admission in [td_alloc::Alloc::UNLIMITED, td_alloc::Alloc::new(0)] {
            text.clear();
            text.composition(&admission, &sample);
            let mut rows = text.as_str().lines();
            assert_eq!(rows.next(), Some("a   b"));
            assert_eq!(rows.last(), Some("ab"));
        }
        Ok(())
    }

    #[derive(Default)]
    struct Content {
        native: bool,
        blink: bool,
        painted: usize,
        submitted: usize,
        dirty: bool,
        withdraw: bool,
        scrub: bool,
        help: bool,
    }

    impl Handler for Content {
        fn describes_frame(&self) -> bool {
            self.native
        }
        fn desktop_actions(&self) -> &'static [NativeAction] {
            if self.native {
                &[NativeAction::Next, NativeAction::Search]
            } else {
                &[]
            }
        }
        fn desktop_action(&mut self, _action: NativeAction, _text: &str) -> &'static str {
            "Handled"
        }
        fn take_withdrawal(&mut self) -> bool {
            core::mem::take(&mut self.withdraw)
        }
        fn take_scrub(&mut self) -> bool {
            core::mem::take(&mut self.scrub)
        }
        fn take_show_keys(&mut self) -> bool {
            core::mem::take(&mut self.help)
        }
        fn app_id(&self) -> &str {
            "test"
        }
        fn title(&self) -> &str {
            if self.painted == 0 {
                "initial"
            } else {
                "updated"
            }
        }
        fn input(&mut self, _: Input<'_>, _: &mut dyn Clipboard) -> Flow {
            Flow::Continue
        }
        fn poll(&mut self, _: u64) -> Flow {
            Flow::Continue
        }
        fn wait_ms(&self, _: u64) -> u64 {
            10
        }
        fn needs_redraw(&self) -> bool {
            self.dirty
        }
        fn caret_redraw(&self) -> bool {
            self.blink
        }
        fn paint(&mut self, _: &mut Raster<'_, '_>, _: Surface) -> Result<(), String> {
            self.blink = false;
            self.painted += 1;
            self.dirty = false;
            Ok(())
        }
        fn frame_submitted(&mut self, _: Surface) {
            self.submitted += 1;
        }
    }

    #[derive(Default)]
    struct Operations {
        called: Vec<&'static str>,
        fail: bool,
        scrub_error: bool,
        closed: bool,
    }

    impl Control for Operations {
        fn closed(&self) -> bool {
            self.closed
        }
        fn withdraw(&mut self) -> Result<(), String> {
            self.called.push("withdraw");
            if self.fail {
                Err("withdraw".into())
            } else {
                Ok(())
            }
        }
        fn scrub(&mut self) -> Result<(), String> {
            self.called.push("scrub");
            if self.scrub_error {
                Err("scrub".into())
            } else {
                Ok(())
            }
        }
        fn close(&mut self) {
            self.called.push("close");
            self.closed = true;
        }
    }

    #[test]
    fn cleanup_precedes_errors_and_quit_precedes_help() {
        let mut transfers = crate::clipboard::Transfers::<(), ()>::default();
        let mut finish = |ops: &mut Operations, result: Result<(), String>| {
            let mut handler = Content {
                withdraw: true,
                scrub: true,
                help: true,
                ..Default::default()
            };
            finish_callback(
                ops,
                &mut handler,
                &mut transfers,
                |_| Ok::<_, ()>(()),
                Flow::Quit,
                result,
            )
        };
        let mut ops = Operations::default();
        assert_eq!(finish(&mut ops, Ok(())), Ok(false));
        assert_eq!(finish(&mut ops, Ok(())), Ok(false));
        assert_eq!(ops.called, ["withdraw", "scrub", "close"]);
        let mut ops = Operations {
            fail: true,
            ..Default::default()
        };
        assert_eq!(finish(&mut ops, Ok(())), Err("withdraw".into()));
        assert_eq!(ops.called, ["withdraw", "scrub"]);
        ops.called.clear();
        assert_eq!(finish(&mut ops, Err("write".into())), Err("write".into()));
        assert_eq!(ops.called, ["scrub"]);
        ops.scrub_error = true;
        assert_eq!(finish(&mut ops, Err("write".into())), Err("scrub".into()));
        assert_eq!(ops.called, ["scrub", "scrub"]);
    }

    struct Display {
        ready: bool,
        result: Submission,
        requests: Vec<String>,
    }

    impl Presenter for Display {
        fn ready(&self) -> bool {
            self.ready
        }
        fn title(&mut self, title: &str) -> Result<(), String> {
            self.requests.push(title.into());
            Ok(())
        }
        fn app_id(&mut self, id: &str) -> Result<(), String> {
            self.requests.push(id.into());
            Ok(())
        }
        fn commit(&mut self) -> Result<(), String> {
            self.requests.push("commit".into());
            Ok(())
        }
        fn submit(
            &mut self,
            surface: Surface,
            describe: bool,
            paint: &mut PaintFrame<'_>,
        ) -> Result<Submission, String> {
            self.requests.push("submit".into());
            if self.result != Submission::NoBuffer {
                let mut out = FrameText::default();
                paint(
                    &mut vec![0; surface.width * surface.height * 4],
                    describe.then_some(&mut out),
                    None,
                )?;
                if describe {
                    self.requests.push(out.as_str().into());
                }
            }
            Ok(self.result)
        }
    }

    #[test]
    fn keyboard_focus_changes_once_and_refusals_keep_the_keyboard_prefix() -> Result<(), String> {
        use crate::client::KeyboardEvent;
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut view = View::new_in(&storage)?;
        assert_eq!(view.focus(false), Action::Ignore);
        let none = td_alloc::Alloc::new(0);
        assert_eq!(
            view.keyboard_in(&none, &KeyboardEvent::Focus(true), |_| {}),
            Action::Deliver {
                serial: None,
                input: Input::Focus(true),
                arm: None
            }
        );
        assert!(view.focused());
        assert_eq!(view.focus(true), Action::Ignore);
        assert_eq!(
            view.focus(false),
            Action::Deliver {
                serial: None,
                input: Input::Focus(false),
                arm: None
            }
        );
        assert!(!view.focused());
        for (admission, event, expected) in [
            (
                &storage,
                KeyboardEvent::Keymap(Err("bad map".into())),
                "keyboard: bad map",
            ),
            (
                &storage,
                KeyboardEvent::Refused(String::new()),
                "keyboard: storage refused",
            ),
            (
                &none,
                KeyboardEvent::Refused("bad key".into()),
                "keyboard: storage refused",
            ),
        ] {
            let mut seen = false;
            assert_eq!(
                view.keyboard_in(admission, &event, |message| {
                    seen = true;
                    assert_eq!(message, expected);
                }),
                Action::Ignore
            );
            assert!(seen);
        }
        Ok(())
    }

    #[test]
    fn the_key_list_consumes_pointer_actions_without_lending_a_serial() -> Result<(), String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut view = View::new_in(&admission)?;
        let button = |button, pressed| Button {
            serial: 19,
            button,
            pressed,
        };
        let send = |view: &mut View, event| {
            view.pointer_in(&td_alloc::Alloc::new(0), event, true, Default::default())
        };
        assert_eq!(send(&mut view, Motion(512, 256))?, Action::Ignore);
        assert_eq!(send(&mut view, button(0x112, true))?, Action::Middle(2, 1));
        assert_eq!(view.open_keys_in(&admission, Vec::new()), Ok(()));
        assert_eq!(view.frame.submitted(true), None);
        assert_eq!(send(&mut view, button(0x111, true))?, Action::Ignore);
        assert_eq!(send(&mut view, button(0x110, true))?, Action::CancelRepeat);
        assert!(view.frame.needs_redraw() && !view.help().is_open());
        assert_eq!(send(&mut view, button(0x110, false))?, Action::Ignore);
        assert!(matches!(
            send(&mut view, button(0x110, true))?,
            Action::Deliver {
                serial: Some(19),
                arm: None,
                ..
            }
        ));
        assert!(matches!(
            send(&mut view, button(0x110, false))?,
            Action::Deliver {
                serial: None,
                arm: None,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn repeat_delivers_no_serial_or_rearm_and_help_takes_over_after_a_press() -> Result<(), String>
    {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut view = View::new_in(&admission)?;
        let mut stroke = td_keyboard::keyboard::Stroke {
            chord: "a".into(),
            repeat: true,
            text: Some('a'),
        };
        assert_eq!(
            view.key(10, 30, &stroke),
            Action::Deliver {
                serial: Some(10),
                input: Input::Key {
                    chord: "a",
                    repeat: false
                },
                arm: Some(30)
            }
        );
        assert_eq!(view.arm_after_input(false, Some(30)), Some(30));
        assert_eq!(view.arm_after_input(true, Some(30)), None);
        assert_eq!(
            view.repeat_key("a"),
            Action::Deliver {
                serial: None,
                input: Input::Key {
                    chord: "a",
                    repeat: true
                },
                arm: None
            }
        );
        stroke.repeat = false;
        assert!(matches!(
            view.key(11, 30, &stroke),
            Action::Deliver { arm: None, .. }
        ));
        view.keys.open(Vec::new(), view.frame.surface());
        assert_eq!(view.arm_after_input(false, Some(30)), None);
        assert_eq!(view.repeat_key("a"), Action::CancelRepeat);
        assert_eq!(view.key(12, 30, &stroke), Action::Ignore);
        Ok(())
    }

    #[test]
    fn refused_key_storage_preserves_the_accepted_surface_and_redraw_state() -> Result<(), String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let none = td_alloc::Alloc::new(0);
        let mut view = View::new_in(&admission)?;
        let initial = view.frame.surface();
        assert_eq!(view.frame.submitted(false), Some(initial));
        assert_eq!(view.open_keys_in(&none, Vec::new()), Err(td_alloc::Error));
        assert!(!view.frame.needs_redraw() && !view.keys.is_open());
        assert_eq!(view.open_keys_in(&admission, Vec::new()), Ok(()));
        assert!(view.frame.needs_redraw());
        assert_eq!(view.frame.submitted(true), None);
        let previous = view.keys.clone();
        let mut notices = Vec::new();
        let mut report = |why: &str| notices.push(why.to_string());
        assert_eq!(
            view.configure_in(&none, Some((300, 300)), &mut report),
            None
        );
        assert_eq!(view.frame.surface(), initial);
        assert_eq!(view.keys, previous);
        assert!(!view.frame.needs_redraw());
        assert!(
            matches!(view.configure_in(&admission,Some((320,0)),&mut report), Some(s) if s.width==320 && s.height==initial.height)
        );
        assert!(view.frame.needs_redraw());
        assert_eq!(notices, ["window extent refused: key list storage"]);
        Ok(())
    }

    #[test]
    fn binding_and_configure_only_announce_accepted_geometry() -> Result<(), String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut view = View::new_in(&admission)?;
        let mut display = Display {
            ready: false,
            result: Submission::NoBuffer,
            requests: Vec::new(),
        };
        let handler = Content::default();
        assert_eq!(
            view.bind_in(&td_alloc::Alloc::new(0), &mut display, &handler),
            Err(String::new())
        );
        assert!(display.requests.is_empty());
        let initial = view.frame.surface();
        assert_eq!(
            view.bind_in(&admission, &mut display, &handler)?,
            Input::Resize(initial)
        );
        assert_eq!(display.requests, ["initial", "test", "commit"]);
        let mut notices = Vec::new();
        let mut report = |why: &str| notices.push(why.to_string());
        assert_eq!(view.configure_in(&admission, None, &mut report), None);
        assert_eq!(
            view.configure_in(&admission, Some((0, 0)), &mut report),
            None
        );
        assert_eq!(
            view.configure_in(&admission, Some((i32::MAX, 480)), &mut report),
            None
        );
        assert_eq!(view.frame.surface(), initial);
        assert!(
            matches!(view.configure_in(&admission,Some((640,0)),&mut report),Some(s) if s.width==640 && s.height==initial.height)
        );
        assert_eq!(notices.len(), 1);
        assert!(notices
            .first()
            .is_some_and(|s| s.starts_with("window extent refused")));
        Ok(())
    }

    #[test]
    fn desktop_actions_consume_only_the_advertised_clean_frame() -> Result<(), String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut view = View::new_in(&admission)?;
        let mut content = Content {
            native: true,
            ..Default::default()
        };
        let mut display = Display {
            ready: true,
            result: Submission::Presented,
            requests: Vec::new(),
        };
        view.draw_in(&admission, &mut display, &mut content, &crate::theme::SAND)?;
        assert!(display
            .requests
            .iter()
            .any(|s| s == "Actions 1 next search\n"));
        let dispatch = |view: &mut View, content: &mut Content, request| {
            let mut response = FrameText::default();
            view.desktop_action(content, request, &mut response);
            response.as_str() == "Handled\n"
        };
        for invalid in [
            "1 send ",
            "1 next extra",
            "1 search ",
            "1 search a\nb",
            "0 next ",
            "2 next ",
        ] {
            assert!(!dispatch(&mut view, &mut content, invalid));
        }
        content.blink = true;
        view.draw_in(&admission, &mut display, &mut content, &crate::theme::SAND)?;
        assert_eq!(content.painted, 2);
        assert!(dispatch(&mut view, &mut content, "1 search my query"));
        content.blink = true;
        assert!(!dispatch(&mut view, &mut content, "1 search my query"));
        view.draw_in(&admission, &mut display, &mut content, &crate::theme::SAND)?;
        assert!(!dispatch(&mut view, &mut content, "1 next "));
        content.dirty = true;
        assert!(!dispatch(&mut view, &mut content, "2 next "));
        content.dirty = false;
        assert!(dispatch(&mut view, &mut content, "2 next "));
        Ok(())
    }

    #[test]
    fn view_submits_only_ready_dirty_frames_and_pauses_once() -> Result<(), String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut view = View::new_in(&admission)?;
        let mut display = Display {
            ready: false,
            result: Submission::NoBuffer,
            requests: Vec::new(),
        };
        let mut handler = Content::default();
        let draw = |view: &mut View, display: &mut Display, handler: &mut Content| {
            view.draw_in(&admission, display, handler, &crate::theme::SAND)
        };
        assert!(!draw(&mut view, &mut display, &mut handler)?);
        assert!(display.requests.is_empty());
        display.ready = true;
        assert!(!draw(&mut view, &mut display, &mut handler)?);
        assert_eq!(display.requests, ["initial", "submit"]);
        assert_eq!(handler.painted, 0);
        display.result = Submission::Deferred;
        assert!(draw(&mut view, &mut display, &mut handler)?);
        assert!(!draw(&mut view, &mut display, &mut handler)?);
        assert_eq!(
            display.requests,
            ["initial", "submit", "submit", "updated", "submit"]
        );
        assert_eq!(handler.submitted, 0);
        display.result = Submission::Presented;
        assert!(!draw(&mut view, &mut display, &mut handler)?);
        assert!(view.frame.paused());
        view.frame.frame_done();
        assert!(!draw(&mut view, &mut display, &mut handler)?);
        assert_eq!((handler.painted, handler.submitted), (3, 1));
        handler.dirty = true;
        view.keys.open(Vec::new(), view.frame.surface());
        assert!(!draw(&mut view, &mut display, &mut handler)?);
        assert_eq!((handler.painted, handler.submitted), (4, 1));
        Ok(())
    }

    #[test]
    fn closing_at_any_step_prevents_every_later_step() -> Result<(), String> {
        struct Target {
            steps: Vec<Step>,
            limit: usize,
        }
        impl TurnTarget for Target {
            fn closed(&self) -> bool {
                self.steps.len() >= self.limit
            }
            fn poll(&mut self, now: u64) -> Result<(), String> {
                assert_eq!(now, 17);
                self.steps.push(Step::Poll);
                Ok(())
            }
            fn receive_paste(&mut self, now: u64, _: Turn) -> Result<(), String> {
                assert_eq!(now, 17);
                self.steps.push(Step::Paste);
                Ok(())
            }
            fn send_copy(&mut self, now: u64, _: Turn) {
                assert_eq!(now, 17);
                self.steps.push(Step::Send);
            }
            fn repeat_key(&mut self, now: u64) -> Result<(), String> {
                assert_eq!(now, 17);
                self.steps.push(Step::Repeat);
                Ok(())
            }
            fn schedule_wait(&mut self, now: u64) {
                assert_eq!(now, 17);
                self.steps.push(Step::Wait);
            }
        }
        for turn in [Turn::Idle, Turn::Busy] {
            for limit in 0..=5 {
                let mut target = Target {
                    steps: Vec::new(),
                    limit,
                };
                turn.finish(&mut target, 17)?;
                assert!(target.steps.into_iter().eq(turn.steps().take(limit)));
            }
        }
        Ok(())
    }

    #[test]
    fn queued_input_defers_delivery_and_repeat_but_never_deadlines() {
        assert!(!Turn::Busy.transfer_due(false));
        assert!(Turn::Idle.transfer_due(false));
        assert!(Turn::Busy.transfer_due(true));
        assert!(Turn::Idle.transfer_due(true));
        use Step::*;
        assert!(Turn::Busy.steps().eq([Poll, Paste, Send, Wait]));
        assert!(Turn::Idle.steps().eq([Poll, Paste, Send, Repeat, Wait]));
        assert_eq!(Turn::wait_ms(u64::MAX, 75, false), 75);
        assert_eq!(Turn::wait_ms(50, 75, false), 50);
        assert_eq!(Turn::wait_ms(50, 75, true), 10);
        assert_eq!(Turn::wait_ms(3, 75, true), 3);
        assert_eq!(Turn::wait_ms(10, 0, true), 1);
        assert_eq!(Turn::wait_ms(0, 75, false), 1);
    }

    #[test]
    fn refused_geometry_never_survives_into_a_later_partial_configure(
    ) -> Result<(), crate::raster::Error> {
        let mut frame = super::Frame::new()?;
        let original = frame.surface();
        assert!(frame.needs_redraw());
        assert_eq!(frame.submitted(false), Some(original));
        assert!(frame.configure(8192, 8192).is_err());
        assert_eq!(frame.configure(0, 0)?, None);
        assert!(!frame.needs_redraw());
        let resized = Surface::new(original.width, 32, original.scale)?;
        assert_eq!(frame.configure(0, 32)?, Some(resized));
        assert!(frame.needs_redraw());
        assert_eq!(frame.submitted(true), None);
        assert!(!frame.needs_redraw());
        assert_eq!(frame.configure(original.width as i32, 32)?, None);
        Ok(())
    }

    #[test]
    fn recovered_submission_waits_for_the_callback_before_input() -> Result<(), crate::raster::Error>
    {
        let mut frame = super::Frame::new()?;
        assert!(frame.deferred());
        assert!(!frame.deferred());
        assert!(frame.needs_redraw() && frame.paused());
        assert_eq!(frame.submitted(false), Some(frame.surface()));
        assert!(frame.paused());
        frame.frame_done();
        assert!(!frame.paused());
        assert!(frame.deferred());
        Ok(())
    }

    #[test]
    fn a_title_is_sent_once_and_capacity_is_reused_after_a_failed_request() {
        let mut title = Title::default();
        let no = td_alloc::Alloc::new(0);
        let one = td_alloc::Alloc::new(1);
        let mut sent = Vec::new();
        let mut send = |s: &str| {
            sent.push(s.to_string());
            Ok(())
        };
        assert_eq!(title.send_in(&no, "", &mut send), Ok(()));
        assert_eq!(title.send_in(&no, "", &mut send), Ok(()));
        assert_eq!(title.send_in(&no, "old", &mut send), Err(String::new()));
        assert_eq!(title.send_in(&one, "old", &mut send), Ok(()));
        assert_eq!(
            title.send_in(&no, "new", |_| Err("socket".into())),
            Err("socket".into())
        );
        assert_eq!(title.send_in(&no, "old", &mut send), Ok(()));
        assert_eq!(title.send_in(&no, "new", &mut send), Ok(()));
        assert_eq!(title.send_in(&no, "é", &mut send), Ok(()));
        assert!(title
            .send_in(
                &td_alloc::Alloc::new(1),
                &"z".repeat(crate::wire::MAX_MESSAGE + 1),
                &mut send
            )
            .is_err());
        assert_eq!(sent, ["", "old", "new", "é"]);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn painting_requires_valid_storage_and_draws_the_overlay_only_after_success() {
        let no = td_alloc::Alloc::new(0);
        assert!(matches!(Painter::new_in(&no),Err(why) if why.is_empty()));
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut painter = Painter::new_in(&admission).unwrap();
        let mut frame = super::Frame::new().unwrap();
        frame.configure(400, 300).unwrap();
        let surface = frame.surface();
        let mut keys = crate::keys::Overlay::default();
        keys.open(Vec::new(), surface);
        let theme = &crate::theme::SAND;
        let mut short = [123; 4];
        let mut paints = 0;
        assert_eq!(
            painter.paint_in(&no, (&mut short, None), &frame, theme, &mut keys, |_, _| {
                paints += 1;
                Ok(())
            }),
            Err(String::new())
        );
        assert_eq!(paints, 0);
        assert_eq!(short, [123; 4]);
        let mut pixels = vec![0; surface.width * surface.height * 4];
        assert_eq!(
            painter.paint_in(
                &no,
                (&mut pixels, None),
                &frame,
                theme,
                &mut keys,
                |_, _| Err("paint".into())
            ),
            Err("paint".into())
        );
        assert!(pixels.iter().all(|&byte| byte == 0));
        painter
            .paint_in(
                &no,
                (&mut pixels, None),
                &frame,
                theme,
                &mut keys,
                |_, extent| {
                    assert_eq!(extent, surface);
                    Ok(())
                },
            )
            .unwrap();
        assert!(pixels.iter().any(|&byte| byte != 0));
    }

    #[test]
    fn only_movement_repeats_in_the_key_list() -> Result<(), crate::raster::Error> {
        let mut frame = super::Frame::new()?;
        frame.configure(400, 240)?;
        let mut keys = crate::keys::Overlay::default();
        assert_eq!(frame.press(&mut keys, "x", true), Press::Deliver);
        assert_eq!(frame.route_repeat(&mut keys, "x"), Repeat::Deliver);
        assert_eq!(
            frame.press(&mut keys, crate::keys::CHORD, true),
            Press::OpenKeys
        );
        keys.open(
            vec![Section::new("Keys", &[("x", "test"); 40])],
            frame.surface(),
        );
        assert_eq!(
            frame.press(&mut keys, crate::theme::CHORD, false),
            Press::Theme
        );
        frame.submitted(true);
        assert_eq!(frame.press(&mut keys, "x", true), Press::Ignore);
        assert!(!frame.needs_redraw());
        assert_eq!(frame.press(&mut keys, "j", true), Press::Arm);
        assert!(frame.needs_redraw());
        assert_eq!(frame.route_repeat(&mut keys, "j"), Repeat::Consumed);
        for _ in 0..keys.lines().len() {
            frame.route_repeat(&mut keys, "j");
        }
        assert_eq!(frame.route_repeat(&mut keys, "j"), Repeat::Cancel);
        assert_eq!(frame.press(&mut keys, "Escape", false), Press::Ignore);
        assert!(!keys.is_open());
        assert!(frame.deferred());
        assert_eq!(
            frame.press(&mut keys, crate::theme::CHORD, false),
            Press::Ignore
        );
        assert_eq!(frame.route_repeat(&mut keys, "j"), Repeat::Cancel);
        Ok(())
    }

    fn left(pressed: bool) -> crate::pointer::Event {
        Button {
            serial: 42,
            button: 0x110,
            pressed,
        }
    }

    #[test]
    fn changes_report_departure_once_and_reentry_without_motion() {
        let mut pointer = Pointer::default();
        let mut context = PointerContext::default();
        assert_eq!(pointer.motion_change(context), None);
        assert_eq!(pointer.hover_change(context), None);
        context.entered = true;
        context.modifiers.control = true;
        assert_eq!(pointer.update(Motion(-1, 256), context), Ok(None));
        let at = Some(Some((-1, 1)));
        assert_eq!(pointer.motion_change(context), at);
        assert_eq!(pointer.hover_change(context), at);
        assert_eq!(pointer.motion_change(context), None);
        assert_eq!(pointer.hover_change(context), None);
        context.keys_open = true;
        assert_eq!(pointer.motion_change(context), Some(None));
        assert_eq!(pointer.hover_change(context), None);
        context.keys_open = false;
        assert_eq!(pointer.motion_change(context), at);
        context.paused = true;
        assert!(!pointer.reset());
        assert_eq!(pointer.motion_change(context), Some(None));
        assert_eq!(pointer.hover_change(context), Some(None));
        assert_eq!(pointer.motion_change(context), None);
        assert_eq!(pointer.hover_change(context), None);
        context.paused = false;
        context.modifiers.control = false;
        assert_eq!(pointer.motion_change(context), at);
        assert_eq!(pointer.hover_change(context), None);
    }

    #[test]
    fn negative_positions_and_press_authority_survive_only_their_own_events() {
        let mut pointer = Pointer::default();
        let mut context = PointerContext {
            entered: true,
            ..Default::default()
        };
        context.modifiers.shift = true;
        context.modifiers.control = true;
        assert_eq!(pointer.update(Motion(-1, -257), context), Ok(None));
        assert_eq!(pointer.motion(context), Some((-1, -2)));
        assert_eq!(
            pointer.update(left(true), context),
            Ok(Some(PointerAction::Press(
                42,
                Input::Pointer {
                    phase: PointerPhase::Press,
                    x: -1,
                    y: -2,
                    extend: true,
                    follow: true
                }
            )))
        );
        assert_eq!(pointer.motion(context), None);
        assert_eq!(pointer.hover(context), Some((-1, -2)));
        assert_eq!(pointer.update(left(true), context), Ok(None));
        assert_eq!(
            pointer.update(left(false), context),
            Ok(Some(PointerAction::Deliver(Input::Pointer {
                phase: PointerPhase::Release,
                x: -1,
                y: -2,
                extend: false,
                follow: false
            })))
        );
        assert_eq!(pointer.update(left(false), context), Ok(None));
    }

    #[test]
    fn paused_input_tracks_position_but_drops_drag_and_wheel() {
        let mut pointer = Pointer::default();
        let mut context = PointerContext {
            entered: true,
            ..Default::default()
        };
        assert!(matches!(
            pointer.update(left(true), context),
            Ok(Some(PointerAction::Press(..)))
        ));
        assert_eq!(pointer.update(Discrete(0, 1), context), Ok(None));
        assert!(pointer.reset());
        assert!(!pointer.reset());
        context.paused = true;
        for event in [Motion(512, 256), left(true), Discrete(0, 1)] {
            assert_eq!(pointer.update(event, context), Ok(None));
        }
        assert_eq!(pointer.motion(context), None);
        context.paused = false;
        assert_eq!(pointer.motion(context), Some((2, 1)));
        assert_eq!(pointer.update(Frame, context), Ok(None));
        assert_eq!(pointer.update(left(false), context), Ok(None));
    }

    #[test]
    fn the_key_list_consumes_wheel_frames_and_the_closing_press() {
        let mut pointer = Pointer::default();
        let mut context = PointerContext {
            entered: true,
            keys_open: true,
            ..Default::default()
        };
        assert_eq!(pointer.update(Discrete(0, -2), context), Ok(None));
        assert_eq!(
            pointer.update(Frame, context),
            Ok(Some(PointerAction::ScrollKeys(-6)))
        );
        assert_eq!(
            pointer.update(left(true), context),
            Ok(Some(PointerAction::CloseKeys))
        );
        context.keys_open = false;
        assert_eq!(pointer.update(left(false), context), Ok(None));
        assert_eq!(pointer.update(Frame, context), Ok(None));
    }
}
