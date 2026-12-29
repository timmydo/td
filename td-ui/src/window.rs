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
    fn take_release(&mut self) -> Option<u32> {
        Client::take_release(self)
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
                &mut |pixels, _, text| {
                    paint(pixels, text, None).map(|()| crate::client::Changed::All)
                },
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

/// Maximum CPU scratch, including the coverage ramps.
pub const MIXED_FRAME_BYTES: usize = 32 << 20;

/// An application supplies the driver. A slot's image and pitch must
/// stay fixed from first render until discard. Return only retired images.
/// When supplied, previous holds the last data rendered into this slot.
pub trait TextRenderer {
    fn discover(&mut self) -> Option<u64>;
    fn supports(&self, size: (usize, usize)) -> bool;
    fn render(
        &mut self,
        slot: usize,
        size: (usize, usize),
        data: &[u8],
        previous: Option<&[u8]>,
    ) -> Option<(&std::fs::File, usize)>;
    fn discard(&mut self, slot: usize);
}

type DrawImage<I> = for<'a> fn(
    &'a mut I,
    u64,
    (usize, usize),
    &[u8],
    Option<&[u8]>,
) -> Option<(&'a std::fs::File, usize)>;

/// Adapt an application device probe and an image per import slot.
/// The default image must be empty. Discard drops all its resources.
pub fn image_renderer<I: Default>(
    discover: fn() -> Option<u64>,
    supports: fn((usize, usize)) -> bool,
    draw: DrawImage<I>,
) -> impl TextRenderer {
    ImageRenderer {
        device: None,
        images: std::array::from_fn(|_| I::default()),
        discover,
        supports,
        draw,
    }
}

struct ImageRenderer<I> {
    device: Option<u64>,
    images: [I; crate::client::BUFFERS],
    discover: fn() -> Option<u64>,
    supports: fn((usize, usize)) -> bool,
    draw: DrawImage<I>,
}

impl<I: Default> TextRenderer for ImageRenderer<I> {
    fn discover(&mut self) -> Option<u64> {
        self.device = (self.discover)();
        self.device
    }

    fn supports(&self, size: (usize, usize)) -> bool {
        self.device.is_some() && (self.supports)(size)
    }

    fn render(
        &mut self,
        slot: usize,
        size: (usize, usize),
        data: &[u8],
        previous: Option<&[u8]>,
    ) -> Option<(&std::fs::File, usize)> {
        (self.draw)(
            self.images.get_mut(slot)?,
            self.device?,
            size,
            data,
            previous,
        )
    }

    fn discard(&mut self, slot: usize) {
        if let Some(image) = self.images.get_mut(slot) {
            *image = I::default();
        }
    }
}

struct Rendering<'a> {
    driver: &'a mut dyn TextRenderer,
    scratch: Vec<u8>,
    previous: Option<MixedFrame>,
    started: bool,
    disabled: bool,
}

struct MixedFrame {
    size: (usize, usize),
    slot: usize,
    second: bool,
}

// Compare the last surface commit, independent of which image was released.
fn mixed_damage(current: &[u8], previous: &[u8], width: usize) -> Option<std::ops::Range<usize>> {
    let (table, pixels) = current.split_at_checked(crate::raster::RAMP_BYTES)?;
    let (old_table, old) = previous.split_at_checked(crate::raster::RAMP_BYTES)?;
    let row = width.checked_mul(4)?;
    if row == 0
        || pixels.is_empty()
        || !pixels.len().is_multiple_of(row)
        || pixels.len() != old.len()
        || table != old_table
    {
        return None;
    }
    let mut rows = pixels.chunks_exact(row).zip(old.chunks_exact(row));
    let Some(start) = rows.position(|(a, b)| a != b) else {
        // Request a callback even if nothing changed.
        return Some(0..1);
    };
    let end = rows
        .rposition(|(a, b)| a != b)
        .map_or(start + 1, |i| start + i + 2);
    Some(start..end)
}

impl Rendering<'_> {
    fn poll(&mut self, client: &mut Client<Object>, size: (usize, usize)) -> Result<()> {
        use crate::client::DmabufSlot as Slot;
        if !self.started && client.bound() {
            self.started = true;
            self.disabled = if client.find_global("zwp_linux_dmabuf_v1", 4).is_some() {
                match self.driver.discover() {
                    Some(node) => !client.bind_dmabuf(node, None)?,
                    None => true,
                }
            } else {
                true
            };
        }
        self.disabled |= client.dmabufs().iter().any(|s| matches!(s, Slot::Failed));
        for i in 0..crate::client::BUFFERS {
            let discard = match client.dmabufs().get(i) {
                Some(Slot::Failed) => true,
                Some(Slot::Available { layout, .. }) => {
                    self.disabled || !client.dmabuf_enabled() || layout.extent() != size
                }
                _ => false,
            };
            if discard && client.discard_dmabuf(i)? {
                if self.previous.as_ref().is_some_and(|frame| frame.slot == i) {
                    self.previous = None;
                }
                self.driver.discard(i);
            }
        }
        Ok(())
    }

    fn slot(&self, client: &Client<Object>) -> Option<(usize, bool)> {
        use crate::client::DmabufSlot as Slot;
        if self.disabled || !client.dmabuf_enabled() {
            return None;
        }
        let slots = client.dmabufs();
        if let Some(i) = slots
            .iter()
            .position(|s| matches!(s, Slot::Available { .. }))
        {
            return Some((i, true));
        }
        if slots.iter().any(|s| matches!(s, Slot::Pending(_))) {
            return None;
        }
        slots
            .iter()
            .position(|s| matches!(s, Slot::Empty))
            .map(|i| (i, false))
    }
}

struct Accelerated<'a, 'b> {
    client: &'a mut Client<Object>,
    rendering: &'a mut Rendering<'b>,
}

impl Presenter for Accelerated<'_, '_> {
    fn ready(&self) -> bool {
        self.client.can_present()
    }
    fn title(&mut self, title: &str) -> Result<()> {
        self.client.set_title(title)
    }
    fn app_id(&mut self, id: &str) -> Result<()> {
        self.client.set_app_id(id)
    }
    fn commit(&mut self) -> Result<()> {
        self.client.commit()
    }

    fn submit(
        &mut self,
        surface: Surface,
        describe: bool,
        paint: &mut td_widgets::window::PaintFrame<'_>,
    ) -> Result<Submission> {
        use crate::raster::{resolve_text, RAMP_BYTES};
        let state = &mut self.rendering;
        let size = (surface.width, surface.height);
        let previous = state.previous.take().filter(|frame| frame.size == size);
        let Some((index, available)) = state.slot(self.client) else {
            return self.client.submit(surface, describe, paint);
        };
        let len = surface
            .width
            .saturating_mul(surface.height)
            .saturating_mul(4)
            .saturating_add(RAMP_BYTES);
        // Import and rendering failure both owe an immediate SHM commit.
        // Let the ordinary presenter acquire a matching pool file first.
        if len > MIXED_FRAME_BYTES
            || !state.driver.supports(size)
            || !self
                .client
                .buffers()
                .iter()
                .any(|b| !b.busy() && b.size() == size)
        {
            return self.client.submit(surface, describe, paint);
        }
        // Alternate halves only when both frames fit the same scratch budget.
        let paired = available
            && len <= MIXED_FRAME_BYTES / 2
            && td_alloc::resize_in(&WINDOW_STORAGE, &mut state.scratch, 2 * len, 0).is_ok();
        if !paired && td_alloc::resize_in(&WINDOW_STORAGE, &mut state.scratch, len, 0).is_err() {
            return self.client.submit(surface, describe, paint);
        }
        let previous = previous.filter(|_| paired);
        let second = previous.as_ref().is_some_and(|frame| !frame.second);
        let Some((first, rest)) = state.scratch.split_at_mut_checked(len) else {
            return self.client.submit(surface, describe, paint);
        };
        let (data, old) = if second { (rest, first) } else { (first, rest) };
        let Some((table, pixels)) = data.split_at_mut_checked(RAMP_BYTES) else {
            return self.client.submit(surface, describe, paint);
        };
        table.fill(0);
        pixels.fill(255);
        let tag = describe.then_some(Object::VisibleText);
        let mut text = FrameText::default();
        let destination = self.client.description_object(tag)?.map(|_| &mut text);
        paint(pixels, destination, Some(table))?;
        let prior = previous
            .as_ref()
            .filter(|frame| frame.slot == index)
            .map(|_| &*old);
        match state.driver.render(index, size, data, prior) {
            Some(_) if available => {
                let damage = previous.and_then(|_| mixed_damage(data, old, surface.width));
                if self.client.present_dmabuf(
                    index,
                    size,
                    size,
                    damage.as_ref().map(std::slice::from_ref),
                    tag,
                    |out| std::mem::swap(out, &mut text),
                )? {
                    state.previous = paired.then_some(MixedFrame {
                        size,
                        slot: index,
                        second,
                    });
                    return Ok(Submission::Presented);
                }
            }
            Some((file, pitch)) => {
                if !self.client.import_dmabuf(index, size, pitch, file)? {
                    state.driver.discard(index);
                    state.disabled = true;
                }
            }
            None => {
                if !available || self.client.discard_dmabuf(index)? {
                    state.driver.discard(index);
                }
                state.disabled = true;
            }
        }
        // An import in flight or a failed draw still owes exactly this
        // frame. Never replay the handler or its visible-text side effects.
        self.client
            .submit(surface, describe, &mut |out, description, _| {
                let (table, pixels) = data
                    .split_at_mut_checked(RAMP_BYTES)
                    .ok_or_else(String::new)?;
                resolve_text(table, pixels.as_chunks_mut::<4>().0);
                if out.len() != pixels.len() {
                    return Err(String::new());
                }
                out.copy_from_slice(pixels);
                if let Some(dst) = description {
                    std::mem::swap(dst, &mut text);
                }
                Ok(())
            })
    }
}

pub struct Window<'h, H: Handler> {
    session: Session<'h, H, Client<Object>, Kept>,
    rendering: Option<Rendering<'h>>,
}

impl<'h, H: Handler> Window<'h, H> {
    pub fn new(handler: &'h mut H, stream: UnixStream, temporary: PathBuf) -> Result<Self> {
        let client = Client::new(stream, temporary)?;
        Ok(Self {
            session: Session::new_in(&WINDOW_STORAGE, handler, client, Kept::default())?,
            rendering: None,
        })
    }

    pub fn with_renderer(mut self, driver: &'h mut dyn TextRenderer) -> Self {
        self.rendering = Some(Rendering {
            driver,
            scratch: Vec::new(),
            previous: None,
            started: false,
            disabled: false,
        });
        self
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
    pub fn with_theme_file(self, path: PathBuf) -> Self {
        self.with_kept_theme(Kept::load(path))
    }

    fn with_kept_theme(mut self, (theme, notice): (Kept, Option<String>)) -> Self {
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
        let Some(rendering) = &mut self.rendering else {
            return self.session.draw();
        };
        self.session
            .draw_with(|view, storage, client, handler, theme| {
                let surface = view.frame.surface();
                rendering.poll(client, (surface.width, surface.height))?;
                view.draw_in(
                    storage,
                    &mut Accelerated { client, rendering },
                    handler,
                    theme,
                )
            })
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
    run_with_renderer(handler, stream, temporary, typeface, prose, None)
}

/// Supply a client-side renderer only for windows that may use device memory.
pub fn run_with_renderer<'a, H: Handler>(
    handler: &'a mut H,
    stream: UnixStream,
    temporary: PathBuf,
    typeface: Option<Typeface>,
    prose: Option<Faces>,
    renderer: Option<&'a mut dyn TextRenderer>,
) -> Result<()> {
    let kept = Kept::host(handler.app_id());
    run_with_kept_theme(handler, stream, temporary, typeface, prose, renderer, kept)
}

/// Like run_with_renderer when the handler needed its palette at startup.
pub fn run_with_kept_theme<'a, H: Handler>(
    handler: &'a mut H,
    stream: UnixStream,
    temporary: PathBuf,
    typeface: Option<Typeface>,
    prose: Option<Faces>,
    renderer: Option<&'a mut dyn TextRenderer>,
    kept: (Kept, Option<String>),
) -> Result<()> {
    let mut window = Window::new(handler, stream, temporary)?;
    if let Some(driver) = renderer {
        window = window.with_renderer(driver);
    }
    if let Some(typeface) = typeface {
        window = window.with_typeface(typeface);
    }
    if let Some(prose) = prose {
        window = window.with_prose(prose);
    }
    window = window.with_kept_theme(kept);
    crate::client::run(&mut window)
}
#[cfg(test)]
mod tests {
    use crate::clipboard::PasteError;
    use std::io;
    use td_widgets::clipboard::Notice;

    #[test]
    #[allow(clippy::indexing_slicing)]
    fn mixed_damage_bounds_changed_rows_and_invalidates_on_ramp_changes() {
        use crate::raster::RAMP_BYTES;
        let old = vec![0; RAMP_BYTES + 5 * 12];
        let mut data = old.clone();
        assert_eq!(super::mixed_damage(&data, &old, 3), Some(0..1));
        data[RAMP_BYTES + 23] = 1;
        assert_eq!(super::mixed_damage(&data, &old, 3), Some(1..2));
        data[RAMP_BYTES + 36] = 2;
        assert_eq!(super::mixed_damage(&data, &old, 3), Some(1..4));
        data[RAMP_BYTES + 59] = 3;
        assert_eq!(super::mixed_damage(&data, &old, 3), Some(1..5));
        data[0] = 1;
        assert_eq!(super::mixed_damage(&data, &old, 3), None);
    }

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
