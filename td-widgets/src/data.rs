//! Bounded decoding for the seat's two selections and the offer record
//! the client keeps per server-created offer: exact schemas for the core
//! data-device v3 and primary-selection v1 device, source and offer
//! events, each board's request and event opcodes, the two text MIME
//! spellings a consumer offers and accepts, the two picture MIMEs a paste
//! may ask for, and the budgets on offers and their announcements. No
//! display, descriptor, environment or clock is accessed.

use crate::wire::{Builder, Cursor, Message};
use td_std::{string::String, vec::Vec};

static ADMISSION: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
fn owned(value: &str) -> Result<String, String> {
    td_alloc::string_in(&ADMISSION, value).map_err(|_| String::new())
}

/// The explicit UTF-8 text MIME, preferred when an offer carries both.
pub const UTF8: &str = "text/plain;charset=utf-8";
/// Plain text, accepted as UTF-8 only.
pub const PLAIN: &str = "text/plain";
/// A picture as PNG, what a screenshot tool offers; preferred.
pub const PNG: &str = "image/png";
/// A picture as JPEG, what a browser's copied photograph may offer.
pub const JPEG: &str = "image/jpeg";
/// Retained offers, live and retired, at most.
pub const OFFER_LIMIT: usize = 32;
/// MIME announcements inspected per offer; later ones are drained.
pub const ANNOUNCEMENTS: usize = 64;
/// The longest MIME announcement retained.
pub const MIME_BYTES: usize = 256;

/// Which of the seat's two selections a data device serves. The two
/// protocols share their shape -- a manager, one device per seat, server
/// offers announcing MIMEs, and sources whose sends carry a right -- and
/// differ in opcodes and in the core device's drag events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Board {
    /// The core data device's selection, which copy and paste use.
    Clipboard,
    /// `zwp_primary_selection_device_manager_v1`'s, which selecting text
    /// sets and a middle click pastes.
    Primary,
}

impl Board {
    /// The board's name in a diagnostic.
    pub fn name(self) -> &'static str {
        match self {
            Board::Clipboard => "clipboard",
            Board::Primary => "primary selection",
        }
    }

    /// The other board, whose server offers share this one's id space.
    pub fn other(self) -> Board {
        match self {
            Board::Clipboard => Board::Primary,
            Board::Primary => Board::Clipboard,
        }
    }

    /// The manager's interface and the version bound, the only one read.
    pub fn global(self) -> (&'static str, u32) {
        match self {
            Board::Clipboard => ("wl_data_device_manager", 3),
            Board::Primary => ("zwp_primary_selection_device_manager_v1", 1),
        }
    }

    /// The device's `set_selection`.
    pub fn set_selection(self) -> u16 {
        match self {
            Board::Clipboard => 1,
            Board::Primary => 0,
        }
    }

    /// The device's destructor: the core device's `release`, the primary
    /// device's `destroy`.
    pub fn release(self) -> u16 {
        match self {
            Board::Clipboard => 2,
            Board::Primary => 1,
        }
    }

    /// An offer's `receive`.
    pub fn receive(self) -> u16 {
        match self {
            Board::Clipboard => 1,
            Board::Primary => 0,
        }
    }

    /// Admit and finish every request before creating the source. A
    /// transport failure stops publication at the first failed request.
    pub fn publish_in(
        self,
        admission: &(dyn td_alloc::Reservations + Sync),
        manager: u32,
        device: u32,
        source: u32,
        serial: u32,
        mut send: impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut create = Builder::new_in(admission);
        create.u32(source);
        let advertise = |mime| {
            let mut body = Builder::new_in(admission);
            body.string(mime)?;
            body.message(source, 0)
        };
        let mut set = Builder::new_in(admission);
        set.u32(source);
        set.u32(serial);
        let requests = [
            create.message(manager, 0)?,
            advertise(UTF8)?,
            advertise(PLAIN)?,
            set.message(device, self.set_selection())?,
        ];
        for request in requests {
            send(&request)?;
        }
        Ok(())
    }

    /// Encode a text receive directly from the selected offer.
    pub fn text_request_in(
        self,
        admission: &(dyn td_alloc::Reservations + Sync),
        offers: Option<&Offers>,
    ) -> Result<Vec<u8>, String> {
        self.request_in(admission, offers, Offer::mime)
            .map(|(bytes, _)| bytes)
    }

    /// Keep the announced picture spelling for the consumer. Admit that
    /// copy before handing the completed request to the transport.
    pub fn image_request_in(
        self,
        admission: &(dyn td_alloc::Reservations + Sync),
        offers: Option<&Offers>,
    ) -> Result<(Vec<u8>, String), String> {
        let (bytes, mime) = self.request_in(admission, offers, Offer::image_mime)?;
        let retained = td_alloc::string_in(admission, mime).map_err(|_| String::new())?;
        Ok((bytes, retained))
    }

    fn request_in<'a>(
        self,
        admission: &(dyn td_alloc::Reservations + Sync),
        offers: Option<&'a Offers>,
        preferred: fn(&Offer) -> Option<&str>,
    ) -> Result<(Vec<u8>, &'a str), String> {
        let id = offers.and_then(Offers::selection).ok_or_else(|| {
            td_alloc::format_in(admission, format_args!("no {} selection", self.name()))
                .unwrap_or_default()
        })?;
        let mime = offers
            .and_then(Offers::selected)
            .and_then(preferred)
            .ok_or_else(|| {
                td_alloc::format_in(
                    admission,
                    format_args!("no supported {} offer", self.name()),
                )
                .unwrap_or_default()
            })?;
        let mut body = Builder::new_in(admission);
        body.string(mime)?;
        Ok((body.message(id, self.receive())?, mime))
    }

    /// An offer's destructor.
    pub fn destroy_offer(self) -> u16 {
        match self {
            Board::Clipboard => 2,
            Board::Primary => 1,
        }
    }

    /// A source's destructor, the same on both.
    pub fn destroy_source(self) -> u16 {
        1
    }

    /// A source's `send` event, the one that carries a right.
    pub fn send(self) -> u16 {
        match self {
            Board::Clipboard => 1,
            Board::Primary => 0,
        }
    }

    /// A device event under this board's schema.
    pub fn device(self, message: &Message) -> Result<DeviceEvent, String> {
        self.device_in(&ADMISSION, message)
    }

    fn device_in(
        self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
    ) -> Result<DeviceEvent, String> {
        let mut c = Cursor::new_in(admission, &message.payload);
        let event = match (self, message.opcode) {
            (_, 0) => DeviceEvent::Offer(c.u32()?),
            (Board::Clipboard, 1) => {
                c.u32()?;
                let surface = c.u32()?;
                c.i32()?;
                c.i32()?;
                DeviceEvent::Enter {
                    surface,
                    offer: c.u32()?,
                }
            }
            (Board::Clipboard, 2 | 4) => DeviceEvent::Drag,
            (Board::Clipboard, 3) => {
                c.u32()?;
                c.i32()?;
                c.i32()?;
                DeviceEvent::Drag
            }
            (Board::Clipboard, 5) | (Board::Primary, 1) => DeviceEvent::Selection(c.u32()?),
            _ => {
                let reason = match self {
                    Board::Clipboard => "unknown data-device event",
                    Board::Primary => "unknown primary-selection device event",
                };
                return Err(td_alloc::string_in(admission, reason).unwrap_or_default());
            }
        };
        c.finish()?;
        Ok(event)
    }

    /// Register new offers even while draining a released device. The
    /// host sends destructors and queues barriers for retired ids.
    pub fn route_device_in(
        self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        live: Option<u32>,
        offers: &mut Offers,
        other: Option<&mut Offers>,
    ) -> Result<DeviceAction, String> {
        let active = live == Some(message.object);
        let name = self.name();
        Ok(match self.device_in(admission, message)? {
            DeviceEvent::Offer(id) => {
                offers
                    .register_in(admission, id, other)
                    .map_err(|err| match err {
                        RegisterError::Storage => String::new(),
                        RegisterError::InvalidId => td_alloc::format_in(
                            admission,
                            format_args!("invalid server {name} offer id"),
                        )
                        .unwrap_or_default(),
                        RegisterError::LiveOnOtherBoard => td_alloc::format_in(
                            admission,
                            format_args!("{name} offer reuses a live offer id"),
                        )
                        .unwrap_or_default(),
                        RegisterError::Limit => {
                            td_alloc::format_in(admission, format_args!("{name} offer budget"))
                                .unwrap_or_default()
                        }
                        RegisterError::Exhausted => td_alloc::format_in(
                            admission,
                            format_args!("{name} offer sequence exhausted"),
                        )
                        .unwrap_or_default(),
                    })?;
                if active {
                    DeviceAction::Ignore
                } else {
                    DeviceAction::Retire(id)
                }
            }
            _ if !active => DeviceAction::Ignore,
            DeviceEvent::Selection(id) => DeviceAction::Select(id),
            DeviceEvent::Enter { surface, offer } => {
                if surface != crate::client::SURFACE {
                    return Err(td_alloc::string_in(
                        admission,
                        "data-device enter for unknown surface",
                    )
                    .unwrap_or_default());
                }
                if offers.selection() == Some(offer) {
                    return Err(
                        td_alloc::string_in(admission, "drag reused selection offer")
                            .unwrap_or_default(),
                    );
                }
                if offers.get(offer).is_some() {
                    DeviceAction::Retire(offer)
                } else {
                    DeviceAction::Ignore
                }
            }
            DeviceEvent::Drag => DeviceAction::Ignore,
        })
    }

    /// A source event under this board's schema.
    pub fn source(self, message: &Message) -> Result<SourceEvent, String> {
        match self.source_ref(&ADMISSION, message)? {
            SourceRef::Send(mime) => Ok(SourceEvent::Send(owned(mime)?)),
            SourceRef::Cancel => Ok(SourceEvent::Cancel),
            SourceRef::Other => Ok(SourceEvent::Other),
        }
    }

    /// Validate the entire event and lend the send MIME from its message.
    pub fn source_ref<'a>(
        self,
        admission: &'a (dyn td_alloc::Reservations + Sync),
        message: &'a Message,
    ) -> Result<SourceRef<'a>, String> {
        match self {
            Board::Clipboard => source_ref(admission, message),
            Board::Primary => primary_source_ref(admission, message),
        }
    }

    /// Validate before taking any right. Even an ignored send must
    /// consume its own destination to keep the descriptor FIFO aligned.
    pub fn route_source_in<R>(
        self,
        admission: &(dyn td_alloc::Reservations + Sync),
        message: &Message,
        live: Option<u32>,
        pop: impl FnOnce() -> Option<R>,
    ) -> Result<SourceAction<R>, String> {
        let active = live == Some(message.object);
        Ok(match self.source_ref(admission, message)? {
            SourceRef::Send(mime) => {
                let right = pop().ok_or_else(|| {
                    td_alloc::format_in(
                        admission,
                        format_args!("missing {} destination", self.name()),
                    )
                    .unwrap_or_default()
                })?;
                if active && (mime.eq_ignore_ascii_case(UTF8) || mime.eq_ignore_ascii_case(PLAIN)) {
                    SourceAction::Send(right)
                } else {
                    SourceAction::Ignore
                }
            }
            SourceRef::Cancel if active => SourceAction::Cancel,
            _ => SourceAction::Ignore,
        })
    }

    /// An offer event under this board's schema: its MIME, if it
    /// announced one.
    pub fn offer(self, message: &Message) -> Result<Option<String>, String> {
        self.offer_ref(&ADMISSION, message)?.map(owned).transpose()
    }

    /// Validate an offer without allocating a copy of its MIME.
    pub fn offer_ref<'a>(
        self,
        admission: &'a (dyn td_alloc::Reservations + Sync),
        message: &'a Message,
    ) -> Result<Option<&'a str>, String> {
        match self {
            Board::Clipboard => offer_ref(admission, message),
            Board::Primary => primary_offer_ref(admission, message),
        }
    }
}

/// One server-created offer: its generation, whether it was destroyed
/// (and waits for its barrier), the exact spellings of the supported
/// text and picture MIMEs it announced, and how many announcements were
/// inspected.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Offer {
    pub sequence: u64,
    pub retired: bool,
    pub utf8: Option<String>,
    pub plain: Option<String>,
    pub png: Option<String>,
    pub jpeg: Option<String>,
    pub count: usize,
}

impl Offer {
    /// The MIME to receive with, the explicit UTF-8 spelling preferred;
    /// none for a retired offer or one without a supported text type.
    pub fn mime(&self) -> Option<&str> {
        if self.retired {
            None
        } else {
            self.utf8.as_deref().or(self.plain.as_deref())
        }
    }

    /// The picture MIME to receive with, PNG preferred; none for a
    /// retired offer or one without a supported picture type.
    pub fn image_mime(&self) -> Option<&str> {
        if self.retired {
            None
        } else {
            self.png.as_deref().or(self.jpeg.as_deref())
        }
    }

    /// Records one announcement under the budgets: at most
    /// `ANNOUNCEMENTS` inspected, longer ones and later duplicates ignored,
    /// nothing retained on a retired offer.
    pub fn announce(&mut self, mime: String) {
        if let Some(slot) = self.destination(&mime) {
            *slot = Some(mime);
        }
        if self.count < ANNOUNCEMENTS {
            self.count += 1;
        }
    }

    /// Copy only a new supported spelling. Refusal preserves the offer
    /// and its remaining announcement budget.
    pub fn announce_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        mime: &str,
    ) -> Result<(), td_alloc::Error> {
        if let Some(slot) = self.destination(mime) {
            *slot = Some(td_alloc::string_in(admission, mime)?);
        }
        if self.count < ANNOUNCEMENTS {
            self.count += 1;
        }
        Ok(())
    }

    fn destination(&mut self, mime: &str) -> Option<&mut Option<String>> {
        if self.count >= ANNOUNCEMENTS || mime.len() > MIME_BYTES || self.retired {
            return None;
        }
        let slot = if mime.eq_ignore_ascii_case(UTF8) {
            &mut self.utf8
        } else if mime.eq_ignore_ascii_case(PLAIN) {
            &mut self.plain
        } else if mime.eq_ignore_ascii_case(PNG) {
            &mut self.png
        } else if mime.eq_ignore_ascii_case(JPEG) {
            &mut self.jpeg
        } else {
            return None;
        };
        slot.is_none().then_some(slot)
    }
}

pub(crate) const SERVER_IDS: u32 = 0xff00_0000;

#[derive(Debug, Eq, PartialEq)]
pub enum RegisterError {
    InvalidId,
    LiveOnOtherBoard,
    Limit,
    Exhausted,
    Storage,
}

struct Entry {
    id: u32,
    offer: Offer,
    // Attached to this generation, cleared even when reusing a slot.
    covered: bool,
}

/// Server offers on one board, in ascending destruction order.
#[derive(Default)]
pub struct Offers {
    entries: td_std::vec::Vec<Entry>,
    selection: Option<u32>,
    sequence: u64,
    barrier: Option<u32>,
}

impl Offers {
    pub fn get(&self, id: u32) -> Option<&Offer> {
        self.entries.iter().find(|e| e.id == id).map(|e| &e.offer)
    }

    fn get_mut(&mut self, id: u32) -> Option<&mut Offer> {
        self.entries
            .iter_mut()
            .find(|e| e.id == id)
            .map(|e| &mut e.offer)
    }

    pub fn selection(&self) -> Option<u32> {
        self.selection
    }

    pub fn selected(&self) -> Option<&Offer> {
        self.get(self.selection?)
    }

    pub(crate) fn forget_retired(&mut self, id: u32) -> bool {
        if self.get(id).is_some_and(|offer| !offer.retired) {
            return false;
        }
        self.entries.retain(|entry| entry.id != id);
        true
    }

    /// Both boards share the server id space. Move a retired id only
    /// after admission, so a failed transfer leaves both boards intact.
    pub fn register_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        id: u32,
        other: Option<&mut Self>,
    ) -> Result<(), RegisterError> {
        if other
            .as_ref()
            .and_then(|o| o.get(id))
            .is_some_and(|o| !o.retired)
        {
            return Err(RegisterError::LiveOnOtherBoard);
        }
        if id < SERVER_IDS || self.get(id).is_some_and(|o| !o.retired) {
            return Err(RegisterError::InvalidId);
        }
        if self.entries.len() >= OFFER_LIMIT && self.get(id).is_none() {
            return Err(RegisterError::Limit);
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or(RegisterError::Exhausted)?;
        let entry = Entry {
            id,
            offer: Offer {
                sequence,
                ..Offer::default()
            },
            covered: false,
        };
        if let Some(slot) = self.entries.iter_mut().find(|e| e.id == id) {
            *slot = entry;
        } else {
            td_alloc::push_in(admission, &mut self.entries, entry)
                .map_err(|_| RegisterError::Storage)?;
            self.entries.sort_unstable_by_key(|e| e.id);
        }
        self.sequence = sequence;
        if let Some(other) = other {
            other.entries.retain(|e| e.id != id);
        }
        Ok(())
    }

    pub fn announce_in(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        id: u32,
        mime: Option<&str>,
    ) -> Option<Result<(), td_alloc::Error>> {
        let offer = self.get_mut(id)?;
        Some(match mime {
            Some(mime) => offer.announce_in(admission, mime),
            None => Ok(()),
        })
    }

    /// A null id clears the selection. Snapshot all other live ids so
    /// the client can destroy them in order without borrowing the table.
    pub fn select(&mut self, id: u32) -> Option<[Option<u32>; OFFER_LIMIT]> {
        if id != 0 && !self.get(id).is_some_and(|o| !o.retired) {
            return None;
        }
        self.selection = (id != 0).then_some(id);
        Some(core::array::from_fn(|i| {
            let e = self.entries.get(i)?;
            (e.id != id && !e.offer.retired).then_some(e.id)
        }))
    }

    /// Only the first retirement sends a destructor.
    pub fn retire(&mut self, id: u32) -> Option<bool> {
        if self.selection == Some(id) {
            return None;
        }
        let offer = self.get_mut(id)?;
        Some(!core::mem::replace(&mut offer.retired, true))
    }

    pub fn needs_barrier(&self) -> bool {
        self.barrier.is_none() && self.entries.iter().any(|e| e.offer.retired)
    }

    pub fn start_barrier(&mut self, id: u32) -> bool {
        if !self.needs_barrier() {
            return false;
        }
        self.barrier = Some(id);
        for entry in &mut self.entries {
            entry.covered = entry.offer.retired;
        }
        true
    }

    pub fn finish_barrier(&mut self, id: u32) -> bool {
        if self.barrier != Some(id) {
            return false;
        }
        self.entries.retain(|e| !e.covered);
        self.barrier = None;
        true
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum DeviceEvent {
    Offer(u32),
    Enter { surface: u32, offer: u32 },
    Selection(u32),
    Drag,
}

#[derive(Debug, Eq, PartialEq)]
pub enum DeviceAction {
    Retire(u32),
    Select(u32),
    Ignore,
}

pub fn device(message: &Message) -> Result<DeviceEvent, String> {
    Board::Clipboard.device(message)
}

#[derive(Debug, Eq, PartialEq)]
pub enum SourceEvent {
    Send(String),
    Cancel,
    Other,
}

/// A validated source outcome. Only a live text send retains the right.
#[derive(Debug, Eq, PartialEq)]
pub enum SourceAction<R> {
    Send(R),
    Cancel,
    Ignore,
}

/// A source event that borrows its send MIME from the message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceRef<'a> {
    Send(&'a str),
    Cancel,
    Other,
}

fn mime<'a>(admission: &dyn td_alloc::Reservations, value: &'a str) -> Result<&'a str, String> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(td_alloc::string_in(admission, "invalid clipboard MIME").unwrap_or_default());
    }
    Ok(value)
}

fn action(admission: &dyn td_alloc::Reservations, value: u32) -> Result<(), String> {
    if !matches!(value, 0 | 1 | 2 | 4) {
        return Err(td_alloc::string_in(admission, "invalid data action").unwrap_or_default());
    }
    Ok(())
}

pub fn source(message: &Message) -> Result<SourceEvent, String> {
    Board::Clipboard.source(message)
}

fn source_ref<'a>(
    admission: &'a (dyn td_alloc::Reservations + Sync),
    message: &'a Message,
) -> Result<SourceRef<'a>, String> {
    let mut c = Cursor::new_in(admission, &message.payload);
    let event = match message.opcode {
        0 => {
            if let Some(value) = c.optional_string_ref()? {
                mime(admission, value)?;
            }
            SourceRef::Other
        }
        1 => SourceRef::Send(mime(admission, c.string_ref()?)?),
        2 => SourceRef::Cancel,
        3 | 4 => SourceRef::Other,
        5 => {
            action(admission, c.u32()?)?;
            SourceRef::Other
        }
        _ => {
            return Err(
                td_alloc::string_in(admission, "unknown data-source event").unwrap_or_default()
            )
        }
    };
    c.finish()?;
    Ok(event)
}

pub fn offer(message: &Message) -> Result<Option<String>, String> {
    Board::Clipboard.offer(message)
}

fn offer_ref<'a>(
    admission: &'a (dyn td_alloc::Reservations + Sync),
    message: &'a Message,
) -> Result<Option<&'a str>, String> {
    let mut c = Cursor::new_in(admission, &message.payload);
    let result = match message.opcode {
        0 => Some(mime(admission, c.string_ref()?)?),
        1 => {
            if c.u32()? & !7 != 0 {
                return Err(td_alloc::string_in(admission, "invalid data-offer actions")
                    .unwrap_or_default());
            }
            None
        }
        2 => {
            action(admission, c.u32()?)?;
            None
        }
        _ => {
            return Err(
                td_alloc::string_in(admission, "unknown data-offer event").unwrap_or_default()
            )
        }
    };
    c.finish()?;
    Ok(result)
}

/// `zwp_primary_selection_device_v1`: an offer, then the selection.
pub fn primary_device(message: &Message) -> Result<DeviceEvent, String> {
    Board::Primary.device(message)
}

/// `zwp_primary_selection_source_v1`: a send, or the cancel.
pub fn primary_source(message: &Message) -> Result<SourceEvent, String> {
    Board::Primary.source(message)
}

fn primary_source_ref<'a>(
    admission: &'a (dyn td_alloc::Reservations + Sync),
    message: &'a Message,
) -> Result<SourceRef<'a>, String> {
    let mut c = Cursor::new_in(admission, &message.payload);
    let event = match message.opcode {
        0 => SourceRef::Send(mime(admission, c.string_ref()?)?),
        1 => SourceRef::Cancel,
        _ => {
            return Err(
                td_alloc::string_in(admission, "unknown primary-selection source event")
                    .unwrap_or_default(),
            )
        }
    };
    c.finish()?;
    Ok(event)
}

/// `zwp_primary_selection_offer_v1`: a MIME announcement, its only event.
pub fn primary_offer(message: &Message) -> Result<Option<String>, String> {
    Board::Primary.offer(message)
}

fn primary_offer_ref<'a>(
    admission: &'a (dyn td_alloc::Reservations + Sync),
    message: &'a Message,
) -> Result<Option<&'a str>, String> {
    let mut c = Cursor::new_in(admission, &message.payload);
    let result = match message.opcode {
        0 => Some(mime(admission, c.string_ref()?)?),
        _ => {
            return Err(
                td_alloc::string_in(admission, "unknown primary-selection offer event")
                    .unwrap_or_default(),
            )
        }
    };
    c.finish()?;
    Ok(result)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::wire::{self, Builder};

    #[test]
    fn a_device_registers_only_complete_offers_and_drains_retired_events() {
        let none = td_alloc::Alloc::new(0);
        let id = SERVER_IDS;
        for (board, select) in [(Board::Clipboard, 5), (Board::Primary, 1)] {
            let mut offers = Offers::default();
            for malformed in [words(0, &[]), words(0, &[id, 0]), words(9, &[])] {
                assert_eq!(
                    board.route_device_in(&none, &malformed, None, &mut offers, None),
                    Err(String::new())
                );
                assert!(board
                    .route_device_in(&ADMISSION, &malformed, Some(10), &mut offers, None)
                    .is_err());
                assert!(offers.get(id).is_none());
            }
            let offer = words(0, &[id]);
            assert_eq!(
                board.route_device_in(&none, &offer, None, &mut offers, None),
                Err(String::new())
            );
            assert!(offers.get(id).is_none());
            assert_eq!(
                board.route_device_in(&ADMISSION, &offer, None, &mut offers, None),
                Ok(DeviceAction::Retire(id))
            );
            assert_eq!(offers.retire(id), Some(true));
            assert_eq!(
                board.route_device_in(&none, &offer, Some(10), &mut offers, None),
                Ok(DeviceAction::Ignore)
            );
            let selection = words(select, &[id]);
            assert_eq!(
                board.route_device_in(&none, &selection, None, &mut offers, None),
                Ok(DeviceAction::Ignore)
            );
            assert_eq!(
                board.route_device_in(&none, &selection, Some(10), &mut offers, None),
                Ok(DeviceAction::Select(id))
            );
        }
    }

    #[test]
    fn a_drag_cannot_retire_the_selection_or_target_another_surface() {
        let mut offers = Offers::default();
        let id = SERVER_IDS;
        offers.register_in(&ADMISSION, id, None).unwrap();
        let enter = |offers: &mut Offers, surface, id| {
            Board::Clipboard.route_device_in(
                &td_alloc::Alloc::new(0),
                &words(1, &[1, surface, 0, 0, id]),
                Some(10),
                offers,
                None,
            )
        };
        let surface = crate::client::SURFACE;
        assert_eq!(enter(&mut offers, 0, id), Err(String::new()));
        assert_eq!(enter(&mut offers, surface, 0), Ok(DeviceAction::Ignore));
        assert_eq!(
            enter(&mut offers, surface, id),
            Ok(DeviceAction::Retire(id))
        );
        offers.select(id).unwrap();
        assert_eq!(enter(&mut offers, surface, id), Err(String::new()));
        assert_eq!(offers.selection(), Some(id));
    }

    #[test]
    fn only_complete_sends_consume_one_destination_and_only_live_text_keeps_it() {
        use core::cell::Cell;
        struct Destination<'a>(&'a Cell<usize>);
        impl Drop for Destination<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let none = td_alloc::Alloc::new(0);
        for (board, cancel) in [(Board::Clipboard, 2), (Board::Primary, 1)] {
            for (source, mime, forward) in [
                (Some(10), "Text/PLAIN", true),
                (Some(10), "TEXT/plain;charset=UTF-8", true),
                (Some(10), PNG, false),
                (Some(9), PLAIN, false),
                (None, PLAIN, false),
            ] {
                let mut message = text(board.send(), mime);
                let drops = Cell::new(0);
                let pop = || Some(Destination(&drops));
                let result = board.route_source_in(&none, &message, source, pop).unwrap();
                assert_eq!(matches!(result, SourceAction::Send(_)), forward);
                assert_eq!(drops.get(), usize::from(!forward));
                drop(result);
                assert_eq!(drops.get(), 1);
                assert_eq!(
                    board.route_source_in(&none, &message, source, || None::<()>),
                    Err(String::new())
                );
                message.payload.extend_from_slice(&[0; 4]);
                assert!(board.route_source_in(&none, &message, source, pop).is_err());
                assert_eq!(drops.get(), 1);
            }
            let event = words(cancel, &[]);
            for (live, action) in [
                (Some(10), SourceAction::Cancel),
                (Some(9), SourceAction::Ignore),
            ] {
                let mut consumed = false;
                let result = board.route_source_in(&none, &event, live, || {
                    consumed = true;
                    None
                });
                assert!(!consumed);
                assert_eq!(result, Ok::<SourceAction<()>, _>(action));
            }
        }
    }

    #[test]
    fn publication_admits_both_mimes_and_the_serial_before_any_send() {
        for (board, opcode) in [(Board::Clipboard, 1), (Board::Primary, 0)] {
            let mut completed = false;
            for attempts in 0..=16 {
                let allowance = td_alloc::Alloc::new(attempts);
                let mut sent = Vec::new();
                let result = board.publish_in(&allowance, 7, 8, 9, u32::MAX, |bytes| {
                    let mut bytes = bytes.to_vec();
                    let message = wire::take(&mut bytes)?.unwrap();
                    assert!(bytes.is_empty());
                    sent.push((message.object, message.opcode, message.payload));
                    Ok(())
                });
                if let Err(error) = result {
                    assert!(error.is_empty() && sent.is_empty());
                    continue;
                }
                assert!(attempts > 0);
                assert_eq!(
                    sent,
                    [
                        (7, 0, words(0, &[9]).payload),
                        (9, 0, text(0, UTF8).payload),
                        (9, 0, text(0, PLAIN).payload),
                        (8, opcode, words(0, &[9, u32::MAX]).payload),
                    ]
                );
                completed = true;
                break;
            }
            assert!(completed);
            for stop in 1..=4 {
                let mut calls = 0;
                let result = board.publish_in(&ADMISSION, 7, 8, 9, 0, |_| {
                    calls += 1;
                    if calls == stop {
                        Err("write".into())
                    } else {
                        Ok(())
                    }
                });
                assert_eq!(result, Err("write".into()));
                assert_eq!(calls, stop);
            }
        }
    }

    #[test]
    fn a_barrier_covers_only_the_generations_already_retired() {
        let mut offers = Offers::default();
        let a = SERVER_IDS;
        let b = a + 1;
        let c = a + 2;
        for id in [c, a, b] {
            offers.register_in(&ADMISSION, id, None).unwrap();
        }
        assert!(!offers.start_barrier(1));
        assert_eq!(
            offers
                .select(b)
                .unwrap()
                .into_iter()
                .flatten()
                .collect::<Vec<_>>(),
            [a, c]
        );
        assert_eq!(offers.retire(b), None);
        assert_eq!(offers.retire(a), Some(true));
        assert_eq!(offers.retire(a), Some(false));
        assert_eq!(offers.select(a), None);
        assert_eq!(offers.selection(), Some(b));
        assert!(offers.start_barrier(1));
        assert!(!offers.start_barrier(2));
        assert!(!offers.finish_barrier(2));
        assert_eq!(offers.retire(c), Some(true));
        offers
            .register_in(&td_alloc::Alloc::new(0), a, None)
            .unwrap();
        assert_eq!(offers.get(a).unwrap().sequence, 4);
        assert_eq!(offers.retire(a), Some(true));
        assert!(offers.finish_barrier(1));
        assert!(offers.get(a).is_some() && offers.get(c).is_some());
        assert!(offers.start_barrier(2));
        assert!(offers.finish_barrier(2));
        assert!(!offers.needs_barrier());
        assert!(offers.get(a).is_none() && offers.get(c).is_none());
        assert_eq!(offers.selected().unwrap().sequence, 3);
    }

    #[test]
    fn ownership_moves_only_after_the_other_board_admits_the_id() {
        let mut source = Offers::default();
        let mut dest = Offers::default();
        let id = SERVER_IDS;
        source.register_in(&ADMISSION, id, None).unwrap();
        assert_eq!(
            dest.register_in(&ADMISSION, id, Some(&mut source)),
            Err(RegisterError::LiveOnOtherBoard)
        );
        assert_eq!(source.retire(id), Some(true));
        assert!(source.start_barrier(42));
        assert_eq!(
            dest.register_in(&td_alloc::Alloc::new(0), id, Some(&mut source)),
            Err(RegisterError::Storage)
        );
        assert!(source.get(id).is_some());
        assert!(dest.get(id).is_none());
        dest.register_in(&td_alloc::Alloc::new(1), id, Some(&mut source))
            .unwrap();
        assert!(source.get(id).is_none());
        assert!(source.finish_barrier(42));
        assert_eq!(dest.get(id).unwrap().sequence, 1);
    }

    #[test]
    fn a_full_table_can_recycle_only_retired_ids() {
        let mut offers = Offers::default();
        let id = SERVER_IDS;
        assert_eq!(
            offers.register_in(&ADMISSION, id - 1, None),
            Err(RegisterError::InvalidId)
        );
        for n in 0..OFFER_LIMIT {
            offers.register_in(&ADMISSION, id + n as u32, None).unwrap();
        }
        assert_eq!(
            offers.register_in(&ADMISSION, id, None),
            Err(RegisterError::InvalidId)
        );
        assert_eq!(
            offers.register_in(&ADMISSION, u32::MAX, None),
            Err(RegisterError::Limit)
        );
        offers
            .announce_in(&ADMISSION, id, Some(UTF8))
            .unwrap()
            .unwrap();
        assert_eq!(offers.retire(id), Some(true));
        offers
            .register_in(&td_alloc::Alloc::new(0), id, None)
            .unwrap();
        assert_eq!(offers.get(id).unwrap().mime(), None);
        offers.sequence = u64::MAX;
        assert_eq!(offers.retire(id), Some(true));
        assert_eq!(
            offers.register_in(&ADMISSION, id, None),
            Err(RegisterError::Exhausted)
        );
        assert!(offers.get(id).unwrap().retired);
    }

    #[test]
    fn receives_pay_only_for_the_wire_body_and_any_retained_picture_type() {
        let mut offers = Offers::default();
        let id = SERVER_IDS;
        offers.register_in(&ADMISSION, id, None).unwrap();
        let zero = td_alloc::Alloc::new(0);
        for board in [Board::Clipboard, Board::Primary] {
            assert_eq!(
                board.text_request_in(&zero, None).err(),
                Some(String::new())
            );
        }
        offers.select(id).unwrap();
        let board = Board::Clipboard;
        assert_eq!(
            board
                .image_request_in(&ADMISSION, Some(&offers))
                .err()
                .as_deref(),
            Some("no supported clipboard offer")
        );
        for mime in [PLAIN, "TEXT/plain;charset=UTF-8", JPEG, "Image/PNG"] {
            offers
                .announce_in(&ADMISSION, id, Some(mime))
                .unwrap()
                .unwrap();
        }
        for board in [Board::Clipboard, Board::Primary] {
            let one = td_alloc::Alloc::new(1);
            assert!(board.text_request_in(&zero, Some(&offers)).is_err());
            let mut bytes = board.text_request_in(&one, Some(&offers)).unwrap();
            let message = wire::take(&mut bytes).unwrap().unwrap();
            assert_eq!(
                (message.object, message.opcode),
                (id, if board == Board::Clipboard { 1 } else { 0 })
            );
            assert!(bytes.is_empty());
            assert_eq!(message.payload, text(0, "TEXT/plain;charset=UTF-8").payload);
        }
        for allowance in 0..2 {
            assert_eq!(
                board
                    .image_request_in(&td_alloc::Alloc::new(allowance), Some(&offers))
                    .err(),
                Some(String::new())
            );
        }
        let two = td_alloc::Alloc::new(2);
        let (mut bytes, spelling) = board.image_request_in(&two, Some(&offers)).unwrap();
        drop(offers);
        assert_eq!(spelling, "Image/PNG");
        let message = wire::take(&mut bytes).unwrap().unwrap();
        assert_eq!((message.object, message.opcode), (id, 1));
        assert!(bytes.is_empty());
        assert_eq!(message.payload, text(0, "Image/PNG").payload);
    }

    fn words(opcode: u16, words: &[u32]) -> Message {
        let mut body = Builder::new();
        for value in words {
            body.u32(*value);
        }
        wire::take(&mut body.message(10, opcode).unwrap())
            .unwrap()
            .unwrap()
    }

    fn text(opcode: u16, value: &str) -> Message {
        let mut body = Builder::new();
        body.string(value).unwrap();
        wire::take(&mut body.message(10, opcode).unwrap())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn malformed_mimes_and_truncation_reject_without_diagnostic_storage() {
        let none = td_alloc::Alloc::new(0);
        for board in [Board::Clipboard, Board::Primary] {
            for mut message in [text(0, "x\ny"), words(0, &[8])] {
                assert_eq!(board.offer_ref(&none, &message), Err(String::new()));
                message.opcode = board.send();
                assert_eq!(board.source_ref(&none, &message), Err(String::new()));
            }
        }
        assert_eq!(
            Board::Clipboard.offer_ref(&none, &words(2, &[7])),
            Err(String::new())
        );
    }

    #[test]
    fn borrows_validated_mimes_and_charges_only_for_retained_spellings() {
        let none = td_alloc::Alloc::new(0);
        for board in [Board::Clipboard, Board::Primary] {
            let send = text(board.send(), PLAIN);
            let event = board.source_ref(&none, &send).unwrap();
            assert_eq!(event, SourceRef::Send(PLAIN));
            let message = text(0, "Text/Plain");
            let mime = board.offer_ref(&none, &message).unwrap().unwrap();
            assert_eq!(mime.as_ptr(), message.payload.get(4..).unwrap().as_ptr());
            let mut offer = Offer::default();
            assert!(offer.announce_in(&none, mime).is_err());
            assert_eq!(offer, Offer::default());
            offer.announce_in(&td_alloc::Alloc::new(1), mime).unwrap();
            for ignored in [PLAIN, "other/type", &"x".repeat(MIME_BYTES + 1)] {
                offer.announce_in(&none, ignored).unwrap();
            }
            assert_eq!(offer.mime(), Some(mime));
            assert_eq!(offer.count, 4);
            offer.retired = true;
            offer.announce_in(&none, PNG).unwrap();
            assert!(offer.png.is_none());
            offer.retired = false;
            offer.count = ANNOUNCEMENTS;
            offer.announce_in(&none, PNG).unwrap();
            assert_eq!(offer.count, ANNOUNCEMENTS);
            assert!(offer.png.is_none());
        }
    }

    fn copy(message: &Message) -> Message {
        Message {
            object: message.object,
            opcode: message.opcode,
            payload: message.payload.clone(),
        }
    }

    #[test]
    fn every_v3_schema_rejects_truncation_extra_words_and_unknown_values() {
        let devices = [
            words(0, &[0xff00_0010]),
            words(1, &[1, 7, 0, 0, 0]),
            words(2, &[]),
            words(3, &[0, 0, 0]),
            words(4, &[]),
            words(5, &[0]),
        ];
        let sources = [
            words(0, &[0]),
            text(0, PLAIN),
            text(1, UTF8),
            words(2, &[]),
            words(3, &[]),
            words(4, &[]),
            words(5, &[4]),
        ];
        let offers = [text(0, PLAIN), words(1, &[7]), words(2, &[2])];
        for message in devices {
            assert!(device(&message).is_ok());
            let mut extra = copy(&message);
            extra.payload.extend_from_slice(&[0; 4]);
            assert!(device(&extra).is_err());
            for length in 0..message.payload.len() {
                let mut short = copy(&message);
                short.payload.truncate(length);
                assert!(device(&short).is_err());
            }
        }
        for message in sources {
            assert!(source(&message).is_ok());
            let mut extra = copy(&message);
            extra.payload.extend_from_slice(&[0; 4]);
            assert!(source(&extra).is_err());
            for length in 0..message.payload.len() {
                let mut short = copy(&message);
                short.payload.truncate(length);
                assert!(source(&short).is_err());
            }
        }
        for message in offers {
            assert!(offer(&message).is_ok());
            let mut extra = copy(&message);
            extra.payload.extend_from_slice(&[0; 4]);
            assert!(offer(&extra).is_err());
            for length in 0..message.payload.len() {
                let mut short = copy(&message);
                short.payload.truncate(length);
                assert!(offer(&short).is_err());
            }
        }
        assert!(device(&words(6, &[])).is_err());
        assert!(source(&words(6, &[])).is_err());
        assert!(offer(&words(3, &[])).is_err());
        assert!(offer(&words(1, &[8])).is_err());
        for value in [3, 5, 7, u32::MAX] {
            assert!(source(&words(5, &[value])).is_err());
            assert!(offer(&words(2, &[value])).is_err());
        }
        for value in ["".to_string(), "x\0y".into(), "x\ny".into()] {
            assert!(source(&text(1, &value)).is_err());
            assert!(offer(&text(0, &value)).is_err());
        }
        assert!(source(&text(1, &"x".repeat(257))).is_ok());
        assert!(offer(&text(0, &"x".repeat(257))).is_ok());
    }

    #[test]
    fn every_primary_schema_rejects_truncation_extra_words_and_unknown_values() {
        let board = Board::Primary;
        let devices = [words(0, &[0xff00_0010]), words(1, &[0])];
        for message in devices {
            assert!(board.device(&message).is_ok());
            let mut extra = copy(&message);
            extra.payload.extend_from_slice(&[0; 4]);
            assert!(board.device(&extra).is_err());
            for length in 0..message.payload.len() {
                let mut short = copy(&message);
                short.payload.truncate(length);
                assert!(board.device(&short).is_err());
            }
        }
        assert_eq!(
            board.device(&words(1, &[7])).unwrap(),
            DeviceEvent::Selection(7)
        );
        for message in [text(0, UTF8), words(1, &[])] {
            assert!(board.source(&message).is_ok());
            let mut extra = copy(&message);
            extra.payload.extend_from_slice(&[0; 4]);
            assert!(board.source(&extra).is_err());
            for length in 0..message.payload.len() {
                let mut short = copy(&message);
                short.payload.truncate(length);
                assert!(board.source(&short).is_err());
            }
        }
        assert_eq!(
            board.source(&text(0, UTF8)).unwrap(),
            SourceEvent::Send(UTF8.into())
        );
        assert_eq!(board.source(&words(1, &[])).unwrap(), SourceEvent::Cancel);
        assert_eq!(board.offer(&text(0, PLAIN)).unwrap(), Some(PLAIN.into()));
        for opcode in [2, 3, 5] {
            assert!(board.device(&words(opcode, &[0])).is_err());
            assert!(board.source(&words(opcode, &[])).is_err());
        }
        // The core offer's action events are not the primary offer's.
        assert!(board.offer(&words(1, &[7])).is_err());
        for value in ["", "x\0y", "x\ny"] {
            assert!(board.source(&text(0, value)).is_err());
            assert!(board.offer(&text(0, value)).is_err());
        }
        // The two boards' opcodes differ where their protocols do.
        let opcodes = |b: Board| {
            (
                b.set_selection(),
                b.release(),
                b.receive(),
                b.destroy_offer(),
                b.destroy_source(),
                b.send(),
            )
        };
        assert_eq!(opcodes(Board::Clipboard), (1, 2, 1, 2, 1, 1));
        assert_eq!(opcodes(Board::Primary), (0, 1, 0, 1, 1, 0));
        assert_eq!(Board::Clipboard.other(), Board::Primary);
        assert_eq!(Board::Primary.other(), Board::Clipboard);
    }

    #[test]
    fn announcements_are_budgeted_and_the_explicit_utf8_spelling_is_preferred() {
        let mut offer = Offer {
            sequence: 1,
            ..Offer::default()
        };
        offer.announce("x".repeat(MIME_BYTES + 1));
        offer.announce("Text/Plain".into());
        offer.announce(PLAIN.into());
        assert_eq!((offer.mime(), offer.count), (Some("Text/Plain"), 3));
        for _ in 0..ANNOUNCEMENTS {
            offer.announce("image/gif".into());
        }
        assert_eq!(offer.count, ANNOUNCEMENTS);
        offer.announce("TEXT/PLAIN;CHARSET=UTF-8".into());
        assert_eq!(offer.mime(), Some("Text/Plain"), "over budget: ignored");
        let mut offer = Offer {
            sequence: 2,
            ..Offer::default()
        };
        offer.announce(PLAIN.into());
        offer.announce("TEXT/PLAIN;CHARSET=UTF-8".into());
        assert_eq!(offer.mime(), Some("TEXT/PLAIN;CHARSET=UTF-8"));
        offer.retired = true;
        assert_eq!(offer.mime(), None);
        offer.announce(UTF8.into());
        assert_eq!(offer.count, 3, "retired offers drain their announcements");
    }

    #[test]
    fn a_picture_is_offered_as_png_or_jpeg_and_png_is_preferred() {
        let mut offer = Offer::default();
        offer.announce("image/gif".into());
        assert_eq!(offer.image_mime(), None);
        offer.announce("IMAGE/JPEG".into());
        assert_eq!(offer.image_mime(), Some("IMAGE/JPEG"));
        offer.announce(PNG.into());
        offer.announce("image/PNG".into());
        assert_eq!(offer.image_mime(), Some(PNG), "the first spelling kept");
        assert_eq!(offer.mime(), None, "a picture is not text");
        offer.announce(UTF8.into());
        assert_eq!((offer.mime(), offer.image_mime()), (Some(UTF8), Some(PNG)));
        offer.retired = true;
        assert_eq!(offer.image_mime(), None);
    }
}
