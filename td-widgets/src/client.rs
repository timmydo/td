//! Wayland objects, registry, frame slots, configure and keyboard events.

use crate::clipboard::ClipboardEvent;
use crate::data::{Board, SourceAction};
use crate::present::{CursorImage, Presentation};
use crate::wire::{Cursor, Message};
use core::time::Duration;
use td_keyboard::{
    keyboard::{Held, Keymap, Modifiers, Stroke},
    repeat::{Input, MAX_DOWN},
};
use td_std::{string::String, vec::Vec};

/// Events processed before the turn checks redraw and close again.
pub const MESSAGES_PER_TURN: usize = 256;

/// The front event keeps its place and original deadline while the
/// stream supplies a missing descriptor. No later event may overtake it.
#[derive(Debug, Default)]
pub struct Dispatch {
    front: Option<(Message, Duration)>,
    processed: usize,
}

/// The next transport wait and whether the turn can block on input.
#[derive(Debug, PartialEq, Eq)]
pub struct TurnWait {
    pub wait: Duration,
    pub read: bool,
}

/// Host transport and consumer operations for the ordered event queue.
pub trait Events {
    fn read(&mut self) -> Result<Option<Message>, String>;
    fn client_descriptor(&mut self, message: &Message) -> Result<bool, String>;
    fn app_descriptor(&mut self, message: &Message) -> Result<bool, String>;
    fn descriptors(&mut self) -> usize;
    fn cancel_repeat(&mut self);
    fn descriptor_wait(&mut self);
    fn tick(&mut self, now: u64) -> Result<(), String>;
    fn event(&mut self, message: Message) -> Result<(), String>;
    fn closed(&mut self) -> bool;
}

/// Operations that can touch the transport, clock or application state.
pub trait Turns: Events {
    type Deadline: Copy + Ord;
    fn request(&mut self, id: u32, opcode: u16, words: &[u32]) -> Result<(), String>;
    fn begin(&mut self, budget: Duration, idle: Duration) -> Result<(), String>;
    fn end(&mut self, now: u64, idle: bool) -> Result<(), String>;
    fn retry_cursor(&mut self) -> Result<(), String>;
    fn draw(&mut self) -> Result<(), String>;
    fn retries(&mut self) -> [crate::present::Retry<Self::Deadline>; 2];
    fn wait(&mut self) -> Duration;
    fn set_wait(&mut self, wait: Duration);
    fn read_more(&mut self) -> Result<(), String>;
}

/// Start the registry roundtrip under the host's startup deadline, then
/// give each turn a fresh idle wait. Only a drained turn can fire repeats.
pub fn run_in<D: Turns>(
    admission: &dyn td_alloc::Reservations,
    driver: &mut D,
    timeout: Duration,
    idle: Duration,
    mut elapsed: impl FnMut() -> Duration,
    mut remaining: impl FnMut(D::Deadline) -> Option<Duration>,
) -> Result<(), String> {
    let mut dispatch = Dispatch::default();
    driver.request(DISPLAY, 1, &[REGISTRY])?;
    driver.request(DISPLAY, 0, &[SYNC])?;
    while !driver.closed() {
        driver.begin(timeout, idle)?;
        dispatch.drain_in(admission, driver, &mut elapsed, timeout)?;
        driver.end(millis_in(admission, elapsed())?, dispatch.idle())?;
        let [_, cursor] = driver.retries();
        if cursor.pending() {
            driver.retry_cursor()?;
        }
        driver.draw()?;
        let next = dispatch
            .finish_turn(
                driver.closed(),
                driver.wait(),
                idle,
                driver.retries(),
                &mut remaining,
                &mut elapsed,
            )
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        driver.set_wait(next.wait);
        if next.read {
            driver.read_more()?;
        }
    }
    Ok(())
}

fn millis_in(admission: &dyn td_alloc::Reservations, elapsed: Duration) -> Result<u64, String> {
    u64::try_from(elapsed.as_millis())
        .map_err(|e| td_alloc::format_in(admission, format_args!("{e}")).unwrap_or_default())
}

impl Dispatch {
    /// Keep a descriptor-bearing event parked until its right arrives.
    /// Recheck the deadline after the consumer's schema check.
    pub fn drain_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        events: &mut impl Events,
        mut elapsed: impl FnMut() -> Duration,
        timeout: Duration,
    ) -> Result<(), String> {
        let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
        self.begin_turn();
        while let Some(message) = self.front(admission, || events.read(), &mut elapsed, timeout)? {
            let required = events.client_descriptor(message)? || events.app_descriptor(message)?;
            if required && events.descriptors() == 0 {
                self.remaining(elapsed()).map_err(error)?;
                events.cancel_repeat();
                events.descriptor_wait();
                break;
            }
            let message = self.take().ok_or_else(|| error("missing Wayland event"))?;
            events.tick(millis_in(admission, elapsed())?)?;
            events.event(message)?;
            if events.closed() {
                break;
            }
        }
        Ok(())
    }

    /// Recheck a parked event after drawing, only if we will read.
    pub fn finish_turn<D: Copy + Ord>(
        &self,
        closed: bool,
        mut wait: Duration,
        idle: Duration,
        retries: [crate::present::Retry<D>; 2],
        mut remaining: impl FnMut(D) -> Option<Duration>,
        elapsed: impl FnOnce() -> Duration,
    ) -> Result<TurnWait, &'static str> {
        for timer in retries {
            wait = timer.cap_wait(wait, idle, &mut remaining);
        }
        let read = !closed && !self.full();
        if read {
            wait = self
                .remaining(elapsed())?
                .map_or(wait, |left| wait.min(left));
        }
        Ok(TurnWait { wait, read })
    }

    pub fn begin_turn(&mut self) {
        self.processed = 0;
    }

    pub fn full(&self) -> bool {
        self.processed >= MESSAGES_PER_TURN
    }

    pub fn idle(&self) -> bool {
        !self.full() && self.front.is_none()
    }

    pub fn remaining(&self, now: Duration) -> Result<Option<Duration>, &'static str> {
        let Some((_, deadline)) = &self.front else {
            return Ok(None);
        };
        deadline
            .checked_sub(now)
            .filter(|d| !d.is_zero())
            .map(Some)
            .ok_or("Wayland descriptor deadline")
    }

    /// Read only into an empty slot. Charge time after the transport
    /// returns a complete event, never renewing a parked event's budget.
    pub fn front(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        read: impl FnOnce() -> Result<Option<Message>, String>,
        elapsed: impl FnOnce() -> Duration,
        timeout: Duration,
    ) -> Result<Option<&Message>, String> {
        if self.full() {
            return Ok(None);
        }
        let diagnostic = |why: &str| td_alloc::string_in(admission, why).unwrap_or_default();
        if self.front.is_some() {
            self.remaining(elapsed()).map_err(diagnostic)?;
        } else if let Some(message) = read()? {
            let deadline = elapsed()
                .checked_add(timeout)
                .ok_or_else(|| diagnostic("Wayland descriptor deadline"))?;
            self.front = Some((message, deadline));
        }
        Ok(self.front.as_ref().map(|(message, _)| message))
    }

    /// Called only when the checked schema's descriptor is available
    /// or the event takes none.
    pub fn take(&mut self) -> Option<Message> {
        let (message, _) = self.front.take()?;
        self.processed += 1;
        Some(message)
    }
}

/// The fixed ids every consumer publishes in this order: the display and
/// registry the server owns, the initial sync callback, the three bound
/// globals, then the surface, its xdg role and its toplevel. Dynamic ids
/// start right after; libwayland's server refuses a gap.
pub const DISPLAY: u32 = 1;
pub const REGISTRY: u32 = 2;
pub const SYNC: u32 = 3;
pub const COMPOSITOR: u32 = 4;
pub const SHM: u32 = 5;
pub const WM: u32 = 6;
pub const SURFACE: u32 = 7;
pub const XDG_SURFACE: u32 = 8;
pub const TOPLEVEL: u32 = 9;
const DYNAMIC: usize = TOPLEVEL as usize + 1;

/// The client id table. Slots wait for wl_display.delete_id before reuse.
pub const OBJECTS: usize = 128;

/// Each pool has this many slots, separately for SHM files and DMA-BUF
/// imports. A busy buffer is never rewritten.
pub const BUFFERS: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameSlot {
    Reuse(usize),
    Replace(usize),
    Create,
    Wait,
}

/// Validate a tight XRGB frame before any pool request. The caller
/// reports a size for released buffers only, in pool order.
pub fn frame_slot<B>(
    width: usize,
    height: usize,
    buffers: &[B],
    available: impl Fn(&B) -> Option<(usize, usize)>,
) -> Result<(td_draw::Surface, FrameSlot), &'static str> {
    let surface =
        td_draw::Surface::new(width, height, Default::default()).map_err(|e| match e {
            td_font::prose::GeometryError::InvalidArgument => "frame axis",
            td_font::prose::GeometryError::Limit => "frame size",
        })?;
    if buffers.len() > BUFFERS {
        return Err("buffer budget");
    }
    let mut choice = if buffers.len() == BUFFERS {
        FrameSlot::Wait
    } else {
        FrameSlot::Create
    };
    for (i, buffer) in buffers.iter().enumerate() {
        if let Some(size) = available(buffer) {
            if size == (width, height) {
                return Ok((surface, FrameSlot::Reuse(i)));
            }
            if !matches!(choice, FrameSlot::Replace(_)) {
                choice = FrameSlot::Replace(i);
            }
        }
    }
    Ok((surface, choice))
}

/// A consumer's own object kinds in the shared table.
pub trait Tag: Copy + Eq + core::fmt::Debug {
    /// The object was destroyed and its slot waits for `delete_id`.
    fn retired(self) -> bool;
}

/// What a client id slot holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind<T> {
    Free,
    Fixed,
    Pool,
    DmabufManager,
    DmabufFeedback,
    DmabufParams,
    Buffer,
    Frame,
    Retired,
    RetiredBuffer,
    CursorSurface,
    CursorBuffer,
    Seat,
    RetiredSeat,
    Keyboard,
    RetiredKeyboard,
    Pointer,
    RetiredPointer,
    DataManager(Board),
    DataDevice(Board),
    RetiredDataDevice(Board),
    DataSource(Board),
    RetiredDataSource(Board),
    DataSync(Board),
    RetiredDataSync(Board),
    App(T),
}

impl<T> Kind<T> {
    /// The board a selection object serves, for the selection kinds.
    pub fn board(&self) -> Option<Board> {
        match self {
            Kind::DataManager(board)
            | Kind::DataDevice(board)
            | Kind::RetiredDataDevice(board)
            | Kind::DataSource(board)
            | Kind::RetiredDataSource(board)
            | Kind::DataSync(board)
            | Kind::RetiredDataSync(board) => Some(*board),
            _ => None,
        }
    }
}

/// Effect of a client-id event after fixed protocol events and server
/// offers have been handled. Device-specific decoders consume the message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ObjectEvent {
    Ignore,
    CursorRelease,
    FrameDone,
    BufferRelease,
    Capabilities(u32),
    Keyboard,
    Pointer,
    Device(Board),
    Source(Board),
    Barrier(Board),
    App,
}

pub struct Objects<T: Tag> {
    slots: [Kind<T>; OBJECTS],
}

impl<T: Tag> Default for Objects<T> {
    fn default() -> Self {
        Self {
            slots: core::array::from_fn(|id| {
                if id < DYNAMIC {
                    Kind::Fixed
                } else {
                    Kind::Free
                }
            }),
        }
    }
}

impl<T: Tag> Objects<T> {
    pub fn get(&self, id: u32) -> Option<Kind<T>> {
        self.slots.get(id as usize).copied()
    }

    /// Route by the slot's retained schema. Validate a completion before
    /// the caller retires its id, releases storage or changes capabilities.
    fn route_in(
        &self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        seat: Option<u32>,
        callback: Option<u32>,
        prefer_buffer_scale: bool,
    ) -> Result<ObjectEvent, String> {
        let id = message.object;
        let kind = self.get(id).ok_or_else(|| {
            td_alloc::string_in(admission, "unknown Wayland object").unwrap_or_default()
        })?;
        Ok(match (kind, message.opcode) {
            (Kind::CursorSurface, 0..=3) if message.opcode < 2 || prefer_buffer_scale => {
                event_word(admission, message)?;
                ObjectEvent::Ignore
            }
            (Kind::CursorBuffer, 0) => {
                empty_event(admission, message)?;
                ObjectEvent::CursorRelease
            }
            (Kind::Frame, 0) if callback == Some(id) => {
                event_word(admission, message)?;
                ObjectEvent::FrameDone
            }
            (Kind::Buffer, 0) => {
                empty_event(admission, message)?;
                ObjectEvent::BufferRelease
            }
            (Kind::RetiredBuffer, 0) => {
                empty_event(admission, message)?;
                ObjectEvent::Ignore
            }
            (Kind::RetiredSeat, _) => {
                seat_message(admission, message)?;
                ObjectEvent::Ignore
            }
            (Kind::Seat, _) if seat == Some(id) => match seat_message(admission, message)? {
                SeatMessage::Capabilities(bits) => ObjectEvent::Capabilities(bits),
                _ => ObjectEvent::Ignore,
            },
            (Kind::Keyboard | Kind::RetiredKeyboard, _) => ObjectEvent::Keyboard,
            (Kind::Pointer | Kind::RetiredPointer, _) => ObjectEvent::Pointer,
            (Kind::DataDevice(board) | Kind::RetiredDataDevice(board), _) => {
                ObjectEvent::Device(board)
            }
            (Kind::DataSource(board) | Kind::RetiredDataSource(board), _) => {
                ObjectEvent::Source(board)
            }
            (Kind::DataSync(board), 0) => {
                event_word(admission, message)?;
                ObjectEvent::Barrier(board)
            }
            (Kind::App(_), _) => ObjectEvent::App,
            _ => return Err(unexpected_event_in(admission, message)),
        })
    }

    /// Check the entire descriptor-bearing schema before parking a message.
    /// Server offers have their own namespace and never carry a right.
    pub fn needs_descriptor_in(
        &self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        offer: Option<Board>,
    ) -> Result<bool, String> {
        if let Some(board) = offer {
            board.offer_ref(admission, message)?;
            return Ok(false);
        }
        match (self.get(message.object), message.opcode) {
            (Some(Kind::Keyboard | Kind::RetiredKeyboard), 0) => {
                keyboard_message(admission, message)?;
                Ok(true)
            }
            (Some(Kind::DataSource(board) | Kind::RetiredDataSource(board)), opcode)
                if opcode == board.send() =>
            {
                board.source_ref(admission, message)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn slot(&mut self, id: u32) -> Result<&mut Kind<T>, &'static str> {
        self.slots
            .get_mut(id as usize)
            .ok_or("unknown Wayland object")
    }

    /// Allocate the lowest free dynamic id for a live object.
    pub fn allocate(&mut self, kind: Kind<T>) -> Result<u32, &'static str> {
        if !matches!(
            kind,
            Kind::Pool
                | Kind::DmabufManager
                | Kind::DmabufFeedback
                | Kind::DmabufParams
                | Kind::Buffer
                | Kind::Frame
                | Kind::CursorSurface
                | Kind::CursorBuffer
                | Kind::Seat
                | Kind::Keyboard
                | Kind::Pointer
                | Kind::DataManager(_)
                | Kind::DataDevice(_)
                | Kind::DataSource(_)
                | Kind::DataSync(_)
                | Kind::App(_)
        ) {
            return Err("invalid initial Wayland object kind");
        }
        let (id, slot) = self
            .slots
            .iter_mut()
            .enumerate()
            .skip(DYNAMIC)
            .find(|(_, k)| **k == Kind::Free)
            .ok_or("Wayland object budget (waiting for delete_id)")?;
        *slot = kind;
        Ok(id as u32)
    }

    pub fn set_tag(&mut self, id: u32, tag: T) -> Result<(), &'static str> {
        let slot = self.slot(id)?;
        if !matches!(slot, Kind::App(_)) {
            return Err("not the consumer's Wayland object");
        }
        *slot = Kind::App(tag);
        Ok(())
    }

    /// Keep a destroyed object's schema until the server acknowledges it.
    pub fn retire(&mut self, id: u32) -> Result<(), &'static str> {
        let slot = self.slot(id)?;
        *slot = match *slot {
            Kind::Fixed if id == SYNC => Kind::Retired,
            Kind::Pool | Kind::Frame | Kind::DmabufParams => Kind::Retired,
            Kind::Buffer => Kind::RetiredBuffer,
            Kind::Seat => Kind::RetiredSeat,
            Kind::Keyboard => Kind::RetiredKeyboard,
            Kind::Pointer => Kind::RetiredPointer,
            Kind::DataDevice(board) => Kind::RetiredDataDevice(board),
            Kind::DataSource(board) => Kind::RetiredDataSource(board),
            Kind::DataSync(board) => Kind::RetiredDataSync(board),
            _ => return Err("unexpected Wayland object retirement"),
        };
        Ok(())
    }

    /// Only a complete delete_id can release a retired slot.
    pub fn display_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
    ) -> Result<(), String> {
        match display_message(admission, message)? {
            DisplayMessage::ProtocolError {
                object,
                code,
                detail,
            } => Err(td_alloc::format_in(
                admission,
                format_args!("Wayland protocol error on object {object}, code {code}: {detail:?}"),
            )
            .unwrap_or_default()),
            DisplayMessage::Delete(id) => self
                .delete(id)
                .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default()),
        }
    }

    pub fn delete(&mut self, id: u32) -> Result<(), &'static str> {
        let slot = self.slot(id)?;
        let retired = match *slot {
            Kind::Retired
            | Kind::RetiredBuffer
            | Kind::RetiredSeat
            | Kind::RetiredKeyboard
            | Kind::RetiredPointer
            | Kind::RetiredDataDevice(_)
            | Kind::RetiredDataSource(_)
            | Kind::RetiredDataSync(_) => true,
            Kind::App(tag) => tag.retired(),
            _ => false,
        };
        if !retired {
            return Err("unexpected delete_id");
        }
        *slot = Kind::Free;
        Ok(())
    }
}

/// Format announcements and configuration for the client's main surface.
#[derive(Debug, Default)]
pub struct SurfaceState {
    toplevel: Toplevel,
    scale: Option<u32>,
    pub prefer_buffer_scale: bool,
    pub xrgb: bool,
    pub argb: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum SurfaceEvent {
    Done,
    ShowCursor,
    Pong(u32),
    Configure(Configure),
    Close,
}

impl SurfaceState {
    pub fn activated(&self) -> bool {
        self.toplevel.activated()
    }

    pub fn buffer_scale(&self) -> u32 {
        self.scale.unwrap_or(1)
    }

    /// Only the first ARGB announcement can make a waiting cursor ready.
    pub fn handle_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        bound: bool,
    ) -> Result<SurfaceEvent, String> {
        Ok(match (message.object, message.opcode) {
            (WM, 0) if bound => SurfaceEvent::Pong(event_word(admission, message)?),
            (SHM, 0) if bound => {
                let format = event_word(admission, message)?;
                self.xrgb |= format == 1;
                if format == 0 && !self.argb {
                    self.argb = true;
                    SurfaceEvent::ShowCursor
                } else {
                    SurfaceEvent::Done
                }
            }
            (TOPLEVEL, 0) if bound => {
                self.toplevel.stage_in(admission, &message.payload)?;
                SurfaceEvent::Done
            }
            (TOPLEVEL, 1) if bound => {
                empty_event(admission, message)?;
                SurfaceEvent::Close
            }
            (XDG_SURFACE, 0) if bound => {
                SurfaceEvent::Configure(self.toplevel.apply_in(admission, &message.payload)?)
            }
            (SURFACE, 2) if self.prefer_buffer_scale => {
                self.scale = Some(preferred_scale_in(admission, message)?);
                SurfaceEvent::Done
            }
            (SURFACE, 3) if self.prefer_buffer_scale => {
                event_word(admission, message)?;
                SurfaceEvent::Done
            }
            (SURFACE, 0 | 1) if bound => {
                event_word(admission, message)?;
                SurfaceEvent::Done
            }
            _ => return Err(unexpected_event_in(admission, message)),
        })
    }
}

/// Latest complete toplevel proposal and the last applied activation state.
#[derive(Debug, Default)]
pub struct Toplevel {
    pending: Option<Proposal>,
    activated: bool,
}

#[derive(Debug)]
struct Proposal {
    size: (i32, i32),
    activated: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Configure {
    pub size: Option<(i32, i32)>,
    pub serial: u32,
}

impl Toplevel {
    pub fn activated(&self) -> bool {
        self.activated
    }

    /// Stage xdg_toplevel.configure. A later complete proposal replaces it.
    pub fn stage_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        payload: &[u8],
    ) -> Result<(), String> {
        const ACTIVATED: u32 = 4;
        let mut cursor = Cursor::new_in(admission, payload);
        let width = cursor.i32()?;
        let height = cursor.i32()?;
        let length = cursor.u32()?;
        if width < 0 || height < 0 || length > 256 || length % 4 != 0 {
            return Err(
                td_alloc::string_in(admission, "invalid toplevel configure").unwrap_or_default()
            );
        }
        let states = cursor.words(length as usize / 4)?;
        cursor.finish()?;
        self.pending = Some(Proposal {
            size: (width, height),
            activated: states.contains(&ACTIVATED.to_ne_bytes()),
        });
        Ok(())
    }

    /// Only a complete xdg_surface.configure consumes the pending size.
    pub fn apply_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        payload: &[u8],
    ) -> Result<Configure, String> {
        let mut cursor = Cursor::new_in(admission, payload);
        let serial = cursor.u32()?;
        cursor.finish()?;
        let size = self.pending.take().map(|proposal| {
            self.activated = proposal.activated;
            proposal.size
        });
        Ok(Configure { size, serial })
    }
}

/// Versions negotiated before publishing the fixed ids and optional seat.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Versions {
    pub compositor: u32,
    pub seat: Option<u32>,
}

#[derive(Debug, Eq, PartialEq)]
enum Removal {
    Seat(u32),
    Manager(Board),
    Global { id: u32, required: bool },
}

/// Requests encoded in full before handing bytes to the transport.
#[derive(Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Bind {
        global: u32,
        name: &'a str,
        version: u32,
        id: u32,
    },
    Words(u32, u16, &'a [u32]),
    Title(&'a str),
    AppId(&'a str),
    Description(u32, &'a str),
}

impl Request<'_> {
    pub fn encode_in(
        self,
        admission: &(dyn td_alloc::Reservations + Sync),
    ) -> Result<Vec<u8>, String> {
        let mut body = crate::wire::Builder::new_in(admission);
        let (object, opcode) = match self {
            Self::Bind {
                global,
                name,
                version,
                id,
            } => {
                body.u32(global);
                body.string(name)?;
                body.u32(version);
                body.u32(id);
                (REGISTRY, 0)
            }
            Self::Words(object, opcode, words) => {
                for word in words {
                    body.u32(*word);
                }
                (object, opcode)
            }
            Self::Title(value) => {
                body.string(value)?;
                (TOPLEVEL, 2)
            }
            Self::Description(id, value) => {
                body.u32(SURFACE);
                body.string(value)?;
                (id, 0)
            }
            Self::AppId(value) => {
                body.string(value)?;
                (TOPLEVEL, 3)
            }
        };
        body.message(object, opcode)
    }
}

#[derive(Debug, Default)]
enum Description {
    #[default]
    Unbound,
    Bound {
        global: u32,
        object: u32,
    },
    Withdrawn,
}

/// A registry is ordered by numeric name, even for out-of-order announcements.
#[derive(Debug, Default)]
pub struct Globals {
    visible_text: Description,
    entries: Vec<(u32, String, u32)>,
    required: Vec<u32>,
    wants_primary: bool,
    bound: bool,
}

/// Maximum live globals and interface name bytes per entry.
pub const GLOBALS: usize = 128;
pub const NAME_BYTES: usize = 256;

impl Globals {
    fn index(&self, id: u32) -> Result<usize, usize> {
        self.entries.binary_search_by_key(&id, |(id, _, _)| *id)
    }

    /// Accept a complete wl_registry.global payload before retaining its name.
    pub fn announce_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        payload: &[u8],
    ) -> Result<(), String> {
        let mut cursor = Cursor::new_in(admission, payload);
        let id = cursor.u32()?;
        let name = cursor.string_ref()?;
        let version = cursor.u32()?;
        cursor.finish()?;
        let invalid = || {
            td_alloc::string_in(admission, "invalid or excessive Wayland globals")
                .unwrap_or_default()
        };
        if id == 0
            || name.len() > NAME_BYTES
            || name.contains('\0')
            || version == 0
            || self.entries.len() >= GLOBALS
        {
            return Err(invalid());
        }
        if self.index(id).is_ok() {
            return Err(invalid());
        }
        let name = td_alloc::string_in(admission, name).map_err(|_| String::new())?;
        td_alloc::push_in(admission, &mut self.entries, (id, name, version))
            .map_err(|_| String::new())?;
        self.entries.sort_unstable_by_key(|entry| entry.0);
        Ok(())
    }

    /// Optional, one binding per client. Never send descriptions to an
    /// object bound for a different global, even after a replacement.
    pub fn description_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        tag: Option<T>,
        bind: impl FnOnce(Request<'static>) -> Result<(), String>,
    ) -> Result<Option<u32>, String> {
        const NAME: &str = "td_visible_text_v1";
        let (Some(tag), Some((global, _))) = (tag, self.find(NAME, 1)) else {
            return Ok(None);
        };
        match self.visible_text {
            Description::Withdrawn => return Ok(None),
            Description::Bound {
                global: bound,
                object,
            } => return Ok((bound == global).then_some(object)),
            Description::Unbound => {}
        }

        let id = objects
            .allocate(Kind::App(tag))
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        bind(Request::Bind {
            global,
            name: NAME,
            version: 1,
            id,
        })?;
        self.visible_text = Description::Bound { global, object: id };
        Ok(Some(id))
    }

    /// Prefer wl_compositor v6 only when scale events were requested.
    /// Bind the lowest seat offering at least v5, capped at v7.
    pub fn versions(&self, prefer_buffer_scale: bool) -> Versions {
        Versions {
            compositor: if prefer_buffer_scale && self.find("wl_compositor", 6).is_some() {
                6
            } else {
                4
            },
            seat: self.find("wl_seat", 5).map(|(_, version)| version.min(7)),
        }
    }

    pub fn want_primary(&mut self) {
        self.wants_primary = true;
    }

    pub fn bound(&self) -> bool {
        self.bound
    }

    /// Retire the initial callback only after validating the event. A
    /// failed bind ends the connection without reporting a bound client.
    pub fn complete_in<T: Tag>(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        objects: &mut Objects<T>,
        seat: &mut Seat,
        prefer_buffer_scale: bool,
        mut send: impl FnMut(Request<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.bound || message.object != SYNC || message.opcode != 0 {
            return Err(unexpected_event_in(admission, message));
        }
        event_word(admission, message)?;
        objects
            .retire(SYNC)
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        seat.id = self.initialize_in(admission, objects, prefer_buffer_scale, &mut send)?;
        seat.selections
            .bind_in(admission, self, objects, seat.id, self.wants_primary, send)?;
        self.bound = true;
        Ok(())
    }

    /// Publish the fixed ids in order, then allocate the optional seat.
    /// Record a required global only after its request succeeds.
    fn initialize_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        prefer_buffer_scale: bool,
        mut send: impl FnMut(Request<'_>) -> Result<(), String>,
    ) -> Result<Option<u32>, String> {
        let versions = self.versions(prefer_buffer_scale);
        for (name, version, id) in [
            ("wl_compositor", versions.compositor, COMPOSITOR),
            ("wl_shm", 1, SHM),
            ("xdg_wm_base", 1, WM),
        ] {
            self.bind_in(admission, name, version, id, &mut send)?;
        }
        send(Request::Words(COMPOSITOR, 0, &[SURFACE]))?;
        send(Request::Words(WM, 2, &[XDG_SURFACE, SURFACE]))?;
        send(Request::Words(XDG_SURFACE, 1, &[TOPLEVEL]))?;
        let Some(version) = versions.seat else {
            return Ok(None);
        };
        let id = objects
            .allocate(Kind::Seat)
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        self.bind_in(admission, "wl_seat", version, id, send)?;
        Ok(Some(id))
    }

    pub fn required(&self) -> &[u32] {
        &self.required
    }

    /// Reserve the record before sending a bind. Preserve bind order,
    /// including repeated binds, and publish only successful requests.
    pub fn bind_in<'a>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        name: &'a str,
        version: u32,
        id: u32,
        send: impl FnOnce(Request<'a>) -> Result<(), String>,
    ) -> Result<(), String> {
        let (global, _) = self.find(name, version).ok_or_else(|| {
            td_alloc::format_in(
                admission,
                format_args!("required Wayland global {name} v{version} is missing"),
            )
            .unwrap_or_default()
        })?;
        td_alloc::reserve_vec(admission, &mut self.required, 1).map_err(|_| String::new())?;
        send(Request::Bind {
            global,
            name,
            version,
            id,
        })?;
        td_alloc::push_in(admission, &mut self.required, global).map_err(|_| String::new())
    }

    /// Validate the removal before mutating the registry. A required
    /// seat remains registered until the host has released its devices.
    fn withdraw_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        has_seat: bool,
        active_manager: impl Fn(Board) -> Option<u32>,
    ) -> Result<Removal, String> {
        let id = event_word(admission, message)?;
        let required = self.withdrawn(id);
        if required {
            if has_seat && self.name(id) == Some("wl_seat") {
                return Ok(Removal::Seat(id));
            }
        } else {
            for board in [Board::Clipboard, Board::Primary] {
                if active_manager(board) == Some(id) {
                    return Ok(Removal::Manager(board));
                }
            }
        }
        Ok(Removal::Global { id, required })
    }

    /// Forget the bound seat only after all release requests succeed.
    pub fn removed_in<T: Tag, R>(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        objects: &mut Objects<T>,
        seat: &mut Seat,
        send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<Handled<R>, String> {
        let removal = self.withdraw_in(admission, message, seat.id.is_some(), |board| {
            seat.selections.active_manager(board)
        })?;
        match removal {
            Removal::Manager(board) => {
                seat.selections
                    .release_in(admission, objects, board, send)?;
                Ok(outcome(board, ClipboardEvent::Released))
            }
            Removal::Seat(id) => {
                seat.release_in(admission, objects, send)?;
                self.remove(id);
                Ok(Handled::SeatRemoved)
            }
            Removal::Global { id, required } => Ok(Handled::GlobalRemoved { id, required }),
        }
    }

    /// A required global stays visible until the consumer has released
    /// its binding and explicitly removes the name.
    pub fn withdrawn(&mut self, id: u32) -> bool {
        let required = self.required.contains(&id);
        if !required {
            self.remove(id);
        }
        required
    }

    pub fn remove(&mut self, id: u32) {
        if matches!(self.visible_text,Description::Bound{global,..} if global==id) {
            self.visible_text = Description::Withdrawn;
        }
        self.required.retain(|global| *global != id);
        self.entries.retain(|(key, _, _)| *key != id);
    }

    pub fn name(&self, id: u32) -> Option<&str> {
        let (_, name, _) = self.entries.get(self.index(id).ok()?)?;
        Some(name)
    }

    pub fn find(&self, name: &str, minimum: u32) -> Option<(u32, u32)> {
        self.entries
            .iter()
            .find(|(_, n, v)| n == name && *v >= minimum)
            .map(|(id, _, version)| (*id, *version))
    }

    pub fn advertised(&self) -> impl Iterator<Item = (&str, u32)> {
        self.entries
            .iter()
            .map(|(_, name, version)| (name.as_str(), *version))
    }
}

/// Load a text-v1 map without adopting it. The first callback reports
/// a regular file's length, or None for a different kind of source.
/// The second fills the whole admitted slice starting at offset zero.
/// Admission covers the input buffer and diagnostics, not compiler storage.
pub fn keymap_in(
    admission: &dyn td_alloc::Reservations,
    map_format: u32,
    size: u32,
    inspect: impl FnOnce() -> Result<Option<u64>, String>,
    read: impl FnOnce(&mut [u8]) -> Result<(), String>,
) -> Result<td_keyboard::keyboard::Keymap, String> {
    let error = |reason| td_alloc::string_in(admission, reason).unwrap_or_default();
    if map_format != 1 {
        return Err(td_alloc::format_in(
            admission,
            format_args!("unsupported keymap format {map_format}"),
        )
        .unwrap_or_default());
    }
    if size == 0 || size > 1024 * 1024 {
        return Err(error("keymap byte budget"));
    }
    if inspect()?.is_none_or(|len| len < u64::from(size)) {
        return Err(error(
            "keymap must be a regular file covering its advertised size",
        ));
    }
    let mut bytes =
        td_alloc::filled_vec(admission, size as usize, 0u8).map_err(|_| String::new())?;
    read(&mut bytes)?;
    if bytes.last() != Some(&0) {
        return Err(error("keymap requires a trailing NUL"));
    }
    let source = core::str::from_utf8(&bytes)
        .map_err(|e| td_alloc::format_in(admission, format_args!("{e}")).unwrap_or_default())?;
    Keymap::parse(source).map_err(|err| err.message_in(admission))
}

/// A callback, ping or other event carrying exactly one word. Check
/// the end before the caller acknowledges it or retires an object.
pub fn event_word(
    admission: &(dyn td_alloc::Reservations + Sync),
    message: &Message,
) -> Result<u32, String> {
    let mut cursor = Cursor::new_in(admission, &message.payload);
    let word = cursor.u32()?;
    cursor.finish()?;
    Ok(word)
}

/// Check a no-argument event before releasing any backing storage.
pub fn empty_event(
    admission: &(dyn td_alloc::Reservations + Sync),
    message: &Message,
) -> Result<(), String> {
    Cursor::new_in(admission, &message.payload).finish()
}

/// A preferred scale is a strictly positive signed Wayland integer.
pub fn preferred_scale_in(
    admission: &(dyn td_alloc::Reservations + Sync),
    message: &Message,
) -> Result<u32, String> {
    let scale = event_word(admission, message)?;
    if !(1..=i32::MAX as u32).contains(&scale) {
        return Err(
            td_alloc::string_in(admission, "invalid preferred buffer scale").unwrap_or_default(),
        );
    }
    Ok(scale)
}

#[derive(Debug, Eq, PartialEq)]
pub enum SeatMessage {
    Capabilities(u32),
    Name,
}

/// Check retired seats against the same schema as the active one.
pub fn seat_message(
    admission: &(dyn td_alloc::Reservations + Sync),
    message: &Message,
) -> Result<SeatMessage, String> {
    match message.opcode {
        0 => event_word(admission, message).map(SeatMessage::Capabilities),
        1 => {
            let mut cursor = Cursor::new_in(admission, &message.payload);
            if cursor.string_ref()?.len() > NAME_BYTES {
                return Err(td_alloc::string_in(admission, "seat name budget").unwrap_or_default());
            }
            cursor.finish()?;
            Ok(SeatMessage::Name)
        }
        _ => Err(td_alloc::string_in(admission, "unknown seat event").unwrap_or_default()),
    }
}

/// Decoded only after the entire display event has been validated.
#[derive(Debug, Eq, PartialEq)]
pub enum DisplayMessage<'a> {
    ProtocolError {
        object: u32,
        code: u32,
        detail: &'a str,
    },
    Delete(u32),
}

pub fn display_message<'a>(
    admission: &'a (dyn td_alloc::Reservations + Sync),
    message: &'a Message,
) -> Result<DisplayMessage<'a>, String> {
    let mut cursor = Cursor::new_in(admission, &message.payload);
    let event = match message.opcode {
        0 => DisplayMessage::ProtocolError {
            object: cursor.u32()?,
            code: cursor.u32()?,
            detail: cursor.string_ref()?,
        },
        1 => DisplayMessage::Delete(cursor.u32()?),
        _ => return Err(unexpected_event_in(admission, message)),
    };
    cursor.finish()?;
    Ok(event)
}

pub fn unexpected_event_in(admission: &dyn td_alloc::Reservations, message: &Message) -> String {
    td_alloc::format_in(
        admission,
        format_args!(
            "unexpected Wayland event {}:{}",
            message.object, message.opcode
        ),
    )
    .unwrap_or_default()
}

/// The router borrows the transport for one event. Both descriptor
/// consumers draw from its single queue.
pub trait EventStream {
    type Right;
    fn request(&mut self, request: Request<'_>) -> Result<(), String>;
    fn pop_right(&mut self) -> Option<Self::Right>;
    fn keymap(right: Self::Right, format: u32, size: u32) -> Result<Keymap, String>;
}

/// One display's protocol state and backing buffers. Descriptor and
/// file types come from the host that owns the connection.
pub struct Protocol<T: Tag, B> {
    pub(crate) imports: crate::dmabuf::Slots,
    pub globals: Globals,
    pub objects: Objects<T>,
    pub frames: crate::frames::Frames<B>,
    pub surface: SurfaceState,
    pub cursor_image: Option<CursorImage>,
    pub seat: Seat,
}

#[derive(Debug)]
pub struct Delivery<R> {
    pub event: Handled<R>,
    pub show_cursor: bool,
}

impl<T: Tag, B: crate::frames::FrameBuffer> Protocol<T, B> {
    pub fn new_in(admission: &dyn td_alloc::Reservations) -> Result<Self, String> {
        Ok(Self {
            imports: Default::default(),
            globals: Globals::default(),
            objects: Objects::default(),
            frames: crate::frames::Frames::new_in(admission)?,
            surface: SurfaceState::default(),
            cursor_image: None,
            seat: Seat::default(),
        })
    }

    pub fn needs_descriptor_in(
        &self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
    ) -> Result<bool, String> {
        self.objects.needs_descriptor_in(
            admission,
            message,
            self.seat.selections.offer_board(message.object),
        )
    }

    /// Retry against the current pointer enter. A file failure can be
    /// deferred, but an incomplete request sequence is terminal.
    pub fn show_cursor_in<O: crate::present::CursorOutput<B::File>>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        now: impl FnOnce() -> O::Deadline,
        output: &mut O,
    ) -> Result<(), String> {
        use crate::present::{cursor_action, CursorError};
        let action = cursor_action(
            self.cursor_image.as_ref(),
            &self.seat,
            self.surface.argb,
            output.retry(),
            now,
        );
        match action.apply_in(admission, &mut self.objects, output) {
            Ok(Some(image)) => self.cursor_image = Some(image),
            Ok(None) => {}
            Err(CursorError::Message(message)) => return Err(message),
            Err(CursorError::Storage(error)) => {
                return output.recover(&self.frames.presentation, error)
            }
        }
        Ok(())
    }

    /// A release completes its pending scrub before the next event.
    pub fn handle_in<S: EventStream>(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        now: u64,
        stream: &mut S,
        zero: impl FnOnce(&B::File, usize) -> Result<(), String>,
    ) -> Result<Delivery<S::Right>, String> {
        use crate::frames::ReleaseError;
        let _ = self.seat.keys.take_release();
        if self.imports.handle_in(
            admission,
            &mut self.objects,
            &mut self.seat.selections,
            message,
            stream,
        )? {
            return Ok(Delivery {
                event: Handled::Done,
                show_cursor: false,
            });
        }
        let mut router = Router {
            globals: &mut self.globals,
            objects: &mut self.objects,
            seat: &mut self.seat,
            surface: &mut self.surface,
            presentation: &mut self.frames.presentation,
            cursor: self.cursor_image.as_mut(),
        };
        let (event, show_cursor) = match router.route_in(admission, message, now, stream)? {
            Route::Deliver(event) => (event, false),
            Route::ShowCursor(event) => (event, true),
            Route::BufferRelease => {
                let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
                self.frames
                    .release(message.object, zero)
                    .map_err(|failure| match failure {
                        ReleaseError::Missing => error("missing buffer"),
                        ReleaseError::Duplicate => error("duplicate buffer release"),
                        ReleaseError::Zero(message) => message,
                    })?;
                (Handled::Done, false)
            }
        };
        Ok(Delivery { event, show_cursor })
    }
}

/// The protocol state borrowed for one message. Server offers have
/// their own namespace and must be tried before the client object table.
struct Router<'a, T: Tag> {
    pub globals: &'a mut Globals,
    pub objects: &'a mut Objects<T>,
    pub surface: &'a mut SurfaceState,
    pub seat: &'a mut Seat,
    pub presentation: &'a mut Presentation,
    pub cursor: Option<&'a mut CursorImage>,
}

#[derive(Debug)]
enum Route<R> {
    Deliver(Handled<R>),
    ShowCursor(Handled<R>),
    BufferRelease,
}

impl<T: Tag> Router<'_, T> {
    fn object_in<S: EventStream>(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        now: u64,
        stream: &mut S,
    ) -> Result<Route<S::Right>, String> {
        let event = self.objects.route_in(
            admission,
            message,
            self.seat.id,
            self.presentation.callback,
            self.surface.prefer_buffer_scale,
        )?;
        let send = |id, opcode, words: &[u32]| stream.request(Request::Words(id, opcode, words));
        let outcome = match event {
            ObjectEvent::Ignore => Handled::Done,
            ObjectEvent::App => Handled::Unhandled,
            ObjectEvent::Keyboard => {
                let event = self.seat.keys.dispatch_in(
                    admission,
                    message,
                    self.seat.keyboard,
                    now,
                    || stream.pop_right(),
                    S::keymap,
                )?;
                if matches!(event, Some(KeyboardEvent::Focus(false))) {
                    self.seat.selections.clear_in(
                        admission,
                        self.objects,
                        |id, opcode, words| stream.request(Request::Words(id, opcode, words)),
                    )?;
                }
                event.map_or(Handled::Done, Handled::Keyboard)
            }
            ObjectEvent::Source(board) => {
                let live = self.seat.selections.source(board);
                match board.route_source_in(admission, message, live, || stream.pop_right())? {
                    SourceAction::Send(right) => outcome(board, ClipboardEvent::Send(right)),
                    SourceAction::Cancel => {
                        self.seat.selections.withdraw_in(
                            admission,
                            self.objects,
                            board,
                            |id, opcode, words| stream.request(Request::Words(id, opcode, words)),
                        )?;
                        outcome(board, ClipboardEvent::Cancelled)
                    }
                    SourceAction::Ignore => Handled::Done,
                }
            }
            ObjectEvent::CursorRelease => {
                if !self
                    .cursor
                    .as_deref_mut()
                    .is_some_and(|image| image.release(message.object))
                {
                    return Err(
                        td_alloc::string_in(admission, "unexpected cursor buffer release")
                            .unwrap_or_default(),
                    );
                }
                Handled::Done
            }
            ObjectEvent::BufferRelease => return Ok(Route::BufferRelease),
            ObjectEvent::FrameDone => {
                self.presentation
                    .complete(self.objects, message.object)
                    .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
                Handled::FrameDone
            }
            ObjectEvent::Capabilities(bits) => {
                let devices = self
                    .seat
                    .capabilities_in(admission, self.objects, bits, send)?;
                Handled::Capabilities {
                    keyboard: devices.keyboard,
                    pointer: devices.pointer,
                }
            }
            ObjectEvent::Pointer => match crate::pointer::route_in(
                admission,
                message,
                self.seat.pointer,
                &mut self.seat.enter,
            )? {
                Some(enter @ crate::pointer::Event::Enter { .. }) => {
                    return Ok(Route::ShowCursor(Handled::Pointer(enter)))
                }
                Some(event) => Handled::Pointer(event),
                None => Handled::Done,
            },
            ObjectEvent::Device(board) => {
                if self
                    .seat
                    .selections
                    .device_in(admission, self.objects, board, message, send)?
                {
                    outcome(board, ClipboardEvent::Selection)
                } else {
                    Handled::Done
                }
            }
            ObjectEvent::Barrier(board) => {
                self.seat.selections.barrier_done_in(
                    admission,
                    self.objects,
                    board,
                    message.object,
                    send,
                )?;
                Handled::Done
            }
        };
        Ok(Route::Deliver(outcome))
    }

    fn route_in<S: EventStream>(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        now: u64,
        stream: &mut S,
    ) -> Result<Route<S::Right>, String> {
        let mut send = |request: Request<'_>| stream.request(request);
        if let Some(board) = self.seat.selections.offer_board(message.object) {
            self.seat
                .selections
                .announce_in(admission, board, message)?;
            return Ok(Route::Deliver(Handled::Done));
        }
        match (message.object, message.opcode) {
            (DISPLAY, _) => self.objects.display_in(admission, message)?,
            (REGISTRY, 0) => self.globals.announce_in(admission, &message.payload)?,
            (REGISTRY, 1) => {
                return self
                    .globals
                    .removed_in(
                        admission,
                        message,
                        self.objects,
                        self.seat,
                        |id, opcode, words| send(Request::Words(id, opcode, words)),
                    )
                    .map(Route::Deliver)
            }
            (SYNC, 0) if !self.globals.bound() => {
                self.globals.complete_in(
                    admission,
                    message,
                    self.objects,
                    self.seat,
                    self.surface.prefer_buffer_scale,
                    send,
                )?;
                return Ok(Route::Deliver(Handled::Bound));
            }
            (WM | SHM | TOPLEVEL | XDG_SURFACE | SURFACE, _) => {
                match self
                    .surface
                    .handle_in(admission, message, self.globals.bound())?
                {
                    SurfaceEvent::Done => {}
                    SurfaceEvent::ShowCursor => return Ok(Route::ShowCursor(Handled::Done)),
                    SurfaceEvent::Pong(serial) => send(Request::Words(WM, 3, &[serial]))?,
                    SurfaceEvent::Close => return Ok(Route::Deliver(Handled::CloseRequested)),
                    SurfaceEvent::Configure(configure) => {
                        return Ok(Route::Deliver(Handled::Configure {
                            size: configure.size,
                            serial: configure.serial,
                        }))
                    }
                }
            }
            _ => return self.object_in(admission, message, now, stream),
        }
        Ok(Route::Deliver(Handled::Done))
    }
}

/// What `Client::handle` did with an event, and what the consumer does
/// next. A send's right makes this incomparable; tests match on it.
#[derive(Debug)]
pub enum Handled<R> {
    /// Consumed by the client; nothing to do.
    Done,
    /// The initial roundtrip finished: the three globals are bound and the
    /// fixed ids published. Bind the consumer's globals, set the title and
    /// app id, then `commit` the initial surface state.
    Bound,
    /// `xdg_surface.configure`: apply the pending toplevel size, where a
    /// zero axis keeps the current one, then `acknowledge` the serial.
    Configure {
        size: Option<(i32, i32)>,
        serial: u32,
    },
    /// `xdg_toplevel.close`: `close` now, or after asking.
    CloseRequested,
    /// The frame callback of the last `present` fired.
    FrameDone,
    /// A registry global went away. A required one is still known to the
    /// client: `forget_global` to recover, or return the error.
    GlobalRemoved { id: u32, required: bool },
    /// `wl_seat.capabilities`: the client now holds a keyboard and a
    /// pointer as flagged, having created or released each. A consumer
    /// drops what it kept for a device that went away.
    Capabilities { keyboard: bool, pointer: bool },
    /// The bound seat's global went away: its devices and the seat are
    /// released and the global forgotten. A consumer releases what it
    /// bound through the seat.
    SeatRemoved,
    /// The live keyboard's event, already applied to the keyboard state.
    Keyboard(KeyboardEvent),
    /// The live pointer's event; enter and leave named this surface, and
    /// the pointer image follows enter serials.
    Pointer(crate::pointer::Event),
    /// The clipboard's outcome: the seat's selection changed, the live
    /// source must send its text, the live source was cancelled, or the
    /// data device went with its manager's global.
    Clipboard(ClipboardEvent<R>),
    /// The same for the primary selection, only after `want_primary`.
    Primary(ClipboardEvent<R>),
    /// The object is the consumer's (`Kind::App`); dispatch it yourself.
    Unhandled,
}

/// A board's outcome, under the variant that names it.
pub fn outcome<R>(board: Board, event: ClipboardEvent<R>) -> Handled<R> {
    match board {
        Board::Clipboard => Handled::Clipboard(event),
        Board::Primary => Handled::Primary(event),
    }
}

/// What the live keyboard did, after the client applied it to its `Input`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyboardEvent {
    /// A keymap arrived and its right was consumed: compiled and installed,
    /// or refused with the reason. Either way the old map is gone, repeat
    /// is cancelled and a modifier snapshot is awaited.
    Keymap(Result<(), String>),
    /// Keyboard focus entered the surface, installing its held keys without
    /// typing, or left it, clearing them.
    Focus(bool),
    /// The first modifier snapshot after a map and focus: presses translate
    /// from now on.
    Ready,
    /// A press translated under the map and snapshot, with its serial for
    /// activation; the consumer arms repeat for `key` when it accepted the
    /// stroke.
    Key {
        serial: u32,
        key: u32,
        stroke: Stroke,
    },
    /// A press the map refused; the map stays.
    Refused(String),
    /// The roles the modifier state holds changed while the keyboard was
    /// ready: once per change, from the snapshot after `Ready` on. The
    /// `Ready` snapshot's roles are the baseline, not reported: a consumer
    /// starts from none, and a release from there is a change. Leaving,
    /// and a new map, clear the roles without a report; `Focus(false)` and
    /// `Keymap` are the consumer's cues.
    Held(Held),
}

/// Live seat, input devices and selections. Retired ids stay in Objects.
#[derive(Default)]
pub struct Seat {
    pub id: Option<u32>,
    pub keyboard: Option<u32>,
    pub pointer: Option<u32>,
    pub keys: KeyboardState,
    pub enter: Option<u32>,
    pub selections: crate::selection::Selections,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Capabilities {
    pub keyboard: bool,
    pub pointer: bool,
}

impl Seat {
    /// Apply pointer changes first. A failed creation never publishes
    /// the new device as live. A send error ends the connection because
    /// the server may not have received the reserved id.
    pub fn capabilities_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        bits: u32,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<Capabilities, String> {
        let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
        let seat = self.id.ok_or_else(|| error("missing Wayland seat"))?;
        let pointer = bits & 1 != 0;
        let keyboard = bits & 2 != 0;
        if !pointer {
            self.release_pointer(admission, objects, &mut send)?;
        } else if self.pointer.is_none() {
            let device = objects.allocate(Kind::Pointer).map_err(error)?;
            send(seat, 0, &[device])?;
            self.pointer = Some(device);
        }
        if !keyboard {
            self.release_keyboard(admission, objects, &mut send)?;
        } else if self.keyboard.is_none() {
            let device = objects.allocate(Kind::Keyboard).map_err(error)?;
            send(seat, 1, &[device])?;
            self.keyboard = Some(device);
        }
        Ok(Capabilities { keyboard, pointer })
    }

    fn release_keyboard<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(id) = self.keyboard.take() {
            send(id, 0, &[])?;
            objects
                .retire(id)
                .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        }
        self.keys = KeyboardState::default();
        self.selections.clear_in(admission, objects, send)
    }

    fn release_pointer<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(id) = self.pointer.take() {
            send(id, 1, &[])?;
            objects
                .retire(id)
                .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        }
        self.enter = None;
        Ok(())
    }

    /// Seat removal loses keyboard focus before the pointer and both
    /// selection devices are released. The seat itself goes last.
    pub fn release_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<(), String> {
        self.release_keyboard(admission, objects, &mut send)?;
        self.release_pointer(admission, objects, &mut send)?;
        for board in [Board::Clipboard, Board::Primary] {
            self.selections
                .release_in(admission, objects, board, &mut send)?;
        }
        if let Some(id) = self.id.take() {
            send(id, 3, &[])?;
            objects
                .retire(id)
                .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        }
        Ok(())
    }
}

/// The live keyboard's focus, held keys, and last reported roles.
#[derive(Default)]
pub struct KeyboardState {
    pub input: Input,
    held: Held,
    focus_serial: Option<u32>,
    released: Option<u32>,
}

impl KeyboardState {
    /// A live release carries no serial and need not match a press
    /// delivered to the current handler (e.g. a focus snapshot).
    pub fn take_release(&mut self) -> Option<u32> {
        self.released.take()
    }

    pub fn focus_serial(&self) -> Option<u32> {
        self.focus_serial
    }

    /// Always drain a valid map right, even after keyboard release.
    /// Read it only for the current device, with the old map invalidated.
    pub fn dispatch_in<R>(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        live: Option<u32>,
        now: u64,
        pop: impl FnOnce() -> Option<R>,
        read: impl FnOnce(R, u32, u32) -> Result<Keymap, String>,
    ) -> Result<Option<KeyboardEvent>, String> {
        let error = |reason| td_alloc::string_in(admission, reason).unwrap_or_default();
        self.released = None;
        let active = live == Some(message.object);
        Ok(match keyboard_message(admission, message)? {
            KeyboardMessage::Map(format, size) => {
                let right = pop().ok_or_else(|| error("missing keymap descriptor"))?;
                if !active {
                    return Ok(None);
                }
                self.input.map = None;
                self.input.cancel_repeat();
                self.input.synchronized = false;
                self.held = Held::default();
                let result = read(right, format, size).map(|map| self.input.map = Some(map));
                Some(KeyboardEvent::Keymap(result))
            }
            _ if !active => None,
            KeyboardMessage::Enter(serial, surface, keys) => {
                if surface != SURFACE {
                    return Err(error("keyboard enter for unknown surface"));
                }
                self.input.focus_words_in(admission, keys)?;
                self.focus_serial = Some(serial);
                Some(KeyboardEvent::Focus(true))
            }
            KeyboardMessage::Leave(surface) => {
                if surface != SURFACE {
                    return Err(error("keyboard leave for unknown surface"));
                }
                self.input.focus(&[], false)?;
                self.focus_serial = None;
                self.held = Held::default();
                Some(KeyboardEvent::Focus(false))
            }
            KeyboardMessage::Modifiers(modifiers) => {
                let ready =
                    !self.input.synchronized && self.input.focused && self.input.map.is_some();
                let was = self.input.synchronized && self.input.focused;
                self.input.modifiers(modifiers);
                let held = self.input.map.as_ref().map(|map| map.held(modifiers));
                if ready {
                    self.held = held.unwrap_or_default();
                    Some(KeyboardEvent::Ready)
                } else if let Some(held) = held.filter(|held| was && *held != self.held) {
                    self.held = held;
                    Some(KeyboardEvent::Held(held))
                } else {
                    None
                }
            }
            KeyboardMessage::Timing(rate, delay) => {
                self.input.timing_in(rate, delay, now, admission)?;
                None
            }
            KeyboardMessage::Key(serial, key, pressed) => {
                match self.input.key_in(key, pressed, admission) {
                    Ok(Some(stroke)) => Some(KeyboardEvent::Key {
                        serial,
                        key,
                        stroke,
                    }),
                    Ok(None) => {
                        if !pressed
                            && self.input.focused
                            && self.input.synchronized
                            && self.input.map.is_some()
                        {
                            self.released = Some(key);
                        }
                        None
                    }
                    Err(detail) => Some(KeyboardEvent::Refused(detail)),
                }
            }
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum KeyboardMessage<'a> {
    Map(u32, u32),
    Enter(u32, u32, &'a [[u8; 4]]),
    Leave(u32),
    Key(u32, u32, bool),
    Modifiers(Modifiers),
    Timing(i32, i32),
}

/// The complete `wl_keyboard` v5 through v7 event schema.
pub fn keyboard_message<'a>(
    admission: &'a (dyn td_alloc::Reservations + Sync),
    message: &'a Message,
) -> Result<KeyboardMessage<'a>, String> {
    let error = |reason| td_alloc::string_in(admission, reason).unwrap_or_default();
    let mut cursor = Cursor::new_in(admission, &message.payload);
    let event = match message.opcode {
        0 => KeyboardMessage::Map(cursor.u32()?, cursor.u32()?),
        1 => {
            let serial = cursor.u32()?;
            let surface = cursor.u32()?;
            let bytes = cursor.u32()?;
            if bytes % 4 != 0 || bytes as usize / 4 > MAX_DOWN {
                return Err(error("keyboard enter array budget"));
            }
            KeyboardMessage::Enter(serial, surface, cursor.words(bytes as usize / 4)?)
        }
        2 => {
            cursor.u32()?;
            KeyboardMessage::Leave(cursor.u32()?)
        }
        3 => {
            let serial = cursor.u32()?;
            cursor.u32()?; // Server timestamps have an unrelated, wrapping epoch.
            let key = cursor.u32()?;
            let state = cursor.u32()?;
            if state > 1 {
                return Err(error("invalid keyboard state for v5-v7"));
            }
            KeyboardMessage::Key(serial, key, state == 1)
        }
        4 => {
            cursor.u32()?;
            KeyboardMessage::Modifiers(Modifiers {
                depressed: cursor.u32()?,
                latched: cursor.u32()?,
                locked: cursor.u32()?,
                group: cursor.u32()?,
            })
        }
        5 => KeyboardMessage::Timing(cursor.i32()?, cursor.i32()?),
        _ => return Err(error("unknown keyboard event")),
    };
    cursor.finish()?;
    Ok(event)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    impl Tag for bool {
        fn retired(self) -> bool {
            self
        }
    }

    #[test]
    fn frame_planning_checks_extent_and_prefers_an_exact_free_slot() {
        let plan = |buffers: &[Option<(usize, usize)>]| {
            frame_slot(20, 10, buffers, |b| *b).map(|(_, slot)| slot)
        };
        let same = Some((20, 10));
        let other = Some((10, 20));
        assert_eq!(plan(&[None, other, same]), Ok(FrameSlot::Reuse(2)));
        assert_eq!(plan(&[None, other, other]), Ok(FrameSlot::Replace(1)));
        assert_eq!(plan(&[other]), Ok(FrameSlot::Replace(0)));
        assert_eq!(plan(&[None, None]), Ok(FrameSlot::Create));
        assert_eq!(plan(&[None; BUFFERS]), Ok(FrameSlot::Wait));
        assert_eq!(plan(&[same; BUFFERS + 1]), Err("buffer budget"));
        for (width, height, error) in [
            (0, 1, "frame axis"),
            (1, usize::MAX, "frame axis"),
            (8192, 4097, "frame size"),
        ] {
            assert_eq!(
                frame_slot(width, height, &[()], |_| Some((width, height))),
                Err(error)
            );
        }
        assert!(frame_slot(8192, 4096, &[()], |_| None).is_ok());
    }

    #[test]
    fn retirement_preserves_each_event_schema_until_delete() {
        use Kind::*;
        let mut table = Objects::<bool>::default();
        assert!(table.retire(DISPLAY).is_err());
        table.retire(SYNC).unwrap();
        table.delete(SYNC).unwrap();
        for (kind, retired) in [
            (Pool, Retired),
            (Frame, Retired),
            (Buffer, RetiredBuffer),
            (Seat, RetiredSeat),
            (Keyboard, RetiredKeyboard),
            (Pointer, RetiredPointer),
            (
                DataDevice(Board::Clipboard),
                RetiredDataDevice(Board::Clipboard),
            ),
            (
                DataSource(Board::Primary),
                RetiredDataSource(Board::Primary),
            ),
            (DataSync(Board::Primary), RetiredDataSync(Board::Primary)),
        ] {
            let id = table.allocate(kind).unwrap();
            assert_eq!(id, DYNAMIC as u32);
            assert!(table.delete(id).is_err());
            assert!(table.set_tag(id, true).is_err());
            table.retire(id).unwrap();
            assert_eq!(table.get(id), Some(retired));
            assert!(table.retire(id).is_err());
            assert_eq!(table.get(id), Some(retired));
            table.delete(id).unwrap();
            assert!(table.delete(id).is_err());
        }
    }

    #[test]
    fn exhaustion_counts_retired_slots_and_reuses_only_acknowledged_ids() {
        let mut table = Objects::<bool>::default();
        assert!(table.allocate(Kind::Free).is_err());
        assert!(table.allocate(Kind::Retired).is_err());
        for id in DYNAMIC..OBJECTS {
            assert_eq!(table.allocate(Kind::App(false)), Ok(id as u32));
        }
        let last = (OBJECTS - 1) as u32;
        table.set_tag(last, true).unwrap();
        assert!(table.allocate(Kind::Frame).is_err());
        table.delete(last).unwrap();
        assert_eq!(table.allocate(Kind::Frame), Ok(last));
    }

    #[test]
    fn the_last_complete_proposal_applies_once_at_a_complete_serial() {
        let no = Alloc::new(0);
        let mut top = Toplevel::default();
        let stage = |top: &mut Toplevel, words: &[u32]| top.stage_in(&no, &event(0, words).payload);
        let apply = |top: &mut Toplevel, words: &[u32]| top.apply_in(&no, &event(0, words).payload);
        let proposal = |bytes| {
            let mut words = vec![1, 1, bytes];
            words.resize(3 + bytes as usize / 4, 0);
            words
        };
        stage(&mut top, &proposal(256)).unwrap();
        stage(&mut top, &[0, 3, 8, 4, 99]).unwrap();
        for bad in [
            &[0, 1, 4][..],
            &[1, 0, 0, 0],
            &proposal(260),
            &[0, 0, 2],
            &[u32::MAX, 0, 0],
        ] {
            assert_eq!(stage(&mut top, bad), Err(String::new()));
        }
        assert_eq!(apply(&mut top, &[1, 2]), Err(String::new()));
        assert!(!top.activated());
        assert_eq!(
            apply(&mut top, &[2]),
            Ok(Configure {
                serial: 2,
                size: Some((0, 3))
            })
        );
        assert!(top.activated());
        assert_eq!(
            apply(&mut top, &[3]),
            Ok(Configure {
                serial: 3,
                size: None
            })
        );
        assert!(top.activated());
        stage(&mut top, &[0, 0, 0]).unwrap();
        apply(&mut top, &[4]).unwrap();
        assert!(!top.activated());
    }

    fn global(id: u32, name: &str, version: u32) -> Vec<u8> {
        let mut body = crate::wire::Builder::new();
        body.u32(id);
        body.string(name).unwrap();
        body.u32(version);
        let mut bytes = body.message(2, 0).unwrap();
        crate::wire::take(&mut bytes).unwrap().unwrap().payload
    }

    #[test]
    fn startup_chooses_the_lowest_eligible_seat_and_opts_into_scale() {
        let unlimited = td_alloc::Alloc::UNLIMITED;
        let mut globals = Globals::default();
        for (id, name, v) in [(1, "wl_seat", 4), (3, "wl_compositor", 5)] {
            globals
                .announce_in(&unlimited, &global(id, name, v))
                .unwrap();
        }
        assert_eq!(
            globals.versions(true),
            Versions {
                compositor: 4,
                seat: None
            }
        );
        globals
            .announce_in(&unlimited, &global(4, "wl_compositor", 8))
            .unwrap();
        globals
            .announce_in(&unlimited, &global(7, "wl_seat", 12))
            .unwrap();
        assert_eq!(
            globals.versions(false),
            Versions {
                compositor: 4,
                seat: Some(7)
            }
        );
        globals
            .announce_in(&unlimited, &global(5, "wl_seat", 5))
            .unwrap();
        assert_eq!(
            globals.versions(true),
            Versions {
                compositor: 6,
                seat: Some(5)
            }
        );
    }

    fn advertised() -> Globals {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut globals = Globals::default();
        for (id, name, version) in [
            (1, "wl_compositor", 4),
            (2, "wl_shm", 1),
            (3, "xdg_wm_base", 1),
            (4, "wl_seat", 5),
            (5, "wl_data_device_manager", 3),
            (6, "zwp_primary_selection_device_manager_v1", 1),
        ] {
            globals
                .announce_in(&storage, &global(id, name, version))
                .unwrap();
        }
        globals
    }

    #[derive(Default)]
    struct Stream {
        right: Option<u32>,
        pops: usize,
        fail_pong: bool,
        sent: usize,
    }

    impl EventStream for Stream {
        type Right = u32;
        fn request(&mut self, request: Request<'_>) -> Result<(), String> {
            self.sent += 1;
            if self.fail_pong {
                assert_eq!(request, Request::Words(WM, 3, &[27]));
                return Err("transport".into());
            }
            Ok(())
        }
        fn pop_right(&mut self) -> Option<u32> {
            self.pops += 1;
            self.right.take()
        }
        fn keymap(right: u32, format: u32, size: u32) -> Result<Keymap, String> {
            assert_eq!((right, format, size), (42, 1, 7));
            Err("invalid keymap".into())
        }
    }

    #[test]
    fn routing_validates_before_popping_and_drops_a_retired_sources_destination() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut router = Router {
            globals: &mut advertised(),
            objects: &mut Objects::<bool>::default(),
            seat: &mut Seat::default(),
            presentation: &mut Presentation::default(),
            cursor: None,
            surface: &mut SurfaceState::default(),
        };
        let mut stream = Stream {
            right: Some(42),
            ..Default::default()
        };
        let mut sync = event(0, &[1]);
        sync.object = SYNC;
        router.route_in(&storage, &sync, 0, &mut stream).unwrap();
        let mut caps = event(0, &[2]);
        caps.object = router.seat.id.unwrap();
        router.route_in(&storage, &caps, 0, &mut stream).unwrap();
        let mut map = event(0, &[1]);
        map.object = router.seat.keyboard.unwrap();
        assert!(router.route_in(&storage, &map, 0, &mut stream).is_err());
        assert_eq!(stream.pops, 0);
        map.payload.extend_from_slice(&7u32.to_ne_bytes());
        assert!(matches!(router.route_in(&storage, &map, 0, &mut stream),
            Ok(Route::Deliver(Handled::Keyboard(KeyboardEvent::Keymap(Err(error))))) if error == "invalid keymap"));
        assert_eq!(stream.pops, 1);
        let board = Board::Clipboard;
        let source = router
            .seat
            .selections
            .publish_in(&storage, router.objects, board, 3, |_| Ok(()))
            .unwrap();
        let mut body = crate::wire::Builder::new();
        body.string("text/plain").unwrap();
        let mut bytes = body.message(source, board.send()).unwrap();
        let send = crate::wire::take(&mut bytes).unwrap().unwrap();
        stream.right = Some(43);
        assert!(matches!(
            router.route_in(&storage, &send, 0, &mut stream),
            Ok(Route::Deliver(Handled::Clipboard(ClipboardEvent::Send(43))))
        ));
        let mut cancel = event(2, &[]);
        cancel.object = source;
        assert!(matches!(
            router.route_in(&storage, &cancel, 0, &mut stream),
            Ok(Route::Deliver(Handled::Clipboard(
                ClipboardEvent::Cancelled
            )))
        ));
        assert_eq!(router.seat.selections.source(board), None);
        stream.right = Some(44);
        assert!(matches!(
            router.route_in(&storage, &send, 0, &mut stream),
            Ok(Route::Deliver(Handled::Done))
        ));
        assert_eq!((stream.pops, stream.right), (3, None));
    }

    #[test]
    fn routing_consumes_valid_callbacks_and_cursor_releases_once() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut objects = Objects::<bool>::default();
        let mut cursor =
            CursorImage::create_in(&storage, &mut objects, &(), 2, 3, |_, _, _, _| Ok(())).unwrap();
        let (_, buffer) = cursor.ids();
        let frame = objects.allocate(Kind::Frame).unwrap();
        let mut state = Presentation::default();
        state.submitted(77, frame);
        let mut router = Router {
            globals: &mut Globals::default(),
            objects: &mut objects,
            seat: &mut Seat::default(),
            surface: &mut SurfaceState::default(),
            presentation: &mut state,
            cursor: Some(&mut cursor),
        };
        let mut message = event(0, &[]);
        message.object = frame;
        assert!(router
            .route_in(&storage, &message, 0, &mut Stream::default())
            .is_err());
        assert_eq!(router.presentation.callback, Some(frame));
        message.payload = 1u32.to_ne_bytes().to_vec();
        assert!(matches!(
            router.route_in(&storage, &message, 0, &mut Stream::default()),
            Ok(Route::Deliver(Handled::FrameDone))
        ));
        assert_eq!(router.presentation.callback, None);
        assert_eq!(router.objects.get(frame), Some(Kind::Retired));
        assert!(router
            .route_in(&storage, &message, 0, &mut Stream::default())
            .is_err());
        message.object = buffer;
        assert!(router
            .route_in(&storage, &message, 0, &mut Stream::default())
            .is_err());
        message.payload.clear();
        assert!(matches!(
            router.route_in(&storage, &message, 0, &mut Stream::default()),
            Ok(Route::Deliver(Handled::Done))
        ));
        assert_eq!(
            router
                .route_in(&storage, &message, 0, &mut Stream::default())
                .unwrap_err(),
            "unexpected cursor buffer release"
        );
        assert_eq!(router.presentation.presented, Some(77));
    }

    #[test]
    fn only_a_live_pointer_enter_requests_a_cursor_before_delivery() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut router = Router {
            globals: &mut advertised(),
            objects: &mut Objects::<bool>::default(),
            seat: &mut Seat::default(),
            presentation: &mut Presentation::default(),
            cursor: None,
            surface: &mut SurfaceState::default(),
        };
        let mut sync = event(0, &[1]);
        sync.object = SYNC;
        router
            .route_in(&storage, &sync, 0, &mut Stream::default())
            .unwrap();
        let mut caps = event(0, &[1]);
        caps.object = router.seat.id.unwrap();
        assert!(matches!(
            router.route_in(&storage, &caps, 0, &mut Stream::default()),
            Ok(Route::Deliver(Handled::Capabilities {
                pointer: true,
                keyboard: false
            }))
        ));
        let mut enter = event(0, &[42, SURFACE, 0, 0]);
        enter.object = router.seat.pointer.unwrap();
        assert!(matches!(
            router.route_in(&storage, &enter, 0, &mut Stream::default()),
            Ok(Route::ShowCursor(Handled::Pointer(
                crate::pointer::Event::Enter { serial: 42, .. }
            )))
        ));
        assert_eq!(router.seat.enter, Some(42));
        caps.payload = 0u32.to_ne_bytes().to_vec();
        router
            .route_in(&storage, &caps, 0, &mut Stream::default())
            .unwrap();
        assert!(matches!(
            router.route_in(&storage, &enter, 0, &mut Stream::default()),
            Ok(Route::Deliver(Handled::Done))
        ));
        assert_eq!(router.seat.enter, None);
        enter.payload.clear();
        assert!(router
            .route_in(&storage, &enter, 0, &mut Stream::default())
            .is_err());
    }

    #[test]
    fn routing_sends_pongs_only_after_binding_and_forwards_cursor_work_once() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut router = Router {
            globals: &mut advertised(),
            objects: &mut Objects::<bool>::default(),
            seat: &mut Seat::default(),
            presentation: &mut Presentation::default(),
            cursor: None,
            surface: &mut SurfaceState::default(),
        };
        let mut ping = event(0, &[27]);
        ping.object = WM;
        assert!(router
            .route_in(&storage, &ping, 0, &mut Stream::default())
            .is_err());
        let mut sync = event(0, &[1]);
        sync.object = SYNC;
        assert!(matches!(
            router.route_in(&storage, &sync, 0, &mut Stream::default()),
            Ok(Route::Deliver(Handled::Bound))
        ));
        let mut stream = Stream {
            fail_pong: true,
            ..Default::default()
        };
        let result = router.route_in(&storage, &ping, 0, &mut stream);
        assert_eq!(stream.sent, 1);
        assert_eq!(result.unwrap_err(), "transport");
        let mut format = event(0, &[0]);
        format.object = SHM;
        assert!(matches!(
            router.route_in(&storage, &format, 0, &mut Stream::default()),
            Ok(Route::ShowCursor(Handled::Done))
        ));
        assert!(matches!(
            router.route_in(&storage, &format, 0, &mut Stream::default()),
            Ok(Route::Deliver(Handled::Done))
        ));
    }

    #[test]
    fn primary_removal_leaves_clipboard_live_and_a_failed_seat_release_keeps_its_name() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut globals = advertised();
        globals.want_primary();
        let mut slots = Objects::<bool>::default();
        let mut seat = Seat::default();
        let mut sync = event(0, &[0]);
        sync.object = SYNC;
        globals
            .complete_in(&storage, &sync, &mut slots, &mut seat, false, |_| Ok(()))
            .unwrap();
        let mut removed = event(1, &[6]);
        removed.object = REGISTRY;
        assert!(matches!(
            globals.removed_in::<_, ()>(
                &storage,
                &removed,
                &mut slots,
                &mut seat,
                |_, _, _| Ok(())
            ),
            Ok(Handled::Primary(ClipboardEvent::Released))
        ));
        assert_eq!(seat.selections.active_manager(Board::Clipboard), Some(5));
        assert_eq!(seat.selections.active_manager(Board::Primary), None);
        removed.payload = 4u32.to_ne_bytes().to_vec();
        let id = seat.id;
        let result = globals.removed_in::<_, ()>(
            &storage,
            &removed,
            &mut slots,
            &mut seat,
            |object, _, _| {
                if Some(object) == id {
                    Err("release".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result.unwrap_err(), "release");
        assert_eq!(globals.name(4), Some("wl_seat"));
        assert!(globals.required().contains(&4));
    }

    #[test]
    fn binding_waits_for_the_last_requested_selection_and_rejects_duplicate_sync() {
        let storage = td_alloc::Alloc::UNLIMITED;
        for (primary, fail) in [(false, false), (true, false), (true, true)] {
            let mut globals = advertised();
            if primary {
                globals.want_primary();
            }
            let mut slots = Objects::<bool>::default();
            let mut seat = Seat::default();
            let mut message = event(0, &[]);
            message.object = SYNC;
            assert!(globals
                .complete_in(&storage, &message, &mut slots, &mut seat, false, |_| Ok(()))
                .is_err());
            assert_eq!(slots.get(SYNC), Some(Kind::Fixed));
            message.payload = 0u32.to_ne_bytes().to_vec();
            let mut count = 0;
            let result =
                globals.complete_in(&storage, &message, &mut slots, &mut seat, false, |_| {
                    count += 1;
                    if fail && count == 11 {
                        Err("send".into())
                    } else {
                        Ok(())
                    }
                });
            assert_eq!(count, if primary { 11 } else { 9 });
            assert_eq!(result.is_err(), fail);
            assert_eq!(globals.bound(), !fail);
            assert_eq!(slots.get(SYNC), Some(Kind::Retired));
            assert_eq!(seat.selections.active_manager(Board::Clipboard), Some(5));
            assert_eq!(
                seat.selections.active_manager(Board::Primary),
                (primary && !fail).then_some(6)
            );
            globals.want_primary();
            assert!(globals
                .complete_in(&storage, &message, &mut slots, &mut seat, false, |_| Ok(()))
                .is_err());
        }
    }

    #[test]
    fn initialization_stops_at_the_first_failed_request_before_publishing_later_ids() {
        let storage = td_alloc::Alloc::UNLIMITED;
        for stop in 0..=7 {
            let mut globals = Globals::default();
            let mut slots = Objects::<bool>::default();
            for (id, name, version) in [
                (31, "wl_compositor", 6),
                (9, "wl_shm", 1),
                (40, "xdg_wm_base", 1),
                (5, "wl_seat", 8),
            ] {
                globals
                    .announce_in(&storage, &global(id, name, version))
                    .unwrap();
            }
            let mut count = 0;
            let result = globals.initialize_in(&storage, &mut slots, true, |request| {
                let expected = [
                    Request::Bind {
                        global: 31,
                        name: "wl_compositor",
                        version: 6,
                        id: 4,
                    },
                    Request::Bind {
                        global: 9,
                        name: "wl_shm",
                        version: 1,
                        id: 5,
                    },
                    Request::Bind {
                        global: 40,
                        name: "xdg_wm_base",
                        version: 1,
                        id: 6,
                    },
                    Request::Words(4, 0, &[7]),
                    Request::Words(6, 2, &[8, 7]),
                    Request::Words(8, 1, &[9]),
                    Request::Bind {
                        global: 5,
                        name: "wl_seat",
                        version: 7,
                        id: 10,
                    },
                ];
                assert_eq!(expected.get(count), Some(&request));
                count += 1;
                if count > stop {
                    Err(String::new())
                } else {
                    Ok(())
                }
            });
            assert_eq!(count, (stop + 1).min(7));
            if stop == 7 {
                assert_eq!(result, Ok(Some(10)));
                assert_eq!(globals.required(), [31, 9, 40, 5]);
            } else {
                assert!(result.is_err());
                assert_eq!(globals.required().len(), stop.min(3));
            }
            assert_eq!(
                slots.get(10),
                Some(if stop >= 6 { Kind::Seat } else { Kind::Free })
            );
        }
    }

    #[test]
    fn malformed_removals_keep_the_slot_and_global_until_complete() {
        let mut objects = Objects::<bool>::default();
        let alloc = td_alloc::Alloc::UNLIMITED;
        let id = objects.allocate(Kind::Buffer).unwrap();
        objects.retire(id).unwrap();
        assert!(objects.display_in(&alloc, &event(1, &[id, 0])).is_err());
        assert_eq!(objects.get(id), Some(Kind::RetiredBuffer));
        objects.display_in(&alloc, &event(1, &[id])).unwrap();
        assert_eq!(objects.get(id), Some(Kind::Free));

        let mut globals = Globals::default();
        globals
            .announce_in(&alloc, &global(4, "wl_seat", 7))
            .unwrap();
        globals
            .bind_in(&alloc, "wl_seat", 7, 10, |_| Ok(()))
            .unwrap();
        let (name, version) = Board::Primary.global();
        globals
            .announce_in(&alloc, &global(8, name, version))
            .unwrap();
        let remove = |globals: &mut Globals, words: &[u32]| {
            let mut message = event(1, words);
            message.object = REGISTRY;
            globals.withdraw_in(&alloc, &message, true, |board| {
                (board == Board::Primary).then_some(8)
            })
        };
        assert!(remove(&mut globals, &[8, 0]).is_err());
        assert_eq!(globals.name(8), Some(name));
        assert_eq!(
            remove(&mut globals, &[8]),
            Ok(Removal::Manager(Board::Primary))
        );
        assert_eq!(globals.name(8), None);
        assert_eq!(remove(&mut globals, &[4]), Ok(Removal::Seat(4)));
        assert_eq!(globals.name(4), Some("wl_seat"));
        assert_eq!(globals.required(), [4]);
    }

    #[test]
    fn word_and_toplevel_requests_check_storage_through_the_last_field() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let none = td_alloc::Alloc::new(0);
        for (request, expected, opcode) in [
            (Request::Title("title"), "title", 2),
            (Request::AppId("term"), "term", 3),
        ] {
            let mut bytes = request.encode_in(&storage).unwrap();
            let message = crate::wire::take(&mut bytes).unwrap().unwrap();
            assert_eq!((message.object, message.opcode), (TOPLEVEL, opcode));
            let mut cursor = Cursor::new(&message.payload);
            assert_eq!(cursor.string_ref(), Ok(expected));
            assert_eq!(cursor.finish(), Ok(()));
        }
        for words in [&[][..], &[7, 11]] {
            assert_eq!(
                Request::Words(8, 6, words).encode_in(&none),
                Err(String::new())
            );
            let mut bytes = Request::Words(8, 6, words).encode_in(&storage).unwrap();
            let message = crate::wire::take(&mut bytes).unwrap().unwrap();
            assert_eq!((message.object, message.opcode), (8, 6));
            let mut cursor = Cursor::new(&message.payload);
            for word in words {
                assert_eq!(cursor.u32(), Ok(*word));
            }
            assert_eq!(cursor.finish(), Ok(()));
        }
        assert!(Request::Words(8, 6, &vec![1; 16384])
            .encode_in(&storage)
            .is_err());
    }

    #[test]
    fn description_uses_one_admitted_request_with_the_main_surface() {
        let mut success = false;
        for attempts in 0..8 {
            let policy = Alloc::new(attempts);
            let encoded = Request::Description(27, "text").encode_in(&policy);
            let Ok(mut bytes) = encoded else { continue };
            assert!(attempts > 0);
            let message = crate::wire::take(&mut bytes).unwrap().unwrap();
            assert!(bytes.is_empty());
            assert_eq!((message.object, message.opcode), (27, 0));
            let mut cursor = Cursor::new(&message.payload);
            assert_eq!(cursor.u32(), Ok(SURFACE));
            assert_eq!(cursor.string_ref(), Ok("text"));
            assert_eq!(cursor.finish(), Ok(()));
            success = true;
            break;
        }
        assert!(success);
        let storage = Alloc::UNLIMITED;
        assert!(Request::Description(27, "text").encode_in(&storage).is_ok());
    }
    #[test]
    fn descriptions_follow_the_bound_optional_global() {
        let storage = Alloc::UNLIMITED;
        let mut globals = Globals::default();
        let mut objects = Objects::default();
        let mut sent = Vec::new();
        let mut try_bind = |globals: &mut Globals, tag| {
            globals.description_in(&storage, &mut objects, tag, |request| {
                sent.push(request);
                Ok(())
            })
        };
        assert_eq!(try_bind(&mut globals, Some(false)), Ok(None));
        globals
            .announce_in(&storage, &global(14, "td_visible_text_v1", 2))
            .unwrap();
        assert_eq!(try_bind(&mut globals, None), Ok(None));
        let id = try_bind(&mut globals, Some(false)).unwrap().unwrap();
        assert_eq!(try_bind(&mut globals, Some(false)), Ok(Some(id)));
        assert_eq!(try_bind(&mut globals, None), Ok(None));
        assert!(!globals.withdrawn(14));
        assert_eq!(try_bind(&mut globals, Some(false)), Ok(None));
        globals
            .announce_in(&storage, &global(25, "td_visible_text_v1", 1))
            .unwrap();
        assert_eq!(try_bind(&mut globals, Some(false)), Ok(None));
        globals
            .announce_in(&storage, &global(14, "td_visible_text_v1", 1))
            .unwrap();
        assert_eq!(try_bind(&mut globals, Some(false)), Ok(None));
        assert_eq!(
            sent,
            [Request::Bind {
                global: 14,
                name: "td_visible_text_v1",
                version: 1,
                id
            }]
        );
        assert_eq!(objects.get(id), Some(Kind::App(false)));
    }

    #[test]
    fn failed_description_bind_never_enables_the_object() {
        let storage = Alloc::UNLIMITED;
        let mut globals = Globals::default();
        globals
            .announce_in(&storage, &global(14, "td_visible_text_v1", 1))
            .unwrap();
        let result = globals.description_in(&storage, &mut Objects::default(), Some(false), |_| {
            Err("disconnected".into())
        });
        assert_eq!(result, Err("disconnected".into()));
        assert!(matches!(globals.visible_text, Description::Unbound));
    }

    #[test]
    fn registry_bind_has_four_fields_or_fails_before_transmission() {
        let make = |admission: &td_alloc::Alloc| {
            Request::Bind {
                global: 5,
                name: "wl_seat",
                version: 7,
                id: 10,
            }
            .encode_in(admission)
        };
        assert_eq!(make(&td_alloc::Alloc::new(0)), Err(String::new()));
        let unlimited = td_alloc::Alloc::UNLIMITED;
        let mut bytes = make(&unlimited).unwrap();
        let m = crate::wire::take(&mut bytes).unwrap().unwrap();
        assert_eq!((m.object, m.opcode), (REGISTRY, 0));
        let mut cursor = Cursor::new(&m.payload);
        assert_eq!(cursor.u32(), Ok(5));
        assert_eq!(cursor.string_ref(), Ok("wl_seat"));
        assert_eq!(cursor.u32(), Ok(7));
        assert_eq!(cursor.u32(), Ok(10));
        assert_eq!(cursor.finish(), Ok(()));
    }

    #[test]
    fn binds_reserve_before_send_and_keep_required_names_until_release() {
        let unlimited = td_alloc::Alloc::UNLIMITED;
        let none = td_alloc::Alloc::new(0);
        let mut globals = Globals::default();
        for (id, v) in [(12, 5), (8, 7), (1, 4)] {
            globals
                .announce_in(&unlimited, &global(id, "seat", v))
                .unwrap();
        }
        let mut sent = Vec::new();
        assert!(globals
            .bind_in(&none, "seat", 5, 17, |request| {
                sent.push(request);
                Ok(())
            })
            .is_err());
        assert!(globals
            .bind_in(&unlimited, "seat", 8, 17, |request| {
                sent.push(request);
                Ok(())
            })
            .is_err());
        assert!(sent.is_empty());
        assert!(globals
            .bind_in(&unlimited, "seat", 5, 17, |request| {
                sent.push(request);
                Err(String::new())
            })
            .is_err());
        assert!(globals.required().is_empty());
        globals
            .bind_in(&none, "seat", 5, 17, |request| {
                sent.push(request);
                Ok(())
            })
            .unwrap();
        for minimum in [4, 5] {
            globals
                .bind_in(&unlimited, "seat", minimum, 17, |request| {
                    sent.push(request);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(
            sent,
            [(8, 5), (8, 5), (1, 4), (8, 5)].map(|(global, version)| Request::Bind {
                global,
                name: "seat",
                version,
                id: 17,
            })
        );
        assert_eq!(globals.required(), [8, 1, 8]);
        assert!(!globals.withdrawn(12));
        assert_eq!(globals.name(12), None);
        assert!(globals.withdrawn(8));
        assert_eq!(globals.name(8), Some("seat"));
        globals.remove(8);
        assert_eq!(globals.name(8), None);
        assert_eq!(globals.required(), [1]);
    }

    #[test]
    fn globals_admit_only_complete_entries_and_keep_registry_order() {
        let mut globals = Globals::default();
        let first = global(9, "wl_seat", 6);
        for attempts in 0..=1 {
            assert_eq!(
                globals.announce_in(&Alloc::new(attempts), &first),
                Err(String::new())
            );
            assert_eq!(globals.name(9), None);
        }
        let unlimited = Alloc::UNLIMITED;
        let mut trailing = first.clone();
        trailing.push(0);
        assert!(globals.announce_in(&unlimited, &trailing).is_err());
        assert!(globals.advertised().next().is_none());
        globals.announce_in(&Alloc::new(2), &first).unwrap();
        globals
            .announce_in(&unlimited, &global(3, "wl_seat", 4))
            .unwrap();
        globals
            .announce_in(&unlimited, &global(7, "wl_shm", 1))
            .unwrap();
        assert_eq!(
            globals.announce_in(&Alloc::new(0), &global(7, "other", 2)),
            Err(String::new())
        );
        assert!(globals
            .advertised()
            .eq([("wl_seat", 4), ("wl_shm", 1), ("wl_seat", 6)]));
        assert_eq!(globals.find("wl_seat", 5), Some((9, 6)));
        assert_eq!(globals.find("wl_seat", 4), Some((3, 4)));
        globals.remove(3);
        assert_eq!(globals.find("wl_seat", 4), Some((9, 6)));
    }

    #[test]
    fn removal_releases_one_slot_at_the_registry_ceiling() {
        let mut globals = Globals::default();
        let unlimited = Alloc::UNLIMITED;
        for id in (1..=GLOBALS as u32).rev() {
            globals
                .announce_in(&unlimited, &global(id, "name", 1))
                .unwrap();
        }
        let extra = global(1000, &"a".repeat(NAME_BYTES), 1);
        assert!(globals.announce_in(&unlimited, &extra).is_err());
        globals.remove(1);
        globals.announce_in(&unlimited, &extra).unwrap();
        assert_eq!(globals.advertised().count(), GLOBALS);
    }

    #[test]
    fn surface_effects_require_complete_events_and_respect_opt_in() {
        let mut state = SurfaceState::default();
        let none = td_alloc::Alloc::new(0);
        let handle = |state: &mut SurfaceState, object, opcode, words: &[u32], bound| {
            let mut message = event(opcode, words);
            message.object = object;
            state.handle_in(&none, &message, bound)
        };
        assert!(handle(&mut state, SHM, 0, &[0], false).is_err());
        assert!(handle(&mut state, SHM, 0, &[0, 1], true).is_err());
        assert!(!state.argb && !state.xrgb);
        assert_eq!(
            handle(&mut state, SHM, 0, &[0], true),
            Ok(SurfaceEvent::ShowCursor)
        );
        assert_eq!(
            handle(&mut state, SHM, 0, &[0], true),
            Ok(SurfaceEvent::Done)
        );
        assert_eq!(
            handle(&mut state, SHM, 0, &[1], true),
            Ok(SurfaceEvent::Done)
        );
        assert!(state.xrgb && state.argb);
        assert!(handle(&mut state, SURFACE, 2, &[3], true).is_err());
        assert_eq!(state.buffer_scale(), 1);
        state.prefer_buffer_scale = true;
        assert_eq!(
            handle(&mut state, SURFACE, 2, &[3], false),
            Ok(SurfaceEvent::Done)
        );
        assert!(handle(&mut state, SURFACE, 2, &[4, 5], true).is_err());
        assert_eq!(state.buffer_scale(), 3);
        assert!(handle(&mut state, TOPLEVEL, 1, &[1], true).is_err());
        assert_eq!(
            handle(&mut state, WM, 0, &[8], true),
            Ok(SurfaceEvent::Pong(8))
        );
    }

    #[test]
    fn routes_completions_only_for_their_exact_slot_and_schema() {
        let none = td_alloc::Alloc::new(0);
        let mut slots = Objects::<bool>::default();
        let seat = slots.allocate(Kind::Seat).unwrap();
        let frame = slots.allocate(Kind::Frame).unwrap();
        let cursor = slots.allocate(Kind::CursorSurface).unwrap();
        let buffer = slots.allocate(Kind::Buffer).unwrap();
        let barrier = slots.allocate(Kind::DataSync(Board::Primary)).unwrap();
        let check = |slots: &Objects<bool>, id, opcode, words: &[u32], scale| {
            let mut message = event(opcode, words);
            message.object = id;
            slots.route_in(&none, &message, Some(seat), Some(frame), scale)
        };
        for (id, action) in [
            (seat, ObjectEvent::Capabilities(7)),
            (frame, ObjectEvent::FrameDone),
            (barrier, ObjectEvent::Barrier(Board::Primary)),
        ] {
            assert_eq!(check(&slots, id, 0, &[7], false), Ok(action));
            assert_eq!(check(&slots, id, 0, &[7, 8], false), Err(String::new()));
        }
        let other = slots.allocate(Kind::Frame).unwrap();
        assert!(check(&slots, other, 0, &[7], false).is_err());
        assert!(check(&slots, cursor, 2, &[7], false).is_err());
        assert_eq!(
            check(&slots, cursor, 2, &[7], true),
            Ok(ObjectEvent::Ignore)
        );
        assert_eq!(
            check(&slots, buffer, 0, &[], false),
            Ok(ObjectEvent::BufferRelease)
        );
        slots.retire(buffer).unwrap();
        assert_eq!(
            check(&slots, buffer, 0, &[], false),
            Ok(ObjectEvent::Ignore)
        );
        assert!(check(&slots, buffer, 0, &[7], false).is_err());
        slots.retire(seat).unwrap();
        assert_eq!(check(&slots, seat, 0, &[7], false), Ok(ObjectEvent::Ignore));
        assert!(check(&slots, seat, 0, &[], false).is_err());
        slots.retire(barrier).unwrap();
        assert!(check(&slots, barrier, 0, &[7], false).is_err());
    }

    #[test]
    fn descriptor_preflight_validates_live_and_retired_objects_before_waiting() {
        let none = td_alloc::Alloc::new(0);
        let mut objects = Objects::<bool>::default();
        let text = [4, u32::from_ne_bytes(*b"a/b\0")];
        for (kind, opcode, words) in [
            (Kind::Keyboard, 0, [1, 40]),
            (
                Kind::DataSource(Board::Clipboard),
                Board::Clipboard.send(),
                text,
            ),
            (
                Kind::DataSource(Board::Primary),
                Board::Primary.send(),
                text,
            ),
        ] {
            let mut message = event(opcode, &words);
            message.object = objects.allocate(kind).unwrap();
            for retired in [false, true] {
                if retired {
                    objects.retire(message.object).unwrap();
                }
                assert_eq!(objects.needs_descriptor_in(&none, &message, None), Ok(true));
                message.payload.push(0);
                assert_eq!(
                    objects.needs_descriptor_in(&none, &message, None),
                    Err(String::new())
                );
                message.payload.pop();
            }
        }
        let mut offer = event(0, &text);
        offer.object = u32::MAX;
        for board in [Board::Clipboard, Board::Primary] {
            assert_eq!(
                objects.needs_descriptor_in(&none, &offer, Some(board)),
                Ok(false)
            );
            offer.payload.push(0);
            assert!(objects
                .needs_descriptor_in(&none, &offer, Some(board))
                .is_err());
            assert_eq!(objects.needs_descriptor_in(&none, &offer, None), Ok(false));
            offer.payload.pop();
        }
    }

    #[derive(Default)]
    struct Queue {
        reads: u32,
        missing: bool,
        app_right: bool,
        invalid: bool,
        checks: Vec<&'static str>,
        waits: usize,
        tick: Option<u64>,
        fail_tick: bool,
        delivered: Vec<(u64, Message)>,
        steps: Vec<&'static str>,
    }

    impl Events for Queue {
        fn read(&mut self) -> Result<Option<Message>, String> {
            self.reads += 1;
            Ok(Some(event(0, &[self.reads])))
        }
        fn client_descriptor(&mut self, _: &Message) -> Result<bool, String> {
            self.checks.push("client");
            if self.invalid {
                return Err("schema".into());
            }
            Ok(!self.app_right)
        }
        fn app_descriptor(&mut self, _: &Message) -> Result<bool, String> {
            self.checks.push("app");
            Ok(self.app_right)
        }
        fn descriptors(&mut self) -> usize {
            self.checks.push("count");
            usize::from(!self.missing)
        }
        fn cancel_repeat(&mut self) {
            self.checks.push("cancel");
        }
        fn descriptor_wait(&mut self) {
            self.checks.push("wait");
            self.waits += 1;
        }
        fn tick(&mut self, now: u64) -> Result<(), String> {
            self.steps.push("tick");
            if self.fail_tick {
                return Err("tick failed".into());
            }
            self.tick = Some(now);
            Ok(())
        }
        fn event(&mut self, message: Message) -> Result<(), String> {
            self.steps.push("event");
            self.delivered.push((self.tick.take().unwrap(), message));
            Ok(())
        }
        fn closed(&mut self) -> bool {
            !self.delivered.is_empty()
        }
    }

    impl Turns for Queue {
        type Deadline = Duration;
        fn request(&mut self, id: u32, opcode: u16, words: &[u32]) -> Result<(), String> {
            assert_eq!(id, DISPLAY);
            match opcode {
                1 => {
                    assert_eq!(words, [REGISTRY]);
                    self.steps.push("registry");
                }
                _ => {
                    assert_eq!((opcode, words), (0, &[SYNC][..]));
                    self.steps.push("sync");
                }
            }
            Ok(())
        }
        fn begin(&mut self, budget: Duration, idle: Duration) -> Result<(), String> {
            assert_eq!(budget, Duration::from_secs(2));
            assert_eq!(idle, Duration::from_millis(30));
            self.steps.push("begin");
            Ok(())
        }
        fn end(&mut self, now: u64, idle: bool) -> Result<(), String> {
            assert_eq!(now, 7);
            self.steps.push(if idle { "idle" } else { "busy" });
            Ok(())
        }
        fn retry_cursor(&mut self) -> Result<(), String> {
            self.steps.push("cursor");
            Ok(())
        }
        fn draw(&mut self) -> Result<(), String> {
            self.steps.push("draw");
            Ok(())
        }
        fn retries(&mut self) -> [crate::present::Retry<Duration>; 2] {
            let mut cursor = crate::present::Retry::default();
            cursor.defer(|_| Duration::from_millis(9));
            [Default::default(), cursor]
        }
        fn wait(&mut self) -> Duration {
            Duration::from_millis(20)
        }
        fn set_wait(&mut self, wait: Duration) {
            assert_eq!(wait, Duration::from_millis(9));
            self.steps.push("wait");
        }
        fn read_more(&mut self) -> Result<(), String> {
            assert!(self.missing);
            self.steps.push("read");
            self.missing = false;
            Ok(())
        }
    }

    #[test]
    fn parked_turn_draws_before_reading_and_a_closing_turn_never_reads() {
        let mut queue = Queue {
            missing: true,
            ..Default::default()
        };
        run_in(
            &td_alloc::Alloc::new(0),
            &mut queue,
            Duration::from_secs(2),
            Duration::from_millis(30),
            || Duration::from_millis(7),
            Some,
        )
        .unwrap();
        assert_eq!(
            queue.steps,
            [
                "registry", "sync", "begin", "busy", "cursor", "draw", "wait", "read", "begin",
                "tick", "event", "idle", "cursor", "draw", "wait"
            ]
        );
        assert_eq!((queue.reads, queue.waits), (1, 1));
    }

    #[test]
    fn a_failed_tick_stops_before_delivery_draw_or_wait() {
        let mut queue = Queue {
            fail_tick: true,
            ..Default::default()
        };
        assert_eq!(
            run_in(
                &td_alloc::Alloc::new(0),
                &mut queue,
                Duration::from_secs(2),
                Duration::from_millis(30),
                || Duration::from_millis(7),
                Some
            )
            .unwrap_err(),
            "tick failed"
        );
        assert_eq!(queue.steps, ["registry", "sync", "begin", "tick"]);
        assert!(queue.delivered.is_empty());
    }

    #[test]
    fn preflight_precedes_count_and_repeat_cancellation_precedes_the_app_wait() {
        let none = td_alloc::Alloc::new(0);
        for app_right in [false, true] {
            let mut events = Queue {
                missing: true,
                app_right,
                ..Default::default()
            };
            let mut dispatch = Dispatch::default();
            dispatch
                .drain_in(
                    &none,
                    &mut events,
                    || Duration::ZERO,
                    Duration::from_secs(1),
                )
                .unwrap();
            let mut expected = vec!["client"];
            if app_right {
                expected.push("app");
            }
            expected.extend(["count", "cancel", "wait"]);
            assert_eq!(events.checks, expected);
            assert!(events.delivered.is_empty());
        }
        let mut invalid = Queue {
            invalid: true,
            ..Default::default()
        };
        assert_eq!(
            Dispatch::default()
                .drain_in(
                    &none,
                    &mut invalid,
                    || Duration::ZERO,
                    Duration::from_secs(1)
                )
                .unwrap_err(),
            "schema"
        );
        assert_eq!(invalid.checks, ["client"]);
        assert!(invalid.delivered.is_empty());
    }

    #[test]
    fn draining_parks_in_order_and_stops_after_a_closing_event() {
        let none = td_alloc::Alloc::new(0);
        let mut dispatch = Dispatch::default();
        let mut events = Queue {
            missing: true,
            ..Default::default()
        };
        let ms = Duration::from_millis;
        for time in [1, 2] {
            dispatch
                .drain_in(&none, &mut events, || ms(time), ms(5))
                .unwrap();
            assert!(!dispatch.idle());
        }
        assert_eq!((events.reads, events.waits), (1, 2));
        events.missing = false;
        dispatch
            .drain_in(&none, &mut events, || ms(5), ms(5))
            .unwrap();
        assert_eq!(events.delivered, [(5, event(0, &[1]))]);
        assert_eq!(events.reads, 1);
        events.missing = true;
        let mut clock = [ms(6), ms(11)].into_iter();
        assert_eq!(
            dispatch.drain_in(&none, &mut events, || clock.next().unwrap(), ms(5)),
            Err(String::new())
        );
        assert_eq!(events.waits, 2);
        assert_eq!(millis_in(&none, Duration::MAX), Err(String::new()));
    }

    #[test]
    fn parked_event_holds_wire_order_and_one_deadline_across_turns() {
        let mut queue = Dispatch::default();
        let none = td_alloc::Alloc::new(0);
        let timeout = Duration::from_secs(5);
        let mut reads = 0;
        let mut read = || {
            reads += 1;
            Ok(Some(event(0, &[reads])))
        };
        for time in [4, 5, 8] {
            queue.begin_turn();
            assert_eq!(
                queue
                    .front(&none, &mut read, || Duration::from_secs(time), timeout)
                    .unwrap(),
                Some(&event(0, &[1]))
            );
            assert!(!queue.idle());
            assert_eq!(
                queue.remaining(Duration::from_secs(time)),
                Ok(Some(Duration::from_secs(9 - time)))
            );
        }
        assert_eq!(
            queue.remaining(Duration::from_secs(9)),
            Err("Wayland descriptor deadline")
        );
        assert_eq!(
            queue.front(&none, &mut read, || Duration::from_secs(9), timeout),
            Err(String::new())
        );
        assert_eq!(reads, 1);
    }

    #[test]
    fn turn_wait_combines_retry_and_descriptor_deadlines_only_when_reading() {
        let mut queue = Dispatch::default();
        let seconds = Duration::from_secs;
        let mut frame = crate::present::Retry::default();
        let mut cursor = crate::present::Retry::default();
        frame.defer(|_| seconds(5));
        cursor.defer(|_| seconds(3));
        let finish = |queue: &Dispatch, closed, wait, now| {
            queue.finish_turn(
                closed,
                seconds(wait),
                seconds(10),
                [frame, cursor],
                Some,
                || seconds(now),
            )
        };
        assert_eq!(finish(&queue, false, 9, 0).unwrap().wait, seconds(3));
        assert_eq!(finish(&queue, false, 1, 0).unwrap().wait, seconds(1));
        queue
            .front(
                &td_alloc::Alloc::new(0),
                || Ok(Some(event(0, &[]))),
                || seconds(0),
                seconds(6),
            )
            .unwrap();
        assert_eq!(
            finish(&queue, false, 9, 4),
            Ok(TurnWait {
                wait: seconds(2),
                read: true
            })
        );
        assert_eq!(
            finish(&queue, false, 9, 6),
            Err("Wayland descriptor deadline")
        );
        assert_eq!(
            finish(&queue, true, 9, 6),
            Ok(TurnWait {
                wait: seconds(3),
                read: false
            })
        );
        queue.take().unwrap();
        queue.processed = MESSAGES_PER_TURN;
        assert!(!finish(&queue, false, 9, 6).unwrap().read);
    }

    #[test]
    fn dispatch_stops_at_the_cap_without_reading_the_next_event() {
        let mut queue = Dispatch::default();
        let none = td_alloc::Alloc::new(0);
        let mut reads = 0;
        let mut read = || {
            reads += 1;
            Ok(Some(event(1, &[reads])))
        };
        for id in 1..=MESSAGES_PER_TURN {
            assert!(queue
                .front(&none, &mut read, || Duration::ZERO, Duration::from_secs(1))
                .unwrap()
                .is_some());
            assert_eq!(queue.take(), Some(event(1, &[id as u32])));
        }
        assert!(queue.full());
        assert!(!queue.idle());
        assert_eq!(
            queue.front(&none, &mut read, || Duration::ZERO, Duration::from_secs(1)),
            Ok(None)
        );
        assert_eq!(reads as usize, MESSAGES_PER_TURN);
        queue.begin_turn();
        assert_eq!(
            queue.front(
                &none,
                || Ok(None),
                || Duration::ZERO,
                Duration::from_secs(1)
            ),
            Ok(None)
        );
        assert!(queue.idle());
        assert_eq!(queue.remaining(Duration::ZERO), Ok(None));
    }

    #[test]
    fn fixed_event_sizes_are_exact_even_without_diagnostic_storage() {
        let none = td_alloc::Alloc::new(0);
        let empty = event(0, &[]);
        let single = event(0, &[123]);
        let double = event(0, &[123, 4]);
        assert_eq!(event_word(&none, &empty), Err(String::new()));
        assert_eq!(event_word(&none, &single), Ok(123));
        assert_eq!(event_word(&none, &double), Err(String::new()));
        assert_eq!(empty_event(&none, &empty), Ok(()));
        assert_eq!(empty_event(&none, &single), Err(String::new()));
    }

    #[test]
    fn scales_and_seats_are_checked_without_owning_input() {
        let none = td_alloc::Alloc::new(0);
        for valid in [1, i32::MAX as u32] {
            assert_eq!(preferred_scale_in(&none, &event(2, &[valid])), Ok(valid));
        }
        for bad in [
            event(2, &[]),
            event(2, &[0]),
            event(2, &[0x80000000]),
            event(2, &[1, 2]),
        ] {
            assert_eq!(preferred_scale_in(&none, &bad), Err(String::new()));
        }
        assert_eq!(
            seat_message(&none, &event(0, &[3])),
            Ok(SeatMessage::Capabilities(3))
        );
        assert_eq!(
            seat_message(&none, &event(1, &[2, u32::from_ne_bytes(*b"A\0\0\0")])),
            Ok(SeatMessage::Name)
        );
        for bad in [
            event(0, &[3, 0]),
            event(1, &[0]),
            event(1, &[1, 0, 1]),
            event(2, &[]),
        ] {
            assert_eq!(seat_message(&none, &bad), Err(String::new()));
        }
    }

    #[test]
    fn display_detail_is_borrowed_and_both_events_require_exact_bodies() {
        let none = td_alloc::Alloc::new(0);
        let unlimited = td_alloc::Alloc::UNLIMITED;
        let mut error = event(0, &[9, 3, 4, u32::from_ne_bytes(*b"bad\0")]);
        assert_eq!(
            display_message(&none, &error),
            Ok(DisplayMessage::ProtocolError {
                object: 9,
                code: 3,
                detail: "bad"
            })
        );
        let mut delete = event(1, &[23]);
        assert_eq!(
            display_message(&none, &delete),
            Ok(DisplayMessage::Delete(23))
        );
        for message in [&mut error, &mut delete] {
            message.payload.extend_from_slice(&[0; 4]);
            assert_eq!(display_message(&none, message), Err(String::new()));
            assert!(display_message(&unlimited, message)
                .unwrap_err()
                .contains("trailing"));
        }
        for bad in [
            event(0, &[1, 2, 0]),
            event(0, &[1, 2, 4, u32::from_ne_bytes(*b"bad!")]),
            event(1, &[]),
            event(9, &[]),
        ] {
            assert_eq!(display_message(&none, &bad), Err(String::new()));
        }
    }

    fn event(opcode: u16, words: &[u32]) -> Message {
        Message {
            object: 1,
            opcode,
            payload: words.iter().flat_map(|word| word.to_ne_bytes()).collect(),
        }
    }

    #[test]
    fn seat_publishes_only_sent_devices() {
        let none = td_alloc::Alloc::new(0);
        let mut objects = Objects::<bool>::default();
        let mut seat = Seat {
            id: Some(objects.allocate(Kind::Seat).unwrap()),
            ..Default::default()
        };
        let mut sent = Vec::new();
        assert!(seat
            .capabilities_in(&none, &mut objects, 3, |id, op, words| {
                sent.push((id, op, words.first().copied()));
                if op == 1 {
                    Err(String::new())
                } else {
                    Ok(())
                }
            })
            .is_err());
        assert_eq!((seat.pointer, seat.keyboard), (Some(11), None));
        assert_eq!(sent, [(10, 0, Some(11)), (10, 1, Some(12))]);
    }

    #[test]
    fn seat_reuses_live_devices_and_clears_focus_on_release() {
        let none = td_alloc::Alloc::new(0);
        let mut objects = Objects::<bool>::default();
        let mut seat = Seat {
            id: Some(objects.allocate(Kind::Seat).unwrap()),
            ..Default::default()
        };
        let mut sent = Vec::new();
        let mut send = |id, op, words: &[u32]| {
            sent.push((id, op, words.first().copied()));
            Ok(())
        };
        for _ in 0..2 {
            assert_eq!(
                seat.capabilities_in(&none, &mut objects, 3, &mut send),
                Ok(Capabilities {
                    keyboard: true,
                    pointer: true
                })
            );
        }
        seat.keys.focus_serial = Some(7);
        seat.enter = Some(8);
        seat.release_in(&none, &mut objects, &mut send).unwrap();
        assert_eq!(
            sent,
            [
                (10, 0, Some(11)),
                (10, 1, Some(12)),
                (12, 0, None),
                (11, 1, None),
                (10, 3, None)
            ]
        );
        assert_eq!(
            (seat.id, seat.enter, seat.keys.focus_serial()),
            (None, None, None)
        );
        assert_eq!(objects.get(12), Some(Kind::RetiredKeyboard));
        assert_eq!(objects.get(11), Some(Kind::RetiredPointer));
        assert_eq!(objects.get(10), Some(Kind::RetiredSeat));
    }

    #[test]
    fn protocol_discards_an_unconsumed_key_release_on_an_app_event() {
        let storage = Alloc::UNLIMITED;
        let mut protocol = Protocol::<bool, crate::frames::Frame>::new_in(&storage).unwrap();
        protocol.seat.keys.released = Some(30);
        let mut message = event(0, &[]);
        message.object = protocol.objects.allocate(Kind::App(false)).unwrap();
        let reply = protocol
            .handle_in(&storage, &message, 1, &mut Stream::default(), |_, _| Ok(()))
            .unwrap();
        assert!(matches!(reply.event, Handled::Unhandled));
        assert_eq!(protocol.seat.keys.take_release(), None);
    }

    #[test]
    fn keyboard_focus_changes_only_after_a_live_snapshot_is_admitted() {
        let mut state = KeyboardState::default();
        let mut send = |message: Message, live| {
            state.dispatch_in(
                &Alloc::new(0),
                &message,
                live,
                1,
                || None,
                |(), _, _| Err(String::new()),
            )
        };
        assert_eq!(
            send(event(1, &[17, SURFACE, 0]), Some(1)),
            Ok(Some(KeyboardEvent::Focus(true)))
        );
        assert_eq!(
            send(event(1, &[18, SURFACE, 4, 2]), Some(1)),
            Err(String::new())
        );
        assert_eq!(send(event(1, &[18, 0, 0]), Some(1)), Err(String::new()));
        assert_eq!(send(event(2, &[19, 0]), Some(1)), Err(String::new()));
        assert_eq!(send(event(2, &[19, SURFACE]), None), Ok(None));
        assert_eq!(send(event(2, &[19]), None), Err(String::new()));
        assert_eq!(state.focus_serial(), Some(17));
        assert!(state.input.focused);
        let leave = event(2, &[20, SURFACE]);
        assert_eq!(
            state.dispatch_in(
                &Alloc::new(0),
                &leave,
                Some(1),
                2,
                || None,
                |(), _, _| Err(String::new())
            ),
            Ok(Some(KeyboardEvent::Focus(false)))
        );
        assert_eq!(state.focus_serial(), None);
        assert!(!state.input.focused);
    }

    #[test]
    fn malformed_maps_never_pop_and_retired_maps_never_read() {
        let mut state = KeyboardState::default();
        state.input.synchronized = true;
        let none = Alloc::new(0);
        let mut pops = 0;
        let mut reads = 0;
        let mut map = |message: Message, live| {
            state.dispatch_in(
                &none,
                &message,
                live,
                0,
                || {
                    pops += 1;
                    Some(67)
                },
                |right, format, size| {
                    reads += 1;
                    assert_eq!((right, format, size), (67, 1, 9));
                    Err(String::new())
                },
            )
        };
        assert_eq!(map(event(0, &[1, 9, 3]), Some(1)), Err(String::new()));
        assert_eq!(map(event(0, &[1, 9]), Some(2)), Ok(None));
        assert_eq!(
            map(event(0, &[1, 9]), Some(1)),
            Ok(Some(KeyboardEvent::Keymap(Err(String::new()))))
        );
        assert_eq!((pops, reads), (2, 1));
        assert!(!state.input.synchronized);
    }

    #[test]
    fn invalid_or_refused_keymaps_never_reach_the_reader() {
        let zero = td_alloc::Alloc::new(0);
        let inspected = core::cell::Cell::new(0);
        let inspect = || {
            inspected.set(inspected.get() + 1);
            Ok(Some(1024 * 1024))
        };
        let read = |_: &mut [u8]| Err("unexpected read".into());
        for (format, size) in [(1, 0), (1, 1024 * 1024 + 1), (0, 1)] {
            assert_eq!(
                keymap_in(&zero, format, size, inspect, read).unwrap_err(),
                ""
            );
        }
        assert_eq!(inspected.get(), 0);
        assert_eq!(
            keymap_in(&zero, 1, 1024 * 1024, inspect, read).unwrap_err(),
            ""
        );
        assert_eq!(inspected.get(), 1);
        for length in [None, Some(8)] {
            let one = td_alloc::Alloc::new(1);
            assert!(keymap_in(&one, 1, 9, || Ok(length), read)
                .unwrap_err()
                .contains("regular file"));
        }
    }

    #[test]
    fn keymaps_require_a_complete_read_terminated_text_and_valid_utf8() {
        let inspect = || Ok(Some(2));
        let admission = td_alloc::Alloc::UNLIMITED;
        assert_eq!(
            keymap_in(&admission, 1, 2, inspect, |_| Err("truncated".into())).unwrap_err(),
            "truncated"
        );
        for (data, reason) in [(*b"xx", "trailing NUL"), ([255, 0], "utf-8")] {
            for (attempts, expected) in [(1, ""), (8, reason)] {
                let message = keymap_in(&td_alloc::Alloc::new(attempts), 1, 2, inspect, |buf| {
                    buf.copy_from_slice(&data);
                    Ok(())
                })
                .unwrap_err();
                if expected.is_empty() {
                    assert!(message.is_empty());
                } else {
                    assert!(message.contains(expected));
                }
            }
        }
    }

    #[test]
    fn a_full_enter_snapshot_borrows_the_message_under_zero_allowance() {
        let no = Alloc::new(0);
        let mut words = vec![12, 7, (MAX_DOWN * 4) as u32];
        words.extend(0..MAX_DOWN as u32);
        let message = event(1, &words);
        let keys = keyboard_message(&no, &message).unwrap();
        assert!(matches!(keys, KeyboardMessage::Enter(12,7,keys)
            if keys.len() == MAX_DOWN && keys.as_ptr().cast::<u8>() == message.payload.get(12..).unwrap().as_ptr()));
        assert_eq!(
            keyboard_message(&no, &event(1, &[12, 7, 0])),
            Ok(KeyboardMessage::Enter(12, 7, &[]))
        );
    }

    #[test]
    fn malformed_events_use_the_callers_diagnostic_budget() {
        let no = Alloc::new(0);
        let unlimited = Alloc::UNLIMITED;
        for message in [
            event(0, &[1]),
            event(1, &[12, 7, 1]),
            event(1, &[12, 7, 4]),
            event(1, &[12, 7, 0, 42]),
            event(1, &[12, 7, (MAX_DOWN * 4 + 4) as u32]),
            event(3, &[7, 0, 4, 2]),
            event(6, &[]),
        ] {
            assert_eq!(keyboard_message(&no, &message), Err(String::new()));
            assert!(!keyboard_message(&unlimited, &message)
                .unwrap_err()
                .is_empty());
        }
    }
}
