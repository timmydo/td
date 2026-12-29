//! The Wayland client td-owned programs share: the object table, the
//! registry, one xdg toplevel surface with SHM or DMA-BUF images and a frame
//! callback, the seat with its keyboard and pointer, the pointer image,
//! the seat's two selections (the clipboard, and the primary selection
//! for a consumer that asks for it), and the turn loop that drives a
//! consumer's `App` over the connection. A consumer's own objects are
//! named with its `Tag`; the client keeps their slots in the one table,
//! and `handle` hands their events back untouched. Errors are strings, as
//! the transport's are.

use crate::data::{Board, Offer};
use crate::keyboard::{Keymap, Stroke};
use crate::repeat::Input;
use crate::wayland::{
    same_pool, try_backing_file, Connection, PoolError, Result, IDLE_WAIT, WRITE_DEADLINE,
};
use crate::window::FrameText;
use crate::wire::{Builder, Message};
use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use td_widgets::client::{EventStream, Events, Protocol, Request, Turns};
use td_widgets::dmabuf;
pub use td_widgets::dmabuf::Slot as DmabufSlot;
use td_widgets::frames::{self, FrameBuffer};
use td_widgets::present::{BufferState, CursorImage, CursorOutput, Presentation, Retry};

static EVENT_STORAGE: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

fn event_error(reason: &str) -> String {
    td_alloc::string_in(&EVENT_STORAGE, reason).unwrap_or_default()
}

fn diagnostic_in(admission: &dyn td_alloc::Reservations, args: std::fmt::Arguments<'_>) -> String {
    td_alloc::format_in(admission, args).unwrap_or_default()
}

pub use td_draw::{Changed, DAMAGE_BANDS};
pub use td_widgets::client::{
    KeyboardEvent, Kind, Tag, BUFFERS, COMPOSITOR, DISPLAY, GLOBALS, MESSAGES_PER_TURN, NAME_BYTES,
    OBJECTS, REGISTRY, SHM, SURFACE, SYNC, TOPLEVEL, WM, XDG_SURFACE,
};
/// The first buffer must be submitted this soon after the registry request.
pub const INITIAL_DEADLINE: Duration = Duration::from_secs(20);

/// One SHM buffer over its own unlinked backing file.
pub struct Buffer {
    frame: frames::Frame,
    file: File,
}

impl FrameBuffer for Buffer {
    type File = File;
    fn attach_file(frame: frames::Frame, file: File) -> Self {
        Self { frame, file }
    }
    fn frame(&self) -> &frames::Frame {
        &self.frame
    }
    fn parts(&mut self) -> (&mut BufferState, &File) {
        (self.frame.state_mut(), &self.file)
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // An error may unwind the event loop before Client::close.
        let _ = self.finish_scrub(zero);
    }
}

impl Buffer {
    pub fn id(&self) -> u32 {
        self.frame.id()
    }

    pub fn size(&self) -> (usize, usize) {
        self.frame.size()
    }

    /// Attached and not yet released by the compositor.
    pub fn busy(&self) -> bool {
        self.frame.busy()
    }
}

/// A selection event with an owned send descriptor.
pub type ClipboardEvent = td_widgets::clipboard::ClipboardEvent<OwnedFd>;

/// A decoded outcome owning any destination descriptor.
pub type Handled = td_widgets::client::Handled<OwnedFd>;

pub type DescribedPaint<'a> =
    dyn FnMut(&mut [u8], bool, Option<&mut FrameText>) -> Result<Changed> + 'a;

/// One display connection with its object table, registry, surface,
/// buffers, seat and pointer image.
pub struct Client<T: Tag> {
    connection: Connection,
    protocol: Protocol<T, Buffer>,
    dmabuf: Option<Dmabuf>,
    temporary: PathBuf,
    pool_diagnostics: td_alloc::Alloc,
    frame_retry: PoolRetry,
    cursor_retry: PoolRetry,
}

struct Dmabuf {
    global: u32,
    manager: u32,
    feedback: u32,
    render: u64,
    primary: Option<u64>,
    formats: dmabuf::Feedback,
    disabled: bool,
}

impl Dmabuf {
    fn enabled(&self) -> bool {
        !self.disabled && self.formats.enabled()
    }

    fn event(&mut self, message: &Message, stream: &mut Stream<'_>) -> Result<()> {
        let table = if message.opcode == dmabuf::FORMAT_TABLE {
            let size = td_widgets::client::event_word(&EVENT_STORAGE, message)? as usize;
            let right = stream
                .pop_right()
                .ok_or_else(|| event_error("missing DMA-BUF format table"))?;
            if self.disabled {
                return Ok(());
            }
            read_formats(right, size)
        } else {
            None
        };
        if !self.disabled {
            self.disabled =
                !self
                    .formats
                    .event(message.opcode, &message.payload, table.as_deref(), |dev| {
                        dev == self.render || self.primary == Some(dev)
                    });
        }
        Ok(())
    }
}

fn read_formats(right: OwnedFd, size: usize) -> Option<Vec<u8>> {
    if size == 0 || size > dmabuf::TABLE_LIMIT || !size.is_multiple_of(16) {
        return None;
    }
    let file = File::from(right);
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() < size as u64 {
        return None;
    }
    let mut bytes = td_alloc::filled_vec(&EVENT_STORAGE, size, 0u8).ok()?;
    file.read_exact_at(&mut bytes, 0).ok()?;
    Some(bytes)
}

struct Stream<'a>(&'a mut Connection);

impl EventStream for Stream<'_> {
    type Right = OwnedFd;
    fn request(&mut self, request: Request<'_>) -> Result<()> {
        self.0
            .send_encoded(&request.encode_in(&EVENT_STORAGE)?, None)
    }
    fn pop_right(&mut self) -> Option<OwnedFd> {
        self.0.pop_descriptor()
    }
    fn keymap(right: OwnedFd, format: u32, size: u32) -> Result<Keymap> {
        read_keymap(right, format, size)
    }
}

struct PoolOutput<'a> {
    diagnostics: &'a td_alloc::Alloc,
    operation: &'static str,
    connection: &'a mut Connection,
    retry: &'a mut PoolRetry,
    directory: &'a std::path::Path,
}

impl frames::FrameOutput<File> for PoolOutput<'_> {
    fn describe(&mut self, id: u32, text: &str) -> Result<()> {
        Stream(self.connection).request(Request::Description(id, text))
    }
    fn submitted(&mut self) {
        self.connection.set_startup_deadline(None);
    }
    fn invalid(&self, reason: &'static str) -> String {
        PoolError::Other(reason).into_message(self.diagnostics, self.directory)
    }
}

impl frames::Output<File> for PoolOutput<'_> {
    type Error = PoolError;
    fn recover(&mut self, presentation: &Presentation, error: PoolError) -> Result<()> {
        self.retry
            .failed(self.diagnostics, error, self.directory, presentation)
    }
    fn due(&self) -> bool {
        self.retry.timer.due(Instant::now)
    }

    fn backing(&mut self, size: usize) -> std::result::Result<File, PoolError> {
        self.retry.backing(self.directory, size)
    }
    fn write(
        &mut self,
        file: &File,
        offset: u64,
        rows: &[u8],
    ) -> std::result::Result<(), PoolError> {
        write_pixels(file, rows, offset, self.operation)
    }
    fn written(&mut self) {
        self.retry.timer.clear();
    }
    fn send(&mut self, id: u32, opcode: u16, words: &[u32], file: Option<&File>) -> Result<()> {
        self.connection
            .words_with(&EVENT_STORAGE, id, opcode, words, file)
    }
}

impl CursorOutput<File> for PoolOutput<'_> {
    type Deadline = Instant;
    fn retry(&mut self) -> &mut Retry<Instant> {
        &mut self.retry.timer
    }
    fn cleanup(&mut self) {
        self.retry.cleanup();
    }
}

#[derive(Default)]
struct PoolRetry {
    timer: Retry<Instant>,
    named: td_widgets::endpoint::Residual<PathBuf, File>,
}

impl Drop for PoolRetry {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl PoolRetry {
    fn cleanup(&mut self) {
        self.named.cleanup(
            |path, file| same_pool(path, file),
            |path| std::fs::remove_file(path),
        );
    }

    fn backing(
        &mut self,
        directory: &std::path::Path,
        size: usize,
    ) -> std::result::Result<File, PoolError> {
        try_backing_file(&EVENT_STORAGE, directory, size, &mut self.named)
    }

    fn failed(
        &mut self,
        admission: &td_alloc::Alloc,
        error: PoolError,
        directory: &std::path::Path,
        presentation: &Presentation,
    ) -> Result<()> {
        self.timer
            .recover(
                presentation,
                error,
                PoolError::full,
                |error, report| match error {
                    PoolError::Unlink(path, file, error) => {
                        if report {
                            let _ = writeln!(
                                std::io::stderr().lock(),
                                "unlink pool {}: {error}; waiting for space",
                                path.display()
                            );
                        }
                        self.named.retain(path, file);
                    }
                    other if report => {
                        let _ = writeln!(
                            std::io::stderr().lock(),
                            "{}; waiting for space",
                            other.describe(directory)
                        );
                    }
                    _ => {}
                },
                |delay| Instant::now() + delay,
            )
            .map_err(|error| error.into_message(admission, directory))
    }
}

impl<T: Tag> Client<T> {
    pub fn answer_search(
        &mut self,
        message: &Message,
        search: impl FnOnce(&str, &mut FrameText),
    ) -> Result<()> {
        self.answer_desktop(message, 0, search)
    }

    pub(crate) fn answer_desktop(
        &mut self,
        message: &Message,
        opcode: u16,
        answer: impl FnOnce(&str, &mut FrameText),
    ) -> Result<()> {
        let mut args = crate::wire::Cursor::new(&message.payload);
        let hi = args.u32()?;
        let lo = args.u32()?;
        let query = args.string_ref()?;
        args.finish()?;
        if message.opcode != opcode
            || !(1..=if opcode == 2 { 288 } else { 128 }).contains(&query.len())
            || query.chars().any(char::is_control)
        {
            return Err(event_error("invalid desktop request"));
        }
        let mut text = FrameText::default();
        answer(query, &mut text);
        let mut body = Builder::new();
        body.u32(hi);
        body.u32(lo);
        body.string(text.as_str())?;
        self.send(message.object, 1, body, None)
    }
    /// Pool files are created in `temporary`, unlinked before use.
    pub fn new(stream: UnixStream, temporary: PathBuf) -> Result<Self> {
        Self::with_pool_diagnostics(stream, temporary, td_alloc::Alloc::UNLIMITED)
    }
    /// Admit messages from frame and cursor pool failures, including frame scrubs.
    pub fn with_pool_diagnostics(
        stream: UnixStream,
        temporary: PathBuf,
        pool_diagnostics: td_alloc::Alloc,
    ) -> Result<Self> {
        Ok(Self {
            connection: Connection::new(stream)?,
            protocol: Protocol::new_in(&EVENT_STORAGE)?,
            dmabuf: None,
            pool_diagnostics,
            frame_retry: PoolRetry::default(),
            cursor_retry: PoolRetry::default(),
            temporary,
        })
    }

    /// The transport beneath the client, for the schedule inputs and the
    /// requests the client has no method for.
    pub fn connection(&mut self) -> &mut Connection {
        &mut self.connection
    }

    /// Sends a request whose arguments are all words.
    pub fn words(&mut self, object: u32, opcode: u16, words: &[u32]) -> Result<()> {
        self.connection.words(object, opcode, words)
    }

    /// Sends a built request, with at most one right.
    pub fn send(
        &mut self,
        object: u32,
        opcode: u16,
        body: Builder,
        file: Option<&File>,
    ) -> Result<()> {
        self.connection.send(object, opcode, body, file)
    }

    /// The oldest received right not yet consumed, if any.
    pub fn pop_descriptor(&mut self) -> Option<OwnedFd> {
        self.connection.pop_descriptor()
    }

    /// Received rights waiting for their consumer.
    pub fn descriptors(&self) -> usize {
        self.connection.descriptors()
    }

    /// A keymap, data source send or DMA-BUF format table carries one
    /// right. The complete schema is checked here,
    /// before any wait, a server offer's included; another object the
    /// table does not know is not the client's.
    pub fn needs_descriptor(&self, message: &Message) -> Result<bool> {
        if message.opcode == dmabuf::FORMAT_TABLE
            && self
                .dmabuf
                .as_ref()
                .is_some_and(|binding| binding.feedback == message.object)
        {
            td_widgets::client::event_word(&EVENT_STORAGE, message)?;
            return Ok(true);
        }
        self.protocol.needs_descriptor_in(&EVENT_STORAGE, message)
    }

    /// The seat bound on the initial roundtrip: the lowest global offering
    /// `wl_seat` v5 or newer, capped to v7. None when the registry had no
    /// such seat, and after its removal.
    pub fn seat(&self) -> Option<u32> {
        self.protocol.seat.id
    }

    /// The live keyboard and pointer the seat's capabilities gave.
    pub fn keyboard(&self) -> Option<u32> {
        self.protocol.seat.keyboard
    }

    pub fn pointer(&self) -> Option<u32> {
        self.protocol.seat.pointer
    }

    /// The serial of the keyboard's enter while the surface has focus, so
    /// one focus can be told from the next.
    pub fn focus_serial(&self) -> Option<u32> {
        self.protocol.seat.keys.focus_serial()
    }

    /// The serial of the pointer's enter while it is inside the surface.
    pub fn entered(&self) -> Option<u32> {
        self.protocol.seat.enter
    }

    /// The keyboard's state: its map, focus, modifier snapshot, held keys
    /// and armed repeat.
    pub fn input(&self) -> &Input {
        &self.protocol.seat.keys.input
    }

    /// Test support, public because a consumer's tests are another crate:
    /// production drives the repeat through `cancel_repeat`, `arm`,
    /// `repeat` and `wait_ms` and leaves the map, focus and snapshot to
    /// `handle`.
    #[doc(hidden)]
    pub fn input_mut(&mut self) -> &mut Input {
        &mut self.protocol.seat.keys.input
    }

    pub fn cancel_repeat(&mut self) {
        self.protocol.seat.keys.input.cancel_repeat();
    }

    pub(crate) fn take_release(&mut self) -> Option<u32> {
        self.protocol.seat.keys.take_release()
    }

    /// Arms repeat at `now` for `key`, whose stroke the consumer accepted.
    pub fn arm(&mut self, key: u32, now: u64) {
        self.protocol.seat.keys.input.arm(key, now);
    }

    /// The repeated stroke due at `now`, at most one per call.
    pub fn repeat(&mut self, now: u64) -> Result<Option<Stroke>> {
        self.protocol.seat.keys.input.repeat(now)
    }

    pub(crate) fn repeat_chord_into<'a>(
        &mut self,
        now: u64,
        storage: &'a mut [u8; crate::keyboard::KEY_BYTES],
    ) -> Result<Option<&'a str>> {
        Ok(self
            .protocol
            .seat
            .keys
            .input
            .repeat_into(now, storage, &EVENT_STORAGE)?
            .map(|stroke| stroke.chord))
    }

    /// Milliseconds until the armed repeat is due, between 1 and 100.
    pub fn wait_ms(&self, now: u64) -> u64 {
        self.protocol.seat.keys.input.wait_ms(now)
    }

    /// The first free dynamic id, given to one of the consumer's own
    /// objects.
    pub fn allocate(&mut self, tag: T) -> Result<u32> {
        self.allocate_kind(Kind::App(tag))
    }

    fn allocate_kind(&mut self, kind: Kind<T>) -> Result<u32> {
        self.protocol.objects.allocate(kind).map_err(event_error)
    }

    /// What the slot `id` holds.
    pub fn kind(&self, id: u32) -> Result<Kind<T>> {
        self.protocol
            .objects
            .get(id)
            .ok_or_else(|| event_error("unknown Wayland object"))
    }

    /// Re-tags one of the consumer's own objects, typically as retired
    /// once its destroy request went out; a slot the client owns, or a
    /// free one, is refused, so a consumer cannot free or fix a slot.
    pub fn set_tag(&mut self, id: u32, tag: T) -> Result<()> {
        self.protocol.objects.set_tag(id, tag).map_err(event_error)
    }

    /// The id and version of the lowest-numbered global called `name`
    /// offering at least `minimum`; `bind` selects the same one.
    pub fn find_global(&self, name: &str, minimum: u32) -> Option<(u32, u32)> {
        self.protocol.globals.find(name, minimum)
    }

    pub fn global_name(&self, id: u32) -> Option<&str> {
        self.protocol.globals.name(id)
    }

    /// Every advertised global as `(interface, version)`, in registry-name
    /// order (a server names them as it announces them), whether or not the
    /// client bound it. For a consumer that must assert the compositor
    /// advertised an exact global set, which `find_global` cannot express:
    /// it finds one by name at a minimum version and sees neither an extra
    /// global nor an unexpected version. td-portal's private registry check
    /// is the one caller.
    pub fn globals(&self) -> impl Iterator<Item = (&str, u32)> + '_ {
        self.protocol.globals.advertised()
    }

    /// The bound globals whose removal is fatal unless the consumer
    /// recovers.
    pub fn required(&self) -> &[u32] {
        self.protocol.globals.required()
    }

    pub fn is_required(&self, id: u32) -> bool {
        self.required().contains(&id)
    }

    /// Drops a removed required global after the consumer released what it
    /// bound through it.
    pub fn forget_global(&mut self, id: u32) {
        self.protocol.globals.remove(id);
    }

    /// Binds the lowest-numbered global called `name` offering at least
    /// `version` as `id`, and marks it required.
    pub fn bind(&mut self, name: &str, version: u32, id: u32) -> Result<()> {
        self.protocol
            .globals
            .bind_in(&EVENT_STORAGE, name, version, id, |request| {
                Stream(&mut self.connection).request(request)
            })
    }

    /// Opt into wl_surface's preferred integer buffer scale when available.
    /// Call before the initial registry roundtrip.
    pub fn request_buffer_scale(&mut self) {
        self.protocol.surface.prefer_buffer_scale = true;
    }
    pub fn preferred_buffer_scale(&self) -> u32 {
        self.protocol.surface.buffer_scale()
    }

    /// Asks for the primary selection beside the clipboard. Called before
    /// the initial roundtrip ends, it binds the primary-selection manager
    /// under the clipboard's rules; its outcomes are `Handled::Primary`.
    /// Called after, it does nothing: a manager is bound only then.
    pub fn want_primary(&mut self) {
        self.protocol.globals.want_primary();
    }

    /// Whether a clipboard is available: a live data device on the seat.
    pub fn clipboard(&self) -> bool {
        self.live(Board::Clipboard)
    }

    /// Whether a primary selection is available: a live primary-selection
    /// device on the seat, only after `want_primary`.
    pub fn primary(&self) -> bool {
        self.live(Board::Primary)
    }

    fn live(&self, board: Board) -> bool {
        self.protocol
            .seat
            .selections
            .active_manager(board)
            .is_some()
    }

    /// The seat's selection: the server offer to receive from, kept while
    /// focus lasts, or nothing.
    pub fn selection(&self) -> Option<u32> {
        self.protocol
            .seat
            .selections
            .offers(Board::Clipboard)?
            .selection()
    }

    /// The selection's supported text MIME in the spelling it was
    /// announced with, the explicit UTF-8 one preferred; none when the
    /// selection announced neither.
    pub fn selection_mime(&self) -> Option<&str> {
        self.mime(Board::Clipboard)
    }

    /// The same for the primary selection.
    pub fn primary_mime(&self) -> Option<&str> {
        self.mime(Board::Primary)
    }

    /// The selection's supported picture MIME in the spelling it was
    /// announced with, PNG preferred; none when it announced neither.
    pub fn selection_image_mime(&self) -> Option<&str> {
        self.protocol
            .seat
            .selections
            .offers(Board::Clipboard)?
            .selected()
            .and_then(Offer::image_mime)
    }

    fn mime(&self, board: Board) -> Option<&str> {
        self.protocol
            .seat
            .selections
            .offers(board)?
            .selected()
            .and_then(Offer::mime)
    }

    /// The live source, whose text the consumer keeps, until `Cancelled`
    /// or the next `offer_selection`.
    pub fn source(&self) -> Option<u32> {
        self.protocol.seat.selections.source(Board::Clipboard)
    }

    /// The primary selection's live source, until `Cancelled` or the next
    /// `offer_primary`.
    pub fn primary_source(&self) -> Option<u32> {
        self.protocol.seat.selections.source(Board::Primary)
    }

    /// Asks the selection's offer for its text over `endpoint`, the
    /// producer side of a socket pair the consumer reads from; the
    /// request names the selection's preferred MIME.
    pub fn receive(&mut self, endpoint: &File) -> Result<()> {
        self.receive_text(Board::Clipboard, endpoint)
    }

    /// The same from the primary selection's offer.
    pub fn receive_primary(&mut self, endpoint: &File) -> Result<()> {
        self.receive_text(Board::Primary, endpoint)
    }

    /// Asks the selection's offer for its picture, in its preferred
    /// picture MIME, over `endpoint`; the MIME asked for.
    pub fn receive_image(&mut self, endpoint: &File) -> Result<String> {
        let board = Board::Clipboard;
        let (bytes, mime) =
            board.image_request_in(&EVENT_STORAGE, self.protocol.seat.selections.offers(board))?;
        self.connection.send_encoded(&bytes, Some(endpoint))?;
        Ok(mime)
    }

    fn receive_text(&mut self, board: Board, endpoint: &File) -> Result<()> {
        let bytes =
            board.text_request_in(&EVENT_STORAGE, self.protocol.seat.selections.offers(board))?;
        self.connection.send_encoded(&bytes, Some(endpoint))
    }

    /// Offers text on the clipboard: a fresh source advertising both text
    /// MIMEs becomes the seat's selection at `serial`, and the previous
    /// source is destroyed. The text is the consumer's, keyed to the
    /// returned id and written when `Send` asks for it.
    pub fn offer_selection(&mut self, serial: u32) -> Result<u32> {
        self.offer(Board::Clipboard, serial)
    }

    /// The same on the primary selection.
    pub fn offer_primary(&mut self, serial: u32) -> Result<u32> {
        self.offer(Board::Primary, serial)
    }

    fn offer(&mut self, board: Board, serial: u32) -> Result<u32> {
        self.protocol.seat.selections.publish_in(
            &EVENT_STORAGE,
            &mut self.protocol.objects,
            board,
            serial,
            |request| self.connection.send_encoded(request, None),
        )
    }

    /// Destroys the clipboard's live source, whose destruction clears the
    /// seat's selection if it still names it; unlike setting one, this
    /// needs no serial, so a timer may withdraw. Whether there was a live
    /// source. The primary selection has none: the widget window never
    /// offers it.
    pub fn withdraw_selection(&mut self) -> Result<bool> {
        self.protocol.seat.selections.withdraw_in(
            &EVENT_STORAGE,
            &mut self.protocol.objects,
            Board::Clipboard,
            |id, opcode, words| self.connection.words(id, opcode, words),
        )
    }

    pub fn set_title(&mut self, title: &str) -> Result<()> {
        Stream(&mut self.connection).request(Request::Title(title))
    }

    pub fn set_app_id(&mut self, app_id: &str) -> Result<()> {
        Stream(&mut self.connection).request(Request::AppId(app_id))
    }

    /// Commits the surface's pending state.
    pub fn commit(&mut self) -> Result<()> {
        Presentation::commit(|id, op, words| self.connection.words(id, op, words))
    }

    /// Acknowledges a configure after its size was applied.
    pub fn acknowledge(&mut self, serial: u32) -> Result<()> {
        self.protocol
            .frames
            .presentation
            .acknowledge(serial, |id, op, words| self.connection.words(id, op, words))
    }

    /// Past the initial roundtrip.
    pub fn bound(&self) -> bool {
        self.protocol.globals.bound()
    }

    /// Whether the last applied toplevel configure carried the `activated`
    /// state: the window is the one the compositor directs input to.
    pub fn activated(&self) -> bool {
        self.protocol.surface.activated()
    }

    /// The buffer the last `present` attached, until another replaces it.
    pub fn presented(&self) -> Option<u32> {
        self.protocol.frames.presentation.presented
    }

    /// At least one configure was acknowledged.
    pub fn configured(&self) -> bool {
        self.protocol.frames.presentation.configured
    }

    /// Test support, public because a consumer's tests are another crate:
    /// back to the state before the first configure was acknowledged, so a
    /// consumer's tests can check what it refuses until then.
    #[doc(hidden)]
    pub fn unconfigure(&mut self) {
        self.protocol.frames.presentation.configured = false;
    }

    /// `run` returns once this is set.
    pub fn closed(&self) -> bool {
        self.protocol.frames.presentation.closed
    }

    /// Ends the window. A buffer a scrub left for its release is zeroed
    /// now: no release will come, and the window no longer shows it.
    pub fn close(&mut self) {
        let _ = self.protocol.frames.close(zero);
    }

    /// The outstanding frame callback, if a presented frame awaits it.
    pub fn frame_callback(&self) -> Option<u32> {
        self.protocol.frames.presentation.callback
    }

    /// Opt in after Bound. Supply the dev_t of the client's verified
    /// render node and, if known, the primary node of the same GPU.
    /// A successful bind still needs a complete set of matching feedback.
    pub fn bind_dmabuf(&mut self, render: u64, primary: Option<u64>) -> Result<bool> {
        if !self.protocol.globals.bound() || self.dmabuf.is_some() || self.closed() {
            return Ok(false);
        }
        let Some((global, _)) = self.find_global(dmabuf::INTERFACE, dmabuf::VERSION) else {
            return Ok(false);
        };
        let manager = self.allocate_kind(Kind::DmabufManager)?;
        let feedback = self.allocate_kind(Kind::DmabufFeedback)?;
        // Optional globals do not join the list required by the connection.
        Stream(&mut self.connection).request(Request::Bind {
            global,
            name: dmabuf::INTERFACE,
            version: dmabuf::VERSION,
            id: manager,
        })?;
        self.words(manager, 2, &[feedback])?;
        self.dmabuf = Some(Dmabuf {
            global,
            manager,
            feedback,
            render,
            primary,
            formats: dmabuf::Feedback::default(),
            disabled: false,
        });
        Ok(true)
    }

    pub fn dmabuf_enabled(&self) -> bool {
        self.dmabuf.as_ref().is_some_and(Dmabuf::enabled)
    }

    /// Keep each backing object associated with its slot through release.
    pub fn dmabufs(&self) -> &[DmabufSlot; BUFFERS] {
        self.protocol.dmabufs()
    }

    /// Start asynchronous import of a dedicated linear XRGB8888 DMA-BUF.
    /// The caller owns the GPU, its files and completion checks. A true
    /// result queues the request. Inspect the slot after event dispatch.
    pub fn import_dmabuf(
        &mut self,
        index: usize,
        extent: (usize, usize),
        stride: usize,
        file: &File,
    ) -> Result<bool> {
        let Some(binding) = self.dmabuf.as_ref().filter(|b| b.enabled()) else {
            return Ok(false);
        };
        let Ok(surface) = td_draw::Surface::new(extent.0, extent.1, Default::default()) else {
            return Ok(false);
        };
        let Some(bytes) = file
            .metadata()
            .ok()
            .and_then(|m| usize::try_from(m.len()).ok())
        else {
            return Ok(false);
        };
        let Some(image) = dmabuf::Image::new(surface, stride, bytes, file) else {
            return Ok(false);
        };
        self.protocol.import_dmabuf_in(
            &EVENT_STORAGE,
            index,
            binding.manager,
            &binding.formats,
            image,
            |id, op, words, right| {
                self.connection
                    .words_with(&EVENT_STORAGE, id, op, words, right)
            },
        )
    }

    /// Pending and busy images stay live even if support is withdrawn.
    pub fn discard_dmabuf(&mut self, index: usize) -> Result<bool> {
        self.protocol
            .discard_dmabuf(index, |id, op, words| self.connection.words(id, op, words))
    }

    /// Submit only after the rendering fence has completed. The callback
    /// and release are independent, just as for shared memory.
    /// Describe the frame only when the original binding is usable.
    /// Supply pixel rows changed since the last surface commit, or None
    /// for the entire image. Always render a complete image.
    pub fn present_dmabuf(
        &mut self,
        index: usize,
        extent: (usize, usize),
        geometry: (usize, usize),
        bands: Option<&[std::ops::Range<usize>]>,
        tag: Option<T>,
        describe: impl FnOnce(&mut FrameText),
    ) -> Result<bool> {
        if !self.dmabuf_enabled()
            || !self.can_present()
            || !matches!(self.dmabufs().get(index), Some(DmabufSlot::Available { layout, .. }) if layout.extent() == extent)
        {
            return Ok(false);
        }
        let object = self.description_object(tag)?;
        let mut text = FrameText::default();
        let description = object.map(|id| {
            describe(&mut text);
            (id, &text)
        });
        self.protocol.present_dmabuf_in(
            &EVENT_STORAGE,
            index,
            extent,
            geometry,
            bands,
            description,
            &mut PoolOutput {
                diagnostics: &self.pool_diagnostics,
                operation: "submit Wayland DMA-BUF",
                connection: &mut self.connection,
                retry: &mut self.frame_retry,
                directory: &self.temporary,
            },
        )
    }

    pub fn buffers(&self) -> &[Buffer] {
        self.protocol.frames.buffers()
    }

    /// The bytes of the last painted frame, empty after a DMA-BUF commit.
    pub fn pixels(&self) -> &[u8] {
        self.protocol.frames.pixels()
    }

    /// The cursor surface and buffer ids once the pointer image exists.
    pub fn cursor(&self) -> Option<(u32, u32)> {
        self.protocol.cursor_image.as_ref().map(CursorImage::ids)
    }

    /// Keep an already mapped session alive when local frame storage fills.
    pub fn retry_live_pool_writes(&mut self) {
        self.protocol.frames.presentation.retry_live_pools = true;
    }

    pub(crate) fn frame_deferred(&self) -> bool {
        self.frame_retry.timer.pending()
    }

    /// Sets the pointer image at the pointer's enter serial, building the
    /// one immutable ARGB pool on the first call. Nothing happens until
    /// the pointer is inside and ARGB was advertised.
    fn show_cursor(&mut self) -> Result<()> {
        self.protocol.show_cursor_in(
            &EVENT_STORAGE,
            Instant::now,
            &mut PoolOutput {
                diagnostics: &self.pool_diagnostics,
                operation: "write Wayland cursor",
                connection: &mut self.connection,
                retry: &mut self.cursor_retry,
                directory: &self.temporary,
            },
        )
    }

    /// Whether `present` can submit now: configured, XRGB advertised, no
    /// frame callback outstanding, not closed.
    pub fn can_present(&self) -> bool {
        self.protocol
            .frames
            .presentation
            .ready(self.protocol.surface.xrgb, || {
                self.frame_retry.timer.due(Instant::now)
            })
    }

    /// Paints and submits one `width` by `height` XRGB frame when a buffer
    /// is free: a free buffer of that size is reused, otherwise a free one
    /// of another size is destroyed and replaced, and a new one is created
    /// while fewer than `BUFFERS` exist. Returns `false` without painting
    /// when nothing can be submitted, and refuses an extent the raster
    /// could not paint (a zero axis, an axis past `MAX_AXIS`, or more than
    /// `MAX_FRAME_BYTES`) before any request. The first submission clears
    /// the startup deadline.
    pub fn present(
        &mut self,
        width: usize,
        height: usize,
        paint: &mut dyn FnMut(&mut [u8]) -> Result<()>,
    ) -> Result<bool> {
        self.present_changed(width, height, &mut |pixels, _| {
            paint(pixels).map(|()| Changed::All)
        })
    }

    /// `present`, for a paint that can change only part of a frame. It is
    /// told whether the raster still holds the last frame it painted, at
    /// this extent, and answers which pixel rows it changed; a paint told
    /// it does not hold one must paint every pixel, and its answer is
    /// taken as `Changed::All`. The buffer's file is written only where
    /// rows changed since it last held a frame, and the commit damages only
    /// the rows this paint changed, or one row when it changed none.
    pub fn present_changed(
        &mut self,
        width: usize,
        height: usize,
        paint: &mut dyn FnMut(&mut [u8], bool) -> Result<Changed>,
    ) -> Result<bool> {
        self.present_geometry(width, height, (width, height), paint)
    }

    /// Present buffer pixels while advertising window geometry in surface
    /// coordinates. The caller sets the matching viewport or buffer scale.
    pub fn present_geometry(
        &mut self,
        width: usize,
        height: usize,
        geometry: (usize, usize),
        paint: &mut dyn FnMut(&mut [u8], bool) -> Result<Changed>,
    ) -> Result<bool> {
        self.present_frame(width, height, geometry, None, &mut |pixels, held, _| {
            paint(pixels, held)
        })
    }

    /// A description is requested only when the compositor supports it.
    pub fn present_described(
        &mut self,
        width: usize,
        height: usize,
        tag: Option<T>,
        paint: &mut DescribedPaint<'_>,
    ) -> Result<bool> {
        let enabled = self.description_object(tag)?;
        self.present_frame(width, height, (width, height), enabled, paint)
    }

    pub(crate) fn description_object(&mut self, tag: Option<T>) -> Result<Option<u32>> {
        self.protocol.globals.description_in(
            &EVENT_STORAGE,
            &mut self.protocol.objects,
            tag,
            |request| Stream(&mut self.connection).request(request),
        )
    }

    fn present_frame(
        &mut self,
        width: usize,
        height: usize,
        geometry: (usize, usize),
        object: Option<u32>,
        paint: &mut DescribedPaint<'_>,
    ) -> Result<bool> {
        self.protocol.frames.present_in(
            &EVENT_STORAGE,
            &mut self.protocol.objects,
            frames::FrameRequest {
                extent: (width, height),
                geometry,
                xrgb: self.protocol.surface.xrgb,
                description: object,
            },
            paint,
            &mut PoolOutput {
                diagnostics: &self.pool_diagnostics,
                operation: "write Wayland frame",
                connection: &mut self.connection,
                retry: &mut self.frame_retry,
                directory: &self.temporary,
            },
        )
    }

    /// Zero the CPU raster, its spare capacity and released SHM buffers
    /// now. Attached SHM buffers are zeroed on release. The renderer
    /// must clear or dispose of its own imported DMA-BUF images after
    /// release. Copies the compositor made of a frame are its own.
    pub fn scrub_frames(&mut self) -> Result<()> {
        self.protocol
            .frames
            .scrub(zero)
            .map_err(|e| e.into_message(&self.pool_diagnostics, &self.temporary))
    }

    /// Handles what is the client's in `message` and says what remains for
    /// the consumer: events for its own objects are its to dispatch. An
    /// event for an object the table does not know is an error. `now` is
    /// the consumer's clock, the millisecond its `tick` last saw, which
    /// retimes an armed repeat when the keyboard's timing changes.
    pub fn handle(&mut self, message: &Message, now: u64) -> Result<Handled> {
        // An unconsumed release can only belong to the previous event.
        let _ = self.take_release();
        if let Some(binding) = self
            .dmabuf
            .as_mut()
            .filter(|b| b.feedback == message.object)
        {
            binding.event(message, &mut Stream(&mut self.connection))?;
            return Ok(Handled::Done);
        }
        let delivery = self.protocol.handle_in(
            &EVENT_STORAGE,
            message,
            now,
            &mut Stream(&mut self.connection),
            |file, size| {
                zero(file, size)
                    .map_err(|e| e.into_message(&self.pool_diagnostics, &self.temporary))
            },
        )?;
        if let Handled::GlobalRemoved { id, .. } = &delivery.event {
            if let Some(binding) = self.dmabuf.as_mut().filter(|b| b.global == *id) {
                binding.disabled = true;
            }
        }
        if delivery.show_cursor {
            self.show_cursor()?;
        }
        Ok(delivery.event)
    }
}

fn keymap_io_error_in(admission: &dyn td_alloc::Reservations, error: std::io::Error) -> String {
    // Formatting the OS error itself may allocate its description.
    match error.raw_os_error() {
        Some(code) => diagnostic_in(
            admission,
            format_args!("keymap I/O failed (os error {code})"),
        ),
        None => diagnostic_in(
            admission,
            format_args!("keymap I/O failed ({:?})", error.kind()),
        ),
    }
}

/// The keymap consumer UNSAFE.md, td-ui records: the one right of a
/// `wl_keyboard.keymap`, read positionally from a regular file covering
/// its advertised extent and compiled whole.
fn read_keymap(fd: OwnedFd, format: u32, size: u32) -> Result<Keymap> {
    let file = File::from(fd);
    let io_error = |e| keymap_io_error_in(&EVENT_STORAGE, e);
    td_widgets::client::keymap_in(
        &EVENT_STORAGE,
        format,
        size,
        || {
            let metadata = file.metadata().map_err(io_error)?;
            Ok(metadata.is_file().then_some(metadata.len()))
        },
        // Positioned reads preserve the shared offset and report truncation.
        |bytes| file.read_exact_at(bytes, 0).map_err(io_error),
    )
}

/// What `run` drives: a program holding one `Client`.
pub trait App {
    type Tag: Tag;

    fn client(&mut self) -> &mut Client<Self::Tag>;

    /// Whether this event carries a right, for one of the consumer's own
    /// objects, that must have arrived before it is dispatched; the complete
    /// schema is checked here, before waiting. The client answers for its
    /// keymaps itself.
    fn needs_descriptor(&self, message: &Message) -> Result<bool>;

    /// The next event waits for its right. The client cancelled its repeat;
    /// a consumer's own timers that would fire meanwhile are cancelled here.
    fn descriptor_wait(&mut self);

    /// Before each event, with monotonic milliseconds since `run` began.
    fn tick(&mut self, now: u64) -> Result<()>;

    /// Every event: call `Client::handle` and act on its outcome.
    fn event(&mut self, message: Message) -> Result<()>;

    /// After the turn's events; `idle` when the queue drained with no event
    /// parked, so a repeat may fire.
    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()>;

    /// Paint through `Client::present` when there is something to show.
    fn draw(&mut self) -> Result<()>;
}

struct Driver<'a, A>(&'a mut A);

impl<A: App> Events for Driver<'_, A> {
    fn read(&mut self) -> Result<Option<Message>> {
        self.0.client().connection.take()
    }

    fn client_descriptor(&mut self, message: &Message) -> Result<bool> {
        self.0.client().needs_descriptor(message)
    }

    fn app_descriptor(&mut self, message: &Message) -> Result<bool> {
        self.0.needs_descriptor(message)
    }

    fn descriptors(&mut self) -> usize {
        self.0.client().descriptors()
    }

    fn cancel_repeat(&mut self) {
        self.0.client().cancel_repeat();
    }

    fn descriptor_wait(&mut self) {
        self.0.descriptor_wait();
    }

    fn tick(&mut self, now: u64) -> Result<()> {
        self.0.tick(now)
    }
    fn event(&mut self, message: Message) -> Result<()> {
        self.0.event(message)
    }
    fn closed(&mut self) -> bool {
        self.0.client().closed()
    }
}

impl<A: App> Turns for Driver<'_, A> {
    type Deadline = Instant;
    fn request(&mut self, id: u32, opcode: u16, words: &[u32]) -> Result<()> {
        self.0.client().connection.words(id, opcode, words)
    }
    fn begin(&mut self, budget: Duration, idle: Duration) -> Result<()> {
        self.0.client().connection.begin_turn(budget, idle)
    }
    fn end(&mut self, now: u64, idle: bool) -> Result<()> {
        self.0.end_turn(now, idle)
    }
    fn retry_cursor(&mut self) -> Result<()> {
        self.0.client().show_cursor()
    }
    fn draw(&mut self) -> Result<()> {
        self.0.draw()
    }
    fn retries(&mut self) -> [Retry<Instant>; 2] {
        let client = self.0.client();
        [client.frame_retry.timer, client.cursor_retry.timer]
    }
    fn wait(&mut self) -> Duration {
        self.0.client().connection.wait()
    }
    fn set_wait(&mut self, wait: Duration) {
        self.0.client().connection.set_wait(wait);
    }
    fn read_more(&mut self) -> Result<()> {
        self.0.client().connection.read_more()
    }
}

/// The turn loop: requests the registry and the initial sync under the
/// startup deadline, then until the client is closed dispatches at most
/// `MESSAGES_PER_TURN` events (parking one whose right has not arrived, for
/// at most the write deadline), ends the turn, draws, and waits for more.
/// Every turn starts from the transport's idle wait: what `end_turn` sets
/// decides the wait, and a parked event caps it by its remaining deadline.
pub fn run<A: App>(app: &mut A) -> Result<()> {
    let started = Instant::now();
    app.client()
        .connection
        .set_startup_deadline(Some(Instant::now() + INITIAL_DEADLINE));
    td_widgets::client::run_in(
        &EVENT_STORAGE,
        &mut Driver(app),
        WRITE_DEADLINE,
        IDLE_WAIT,
        || started.elapsed(),
        |d| d.checked_duration_since(Instant::now()),
    )
}

fn write_pixels(
    file: &File,
    pixels: &[u8],
    offset: u64,
    operation: &'static str,
) -> std::result::Result<(), PoolError> {
    file.write_all_at(pixels, offset)
        .map_err(|e| PoolError::Io(operation, pixels.len(), e))
}

/// Writes `size` zero bytes over a buffer's backing file.
fn zero(file: &File, size: usize) -> std::result::Result<(), PoolError> {
    frames::zero(size, |offset, bytes| {
        write_pixels(file, bytes, offset, "zero Wayland frame")
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::wayland::backing_file;
    #[test]
    fn full_frame_store_reports_directory_and_write_size() {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let error = write_pixels(&file, &[0; 32], 0, "write Wayland frame").unwrap_err();
        let mut storage = [0; 256];
        let mut sink = std::io::Cursor::new(storage.as_mut_slice());
        write!(sink, "{}", error.describe(std::path::Path::new("/frames"))).unwrap();
        let len = sink.position() as usize;
        let text = std::str::from_utf8(&storage[..len]).unwrap();
        assert!(text.contains("write Wayland frame (32 bytes) in /frames"));
        assert!(text.contains("os error 28"));
    }

    #[test]
    fn pool_error_text_spends_only_the_callers_allowance() {
        let directory = std::path::Path::new("/dev/null");
        let expected = backing_file(directory, 16).unwrap_err();
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut ordinary = Client::<Never>::new(stream, directory.to_owned()).unwrap();
        ordinary.protocol.surface.xrgb = true;
        ordinary.protocol.frames.presentation.configured = true;
        assert_eq!(
            ordinary.present(2, 2, &mut |_| Ok(())).unwrap_err(),
            expected
        );
        assert!(expected.contains("create Wayland pool (16 bytes) in /dev/null"));
        let mut completed = false;
        for attempts in 0..32 {
            let (stream, _peer) = UnixStream::pair().unwrap();
            let mut client: Client<Never> = Client::with_pool_diagnostics(
                stream,
                directory.to_owned(),
                td_alloc::Alloc::new(attempts),
            )
            .unwrap();
            client.protocol.surface.xrgb = true;
            client.protocol.frames.presentation.configured = true;
            let message = client.present(2, 2, &mut |_| Ok(())).unwrap_err();
            let direct =
                crate::wayland::backing_file_in(&td_alloc::Alloc::new(attempts), directory, 16)
                    .unwrap_err();
            assert_eq!(direct, message);
            assert!(client.buffers().is_empty());
            assert!(client.protocol.frames.presentation.presented.is_none());
            if !message.is_empty() {
                assert_eq!(message, expected);
                assert!(attempts > 0);
                assert_eq!(client.present(2, 2, &mut |_| Ok(())).unwrap_err(), "");
                completed = true;
                break;
            }
        }
        assert!(completed);
    }

    #[test]
    fn a_failed_immediate_scrub_is_retried_on_close_or_drop() {
        for explicit_close in [false, true] {
            let (stream, _peer) = UnixStream::pair().unwrap();
            let mut client = Client::<Never>::new(stream, std::env::temp_dir()).unwrap();
            client.protocol.surface.xrgb = true;
            client.protocol.frames.presentation.configured = true;
            for _ in 0..3 {
                assert!(client
                    .present(2, 2, &mut |pixels| {
                        pixels.fill(9);
                        Ok(())
                    })
                    .unwrap());
                let done = Message {
                    object: client.frame_callback().unwrap(),
                    opcode: 0,
                    payload: 0u32.to_ne_bytes().to_vec(),
                };
                client.handle(&done, 0).unwrap();
            }
            for index in 0..2 {
                let release = Message {
                    object: client.buffers()[index].id(),
                    opcode: 0,
                    payload: Vec::new(),
                };
                client.handle(&release, 0).unwrap();
            }
            let full = std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap();
            let original =
                std::mem::replace(&mut client.protocol.frames.buffers_mut()[0].file, full);
            assert!(client.scrub_frames().is_err());
            client.protocol.frames.buffers_mut()[0].file = original;
            let pixels = |b: &Buffer| {
                let mut pixels = [9; 16];
                b.file.read_exact_at(&mut pixels, 0).unwrap();
                pixels
            };
            assert_eq!(pixels(&client.buffers()[1]), [0; 16]);
            assert_eq!(pixels(&client.buffers()[2]), [9; 16]);
            let attached = client.buffers()[2].file.try_clone().unwrap();
            if explicit_close {
                client.close();
                for buffer in client.buffers() {
                    assert_eq!(pixels(buffer), [0; 16]);
                }
            }
            drop(client);
            let mut remaining = [9; 16];
            attached.read_exact_at(&mut remaining, 0).unwrap();
            assert_eq!(remaining, [0; 16]);
        }
    }

    #[test]
    fn pool_diagnostics_cover_cursor_and_both_scrub_paths() {
        let directory = std::path::Path::new("/dev/null");
        for attempts in [0, 32] {
            let (stream, _peer) = UnixStream::pair().unwrap();
            let mut client = Client::<Never>::with_pool_diagnostics(
                stream,
                std::env::temp_dir(),
                td_alloc::Alloc::new(attempts),
            )
            .unwrap();
            client.protocol.surface.xrgb = true;
            client.protocol.frames.presentation.configured = true;
            assert!(client.present(2, 2, &mut |_| Ok(())).unwrap());
            client.temporary = directory.to_owned();
            client.protocol.seat.pointer = Some(client.allocate_kind(Kind::Pointer).unwrap());
            client.protocol.seat.enter = Some(1);
            client.protocol.surface.argb = true;
            {
                let cursor = client.show_cursor().unwrap_err();
                assert_eq!(cursor.contains("create Wayland pool"), attempts > 0);
                let buffer = &mut client.protocol.frames.buffers_mut()[0];
                buffer.file = std::fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap();
                let release = Message {
                    object: buffer.id(),
                    opcode: 0,
                    payload: Vec::new(),
                };
                client.scrub_frames().unwrap();
                let released = client.handle(&release, 0).err().unwrap();
                let immediate = client.scrub_frames().unwrap_err();
                assert_eq!(immediate, released);
                assert_eq!(
                    immediate.contains("zero Wayland frame (16 bytes)"),
                    attempts > 0
                );
                client.pool_diagnostics = td_alloc::Alloc::new(1);
                client.close();
                assert!(!client.protocol.frames.buffers_mut()[0].state().available());
                assert!(td_alloc::Reservations::admit_allocation(&client.pool_diagnostics).is_ok());
            }
        }
    }

    #[test]
    fn unlink_and_static_pool_errors_respect_the_allowance() {
        let path = std::path::Path::new("/dev/null");
        for attempts in [0, 32] {
            let admission = td_alloc::Alloc::new(attempts);
            {
                let unlink = PoolError::Unlink(
                    path.to_owned(),
                    File::open(path).unwrap(),
                    std::io::Error::from_raw_os_error(28),
                )
                .into_message(&admission, path);
                assert_eq!(unlink.contains("unlink pool /dev/null"), attempts > 0);
                let other = PoolError::Other("counter exhausted").into_message(&admission, path);
                assert_eq!(
                    other,
                    if attempts == 0 {
                        ""
                    } else {
                        "counter exhausted"
                    }
                );
            }
        }
    }

    #[test]
    fn a_full_live_frame_retries_the_latest_model_with_full_damage() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut client: Client<Never> =
            Client::with_pool_diagnostics(stream, std::env::temp_dir(), td_alloc::Alloc::new(0))
                .unwrap();
        client.retry_live_pool_writes();
        client.protocol.surface.xrgb = true;
        client.protocol.frames.presentation.configured = true;
        assert!(client
            .present(2, 2, &mut |p| {
                p.fill(1);
                Ok(())
            })
            .unwrap());
        let original = client.presented();
        client.protocol.frames.presentation.callback = None;
        assert!(client.protocol.frames.buffers_mut()[0]
            .frame
            .state_mut()
            .release(|| Ok::<_, ()>(()))
            .unwrap());
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let file = std::mem::replace(&mut client.protocol.frames.buffers_mut()[0].file, full);
        client.pool_diagnostics = td_alloc::Alloc::new(1);
        assert!(!{
            client.present(2, 2, &mut |p| {
                p.fill(2);
                Ok(())
            })
        }
        .unwrap());
        assert!(td_alloc::Reservations::admit_allocation(&client.pool_diagnostics).is_ok());
        assert_eq!(client.presented(), original);
        assert!(client.protocol.frames.presentation.callback.is_none());
        assert!(!client.can_present());
        assert!(client.protocol.frames.buffers_mut()[0]
            .state()
            .held()
            .is_none());
        client.protocol.frames.buffers_mut()[0].file = file;
        client.frame_retry.timer.defer(|_| Instant::now());
        assert!(client
            .present_changed(2, 2, &mut |p, held| {
                assert!(!held);
                p.fill(3);
                Ok(Changed::Rows(Vec::new()))
            })
            .unwrap());
        let mut contents = [0; 16];
        client.protocol.frames.buffers_mut()[0]
            .file
            .read_exact_at(&mut contents, 0)
            .unwrap();
        assert_eq!(contents, [3; 16]);
        assert!(!client.frame_retry.timer.pending());
    }

    #[test]
    fn widget_actions_resume_at_the_recovered_frames_callback() {
        use crate::raster::{Raster, Surface};
        use crate::window::{Clipboard, Flow, Handler, Input, PointerPhase, Window};

        #[derive(Default)]
        struct Presses(usize);
        impl Handler for Presses {
            fn retry_live_pool_writes(&self) -> bool {
                true
            }
            fn app_id(&self) -> &str {
                "test"
            }
            fn title(&self) -> &str {
                "test"
            }
            fn poll(&mut self, _: u64) -> Flow {
                Flow::Continue
            }
            fn wait_ms(&self, _: u64) -> u64 {
                100
            }
            fn input(&mut self, input: Input<'_>, _: &mut dyn Clipboard) -> Flow {
                if matches!(
                    input,
                    Input::Pointer {
                        phase: PointerPhase::Press,
                        ..
                    }
                ) {
                    self.0 += 1;
                }
                Flow::Continue
            }
            fn needs_redraw(&self) -> bool {
                true
            }
            fn paint(&mut self, _: &mut Raster<'_, '_>, _: Surface) -> Result<()> {
                Ok(())
            }
        }
        fn message(object: u32, opcode: u16, words: &[u32]) -> Message {
            Message {
                object,
                opcode,
                payload: words.iter().flat_map(|w| w.to_ne_bytes()).collect(),
            }
        }

        let mut handler = Presses::default();
        let (socket, _peer) = UnixStream::pair().unwrap();
        let mut w = Window::new(&mut handler, socket, std::env::temp_dir()).unwrap();
        w.client().protocol.frames.presentation.configured = true;
        w.client().protocol.surface.xrgb = true;
        let pointer = w.client().allocate_kind(Kind::Pointer).unwrap();
        w.client().protocol.seat.pointer = Some(pointer);
        w.event(message(pointer, 0, &[1, SURFACE, 0, 0])).unwrap();
        let press = || message(pointer, 3, &[2, 0, 0x110, 1]);
        w.draw().unwrap();
        let callback = w.client().frame_callback().unwrap();
        w.event(message(callback, 0, &[0])).unwrap();
        let id = w.client().buffers()[0].id();
        w.event(message(id, 0, &[])).unwrap();
        let full = File::options().write(true).open("/dev/full").unwrap();
        let original =
            std::mem::replace(&mut w.client().protocol.frames.buffers_mut()[0].file, full);
        w.draw().unwrap();
        assert!(w.client().frame_deferred());
        w.event(press()).unwrap();
        assert_eq!(w.handler().0, 0);
        w.client().protocol.frames.buffers_mut()[0].file = original;
        w.client().frame_retry.timer.defer(|_| Instant::now());
        w.draw().unwrap();
        w.event(press()).unwrap();
        assert_eq!(w.handler().0, 0, "a queued press preceded the callback");
        let callback = w.client().frame_callback().unwrap();
        w.event(message(callback, 0, &[0])).unwrap();
        w.event(press()).unwrap();
        assert_eq!(w.handler().0, 1);
    }

    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn desktop_text_precedes_its_own_commit_only_when_advertised() {
        use crate::window::Object;
        use std::fmt::Write as _;
        for (offered, empty) in [(false, false), (true, true), (true, false)] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let mut client: Client<Object> = Client::new(stream, std::env::temp_dir()).unwrap();
            client.protocol.surface.xrgb = true;
            client.protocol.frames.presentation.configured = true;
            if offered {
                let mut body = Builder::new();
                body.u32(13);
                body.string("td_visible_text_v1").unwrap();
                body.u32(1);
                let mut bytes = body.message(REGISTRY, 0).unwrap();
                client
                    .handle(&crate::wire::take(&mut bytes).unwrap().unwrap(), 0)
                    .unwrap();
            }
            assert!(client
                .present_described(4, 4, Some(Object::VisibleText), &mut |_, _, text| {
                    if let Some(text) = text {
                        text.write_str("abandoned").unwrap();
                    }
                    Err("paint failed".into())
                })
                .is_err());
            assert!(client
                .present_described(4, 4, Some(Object::VisibleText), &mut |pixels, _, text| {
                    pixels.fill(1);
                    assert_eq!(text.is_some(), offered);
                    if let Some(text) = text.filter(|_| !empty) {
                        assert!(text.write_str(&"終".repeat(2000)).is_err());
                        assert_eq!(text.as_str().len(), 4095);
                    }
                    Ok(Changed::All)
                })
                .unwrap());

            if offered {
                let mut body = Builder::new();
                body.u32(13);
                let mut message = body.message(REGISTRY, 1).unwrap();
                assert!(matches!(
                    client
                        .handle(&crate::wire::take(&mut message).unwrap().unwrap(), 0)
                        .unwrap(),
                    Handled::GlobalRemoved {
                        required: false,
                        ..
                    }
                ));
                client.protocol.frames.presentation.callback = None;
                assert!(client
                    .present_described(4, 4, Some(Object::VisibleText), &mut |pixels, _, text| {
                        assert!(text.is_none());
                        pixels.fill(2);
                        Ok(Changed::All)
                    })
                    .unwrap());
            }
            drop(client);
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).unwrap();
            let mut requests = Vec::new();
            while let Some(m) = crate::wire::take(&mut bytes).unwrap() {
                requests.push(m);
            }
            let commit = requests.last().unwrap();
            assert_eq!((commit.object, commit.opcode), (SURFACE, 6));
            let id = requests
                .iter()
                .find(|r| r.object == REGISTRY && r.opcode == 0)
                .map(|r| {
                    let mut args = crate::wire::Cursor::new(&r.payload);
                    assert_eq!(args.u32().unwrap(), 13);
                    assert_eq!(args.string_ref().unwrap(), "td_visible_text_v1");
                    assert_eq!(args.u32().unwrap(), 1);
                    let id = args.u32().unwrap();
                    args.finish().unwrap();
                    id
                });
            assert_eq!(id.is_some(), offered);
            if let Some(id) = id {
                assert_eq!(
                    requests.iter().filter(|m| m.object == id).count(),
                    usize::from(!empty)
                );
                if empty {
                    continue;
                }
                let index = requests.iter().position(|m| m.object == id).unwrap();
                assert_eq!(
                    (requests[index + 1].object, requests[index + 1].opcode),
                    (SURFACE, 6)
                );
                let text = &requests[index];
                assert_eq!((text.object, text.opcode), (id, 0));
                let mut args = crate::wire::Cursor::new(&text.payload);
                assert_eq!(args.u32().unwrap(), SURFACE);
                assert_eq!(args.string().unwrap(), "終".repeat(1365));
                args.finish().unwrap();
            }
        }
    }

    #[test]
    fn globals_reports_every_advertised_global_in_registry_order() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut client: Client<Never> = Client::new(stream, std::env::temp_dir()).unwrap();
        // Announce out of name order; the accessor yields name order, so an
        // exact-registry check sees the server's announcement sequence.
        for (name, interface, version) in [
            (20u32, "wl_shm", 1u32),
            (10, "wl_compositor", 4),
            (30, "td_portal_manager_v1", 1),
        ] {
            let mut body = Builder::new();
            body.u32(name);
            body.string(interface).unwrap();
            body.u32(version);
            let mut bytes = body.message(REGISTRY, 0).unwrap();
            let message = crate::wire::take(&mut bytes).unwrap().unwrap();
            assert!(matches!(client.handle(&message, 0).unwrap(), Handled::Done));
        }
        let advertised: Vec<(&str, u32)> = client.globals().collect();
        assert_eq!(
            advertised,
            [
                ("wl_compositor", 4),
                ("wl_shm", 1),
                ("td_portal_manager_v1", 1)
            ]
        );
        // Removing an unbound global drops it from the view.
        let mut body = Builder::new();
        body.u32(20);
        let mut bytes = body.message(REGISTRY, 1).unwrap();
        let message = crate::wire::take(&mut bytes).unwrap().unwrap();
        assert!(matches!(
            client.handle(&message, 0).unwrap(),
            Handled::GlobalRemoved {
                required: false,
                ..
            }
        ));
        let advertised: Vec<(&str, u32)> = client.globals().collect();
        assert_eq!(
            advertised,
            [("wl_compositor", 4), ("td_portal_manager_v1", 1)]
        );
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Never {}
    impl Tag for Never {
        fn retired(self) -> bool {
            match self {}
        }
    }

    #[test]
    fn keymap_io_diagnostics_admit_only_the_code_or_kind() {
        let os = || std::io::Error::from_raw_os_error(9);
        let short = || std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        let no = td_alloc::Alloc::new(0);
        assert_eq!(keymap_io_error_in(&no, os()), "");
        assert_eq!(keymap_io_error_in(&no, short()), "");
        assert_eq!(
            keymap_io_error_in(&EVENT_STORAGE, os()),
            "keymap I/O failed (os error 9)"
        );
        assert_eq!(
            keymap_io_error_in(&EVENT_STORAGE, short()),
            "keymap I/O failed (UnexpectedEof)"
        );
    }

    #[test]
    fn keymap_reads_do_not_move_shared_offsets_and_refuse_bad_sources() {
        let source = include_str!("../tests/fixtures/us.xkb");
        let mut file = backing_file(&std::env::temp_dir(), source.len() + 1).unwrap();
        file.write_all_at(source.as_bytes(), 0).unwrap();
        file.seek(SeekFrom::Start(9)).unwrap();
        let size = file.metadata().unwrap().len() as u32;
        for _ in 0..2 {
            assert!(read_keymap(file.try_clone().unwrap().into(), 1, size).is_ok());
            assert_eq!(file.stream_position().unwrap(), 9);
        }
        for (format, size) in [
            (0, size),
            (1, 0),
            (1, 1024 * 1024 + 1),
            (1, size + 1),
            (1, size - 1),
        ] {
            assert!(read_keymap(file.try_clone().unwrap().into(), format, size).is_err());
        }
        let (mut a, b) = UnixStream::pair().unwrap();
        assert!(read_keymap(b.into(), 1, 1)
            .unwrap_err()
            .contains("regular file"));
        assert_eq!(a.read(&mut [0]).unwrap(), 0);
        file.write_all_at(b"\0", 100).unwrap();
        assert!(read_keymap(file.into(), 1, size).is_err());
    }
}
