//! Clipboard requests independent of the display transport.
pub use crate::clipboard_text::{OwnedText, TextError, MAX_BYTES};
use crate::transfer::{BeginError, Receiver, Source};
use td_std::{string::String, sync::Arc, vec::Vec};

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

impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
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

/// The device and focus visible during one handler callback.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    pub device: bool,
    pub focused: bool,
}

impl Access {
    fn check(self) -> Result<(), Refusal> {
        if !self.device {
            return Err(Refusal::NoDevice);
        }
        if !self.focused {
            return Err(Refusal::NoFocus);
        }
        Ok(())
    }
}

/// Local refusal leaves the previous offer intact. A failed connection
/// request invalidates it and terminates the host loop after dispatch.
#[derive(Debug, Eq, PartialEq)]
pub enum OfferError<E> {
    Refused(Refusal),
    Transport(E),
}

/// Events that end an incoming request independently of the source.
#[derive(Clone, Copy)]
pub enum Cancel {
    Focus,
    Selection,
    Device,
    Close,
    Deferred,
}

impl Cancel {
    fn message(self) -> &'static str {
        match self {
            Self::Focus => "paste cancelled: focus lost",
            Self::Selection => "paste cancelled: the selection changed",
            Self::Device => "paste cancelled: the clipboard went away",
            Self::Close => "paste cancelled: close requested",
            Self::Deferred => "paste cancelled: frame storage full",
        }
    }
}

/// What one of the seat's selections hands the consumer: the clipboard's
/// as `Handled::Clipboard`, the primary selection's as `Handled::Primary`.
#[derive(Debug)]
pub enum ClipboardEvent<R> {
    /// The device's `selection`: the board's selection now names the offer
    /// to receive from, or nothing; every other offer is retired.
    Selection,
    /// The source's `send` on the live source for a supported text MIME:
    /// the consumer writes the text it offered to this right and closes
    /// it, or drops it while another send is in progress.
    Send(R),
    /// The compositor cancelled the live source, now retired; the
    /// consumer drops the text it kept for it.
    Cancelled,
    /// The manager's global went away: the source and the device are
    /// released, and the consumer ends its transfers.
    Released,
}

/// One window's source and incoming request have independent lifetimes.
pub struct Transfers<I, O> {
    pub offered: Offered<O>,
    pub paste: Paste<I>,
}

impl<I, O> Default for Transfers<I, O> {
    fn default() -> Self {
        Self {
            offered: Offered::default(),
            paste: Paste::default(),
        }
    }
}

impl<I, O> Transfers<I, O> {
    /// Only a send for an idle, live source opens its destination.
    pub fn event<R, E>(
        &mut self,
        event: ClipboardEvent<R>,
        begin: impl FnOnce(R, Source) -> Option<O>,
        cancel: impl FnOnce(O) -> Result<(), E>,
        mut notice: impl FnMut(&'static str),
    ) {
        match event {
            ClipboardEvent::Selection => self.cancel_paste(Cancel::Selection, notice),
            ClipboardEvent::Send(right) => {
                if let Err(why) = self.offered.send(|text| begin(right, text)) {
                    notice(why);
                }
            }
            ClipboardEvent::Cancelled => self.offered.cancelled(),
            ClipboardEvent::Released => self.release(cancel, notice),
        }
    }

    pub fn pending(&self) -> bool {
        self.paste.active() || self.offered.sending()
    }

    pub fn cancel_paste(&mut self, reason: Cancel, notice: impl FnOnce(&'static str)) {
        if self.paste.cancel() {
            notice(reason.message());
        }
    }

    /// Device loss retires both endpoints. A handler's withdrawal leaves
    /// the incoming transfer alone. Always report failed restoration.
    pub fn release<E>(
        &mut self,
        cancel: impl FnOnce(O) -> Result<(), E>,
        mut notice: impl FnMut(&'static str),
    ) {
        self.cancel_paste(Cancel::Device, &mut notice);
        if let Some(transfer) = self.offered.withdraw() {
            if cancel(transfer).is_err() {
                notice("clipboard send cancelled: destination restore failed");
            }
        }
    }

    pub fn withdraw<E>(
        &mut self,
        cancel: impl FnOnce(O) -> Result<(), E>,
        notice: impl FnOnce(&'static str),
    ) {
        if let Some(transfer) = self.offered.withdraw() {
            if cancel(transfer).is_err() {
                notice("clipboard send cancellation failed");
            }
        }
    }

    pub fn write<E>(
        &mut self,
        turn: crate::window::Turn,
        expired: impl FnOnce(&O) -> bool,
        step: impl FnOnce(&mut O) -> Result<bool, E>,
        notice: impl FnOnce(&'static str),
    ) {
        if self
            .offered
            .advance(|outgoing| {
                if turn.transfer_due(expired(outgoing)) {
                    step(outgoing)
                } else {
                    Ok(false)
                }
            })
            .is_err()
        {
            notice("clipboard send failed");
        }
    }
}

/// A window's current offer and one independent delivery, if any.
pub struct Offered<O> {
    text: Option<Source>,
    outgoing: Option<O>,
}

impl<O> Default for Offered<O> {
    fn default() -> Self {
        Self {
            text: None,
            outgoing: None,
        }
    }
}

impl<O> Offered<O> {
    pub fn offer<E>(
        &mut self,
        access: Access,
        serial: Option<u32>,
        text: Source,
        publish: impl FnOnce(u32) -> Result<(), E>,
    ) -> Result<(), OfferError<E>> {
        use OfferError::*;
        access.check().map_err(Refused)?;
        let serial = serial.ok_or(Refused(Refusal::NoSerial))?;
        if self.sending() {
            return Err(Refused(Refusal::Sending));
        }
        if text.len() > MAX_BYTES {
            return Err(Refused(Refusal::TooLong));
        }
        if let Err(error) = publish(serial) {
            self.text = None;
            return Err(Transport(error));
        }
        self.text = Some(text);
        Ok(())
    }

    pub fn sending(&self) -> bool {
        self.outgoing.is_some()
    }

    /// A busy send ignores the request and drops the unopened endpoint
    /// held by the callback. A live delivery owns its own text reference.
    pub fn send(&mut self, begin: impl FnOnce(Source) -> Option<O>) -> Result<(), &'static str> {
        if self.sending() {
            return Ok(());
        }
        let text = self
            .text
            .as_ref()
            .ok_or("clipboard send: no text behind the source")?;
        let owned = text
            .try_clone()
            .map_err(|_| "clipboard send refused: memory limit")?;
        self.outgoing = Some(begin(owned).ok_or("clipboard send refused")?);
        Ok(())
    }

    /// Cancellation by the compositor leaves an accepted send running.
    pub fn cancelled(&mut self) {
        self.text = None;
    }

    /// A local withdrawal or device loss also takes the active endpoint.
    pub fn withdraw(&mut self) -> Option<O> {
        self.cancelled();
        self.outgoing.take()
    }

    pub fn advance<E>(&mut self, step: impl FnOnce(&mut O) -> Result<bool, E>) -> Result<(), E> {
        if let Some(mut transfer) = self.outgoing.take() {
            if !step(&mut transfer)? {
                self.outgoing = Some(transfer);
            }
        }
        Ok(())
    }
}

/// A completed paste owns the original bytes until the handler returns.
#[derive(Debug, Eq, PartialEq)]
pub enum Payload {
    Text(String),
    Image { mime: String, bytes: Vec<u8> },
}

impl Payload {
    pub fn text(bytes: Vec<u8>) -> Result<String, &'static str> {
        String::from_utf8(bytes).map_err(|_| "clipboard text is not UTF-8")
    }

    pub fn input(&self) -> crate::window::Input<'_> {
        match self {
            Self::Text(text) => crate::window::Input::Paste(text),
            Self::Image { mime, bytes } => crate::window::Input::PasteImage { mime, bytes },
        }
    }
}

/// One incoming transfer. Only a successful image request can attach
/// a MIME type, and the spelling lives exactly as long as the transfer.
pub struct Paste<I> {
    pending: Option<(I, Option<String>)>,
}

impl<I> Default for Paste<I> {
    fn default() -> Self {
        Self { pending: None }
    }
}

impl<I> Paste<I> {
    pub fn active(&self) -> bool {
        self.pending.is_some()
    }

    pub fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }

    fn check(&self, access: Access) -> Result<(), Refusal> {
        access.check()?;
        if self.active() {
            return Err(Refusal::Pasting);
        }
        Ok(())
    }

    pub fn text(
        &mut self,
        access: Access,
        available: bool,
        start: impl FnOnce() -> Result<I, Refusal>,
    ) -> Result<(), Refusal> {
        self.check(access)?;
        if !available {
            return Err(Refusal::NoSelection);
        }
        self.pending = Some((start()?, None));
        Ok(())
    }

    pub fn image(
        &mut self,
        access: Access,
        available: bool,
        start: impl FnOnce() -> Result<(I, String), Refusal>,
    ) -> Result<(), Refusal> {
        self.check(access)?;
        if !available {
            return Err(Refusal::NoImage);
        }
        let (transfer, mime) = start()?;
        self.pending = Some((transfer, Some(mime)));
        Ok(())
    }

    /// Queued focus and selection events precede delivery. A busy turn
    /// may still retire an expired transfer.
    pub fn receive<E: From<&'static str>>(
        &mut self,
        turn: crate::window::Turn,
        focused: bool,
        expired: impl FnOnce(&I) -> bool,
        read: impl FnOnce(&mut I) -> Result<bool, E>,
        finish: impl FnOnce(I) -> Result<Vec<u8>, E>,
    ) -> Result<Option<Payload>, Notice<E>> {
        let completed = self
            .advance(|transfer| {
                if turn.transfer_due(expired(transfer)) {
                    read(transfer)
                } else {
                    Ok(false)
                }
            })
            .map_err(Notice::Failed)?;
        let Some((transfer, mime)) = completed else {
            return Ok(None);
        };
        let bytes = finish(transfer).map_err(Notice::Failed)?;
        let payload = match mime {
            Some(mime) => Payload::Image { mime, bytes },
            None => Payload::Text(
                Payload::text(bytes).map_err(|reason| Notice::Failed(E::from(reason)))?,
            ),
        };
        if !focused {
            return Err(Notice::FocusLost);
        }
        Ok(Some(payload))
    }

    /// Leave the endpoint and MIME paired until completion. A failed
    /// step discards both and can never publish a partial payload.
    pub fn advance<E>(
        &mut self,
        step: impl FnOnce(&mut I) -> Result<bool, E>,
    ) -> Result<Option<(I, Option<String>)>, E> {
        let Some((mut transfer, mime)) = self.pending.take() else {
            return Ok(None);
        };
        if step(&mut transfer)? {
            return Ok(Some((transfer, mime)));
        }
        self.pending = Some((transfer, mime));
        Ok(None)
    }
}

/// Request failure before the first transfer step.
pub enum StartError<E> {
    Endpoint(E),
    Transport(String),
}

#[derive(Debug, Eq, PartialEq)]
pub enum Notice<E> {
    FocusLost,
    Replaced,
    Endpoint(E),
    Failed(E),
}

impl<E: core::fmt::Display> Notice<E> {
    pub fn render(self, scratch: &mut [u8; 128]) -> &str {
        match self {
            Self::FocusLost => Cancel::Focus.message(),
            Self::Replaced => "paste cancelled: a copy replaced the selection",
            Self::Endpoint(error) => td_alloc::format_into(
                scratch,
                format_args!("paste refused: clipboard endpoint: {error}"),
            )
            .unwrap_or("paste refused: clipboard endpoint"),
            Self::Failed(error) => {
                td_alloc::format_into(scratch, format_args!("paste failed: {error}"))
                    .unwrap_or("paste failed")
            }
        }
    }
}

/// Borrow the transfers for a single handler invocation. The press serial
/// and deferred outcomes never become part of the persistent clipboard.
pub struct Callback<'a, I, O, E> {
    offered: &'a mut Offered<O>,
    paste: &'a mut Paste<I>,
    access: Access,
    serial: Option<u32>,
    feedback: Feedback<E>,
}

struct Feedback<E> {
    notice: Option<Notice<E>>,
    error: Option<String>,
}

impl<'a, I, O, E> Callback<'a, I, O, E> {
    pub fn new(
        offered: &'a mut Offered<O>,
        paste: &'a mut Paste<I>,
        access: Access,
        serial: Option<u32>,
    ) -> Self {
        Self {
            offered,
            paste,
            access,
            serial,
            feedback: Feedback {
                notice: None,
                error: None,
            },
        }
    }

    pub fn pasting(&self) -> bool {
        self.paste.active()
    }

    pub fn offer(
        &mut self,
        text: Source,
        publish: impl FnOnce(u32) -> Result<(), String>,
    ) -> Result<(), Refusal> {
        match self
            .offered
            .offer(self.access(), self.serial, text, publish)
        {
            Ok(()) => {
                if self.paste.cancel() {
                    self.feedback.notice = Some(Notice::Replaced);
                }
                Ok(())
            }
            Err(OfferError::Refused(why)) => Err(why),
            Err(OfferError::Transport(error)) => {
                Err(self.feedback.refuse(StartError::Transport(error)))
            }
        }
    }

    fn access(&self) -> Access {
        Access {
            device: self.access.device && self.feedback.error.is_none(),
            ..self.access
        }
    }
}

impl<E> Feedback<E> {
    fn refuse(&mut self, error: StartError<E>) -> Refusal {
        match error {
            StartError::Endpoint(why) => {
                self.notice = Some(Notice::Endpoint(why));
                Refusal::NoEndpoint
            }
            StartError::Transport(error) => {
                self.error = Some(error);
                Refusal::NoDevice
            }
        }
    }
}

impl<I, O, E> Callback<'_, I, O, E> {
    pub fn text(
        &mut self,
        available: bool,
        start: impl FnOnce() -> Result<I, StartError<E>>,
    ) -> Result<(), Refusal> {
        self.paste.text(self.access(), available, || {
            start().map_err(|e| self.feedback.refuse(e))
        })
    }

    pub fn image(
        &mut self,
        available: bool,
        start: impl FnOnce() -> Result<(I, String), StartError<E>>,
    ) -> Result<(), Refusal> {
        self.paste.image(self.access(), available, || {
            start().map_err(|e| self.feedback.refuse(e))
        })
    }

    pub fn finish(self, notice: impl FnOnce(&str)) -> Result<(), String>
    where
        E: core::fmt::Display,
    {
        if let Some(message) = self.feedback.notice {
            notice(message.render(&mut [0; 128]));
        }
        self.feedback.error.map_or(Ok(()), Err)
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
    fn copy(&mut self, text: Arc<str>) -> Result<(), Refusal>;
    /// Offers text without converting or discarding its budget ownership.
    /// Adapters must explicitly support this; the default refuses intact.
    fn copy_owned(&mut self, _text: OwnedText) -> Result<(), Refusal> {
        Err(Refusal::UnsupportedOwnership)
    }
    /// Asks the selection for its text over a fresh private endpoint, the
    /// window focused; it arrives as `Input::Paste` when whole, or a
    /// notice says why not.
    fn paste(&mut self) -> Result<(), Refusal>;
    /// Whether the selection offers a picture `paste_image` could ask
    /// for; none without a clipboard.
    fn has_image(&self) -> bool {
        false
    }
    /// Asks the selection for its picture as `paste` asks for text; it
    /// arrives as `Input::PasteImage` when whole. Refused as `NoImage`
    /// where `has_image` is false.
    fn paste_image(&mut self) -> Result<(), Refusal> {
        Err(Refusal::NoImage)
    }
}

/// Selection operations that require a connection or a fresh endpoint.
pub trait Device {
    type Incoming;
    type Outgoing;
    type Error: core::fmt::Display + From<&'static str>;

    fn access(&self) -> Access;
    fn has_text(&self) -> bool;
    fn has_image(&self) -> bool;
    fn publish(&mut self, serial: u32) -> Result<(), String>;
    type Peer;
    fn open(&mut self, receiver: Receiver) -> Result<(Self::Incoming, Self::Peer), Self::Error>;
    fn begin_error(error: BeginError) -> Self::Error;
    fn receive_text(&mut self, peer: &Self::Peer) -> Result<(), String>;
    fn receive_image(&mut self, peer: &Self::Peer) -> Result<String, String>;
}

/// Only pass a peer to the transport after the receiver has admitted
/// scratch and a deadline. Retain the reader only on successful send.
fn receive<D: Device, M>(
    device: &mut D,
    receiver: Result<Receiver, BeginError>,
    request: impl FnOnce(&mut D, &D::Peer) -> Result<M, String>,
) -> Result<(D::Incoming, M), StartError<D::Error>> {
    let receiver = receiver.map_err(|error| StartError::Endpoint(D::begin_error(error)))?;
    let (incoming, peer) = device.open(receiver).map_err(StartError::Endpoint)?;
    let metadata = request(device, &peer).map_err(StartError::Transport)?;
    Ok((incoming, metadata))
}

/// The press serial and any deferred failure live for one callback.
pub struct WindowClipboard<'w, D: Device> {
    device: &'w mut D,
    callback: Callback<'w, D::Incoming, D::Outgoing, D::Error>,
    storage: &'w dyn td_alloc::Reservations,
    now: u64,
}

impl<'w, D: Device> WindowClipboard<'w, D> {
    pub fn new_in(
        storage: &'w dyn td_alloc::Reservations,
        device: &'w mut D,
        board: &'w mut Transfers<D::Incoming, D::Outgoing>,
        serial: Option<u32>,
        now: u64,
    ) -> Self {
        Self {
            callback: Callback::new(
                &mut board.offered,
                &mut board.paste,
                device.access(),
                serial,
            ),
            device,
            storage,
            now,
        }
    }

    fn offer(&mut self, text: Source) -> Result<(), Refusal> {
        self.callback
            .offer(text, |serial| self.device.publish(serial))
    }

    pub fn finish(self, notice: impl FnOnce(&str)) -> Result<(), String> {
        self.callback.finish(notice)
    }
}

impl<D: Device> Clipboard for WindowClipboard<'_, D> {
    fn available(&self) -> bool {
        self.device.access().device
    }
    fn has_text(&self) -> bool {
        self.device.has_text()
    }
    fn has_image(&self) -> bool {
        self.device.has_image()
    }
    fn pasting(&self) -> bool {
        self.callback.pasting()
    }
    fn copy(&mut self, text: Arc<str>) -> Result<(), Refusal> {
        self.offer(Source::Legacy(text))
    }
    fn copy_owned(&mut self, text: OwnedText) -> Result<(), Refusal> {
        self.offer(Source::Owned(text))
    }
    fn paste(&mut self) -> Result<(), Refusal> {
        self.callback.text(self.device.has_text(), || {
            receive(
                self.device,
                Receiver::text_in(self.storage, self.now, MAX_BYTES),
                D::receive_text,
            )
            .map(|(reader, ())| reader)
        })
    }
    fn paste_image(&mut self) -> Result<(), Refusal> {
        self.callback.image(self.device.has_image(), || {
            receive(
                self.device,
                Receiver::image_in(self.storage, self.now),
                D::receive_image,
            )
        })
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
    fn copy(&mut self, _: Arc<str>) -> Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
    fn copy_owned(&mut self, _: OwnedText) -> Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
    fn paste(&mut self) -> Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
    fn paste_image(&mut self) -> Result<(), Refusal> {
        Err(Refusal::NoDevice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Selection {
        opened: usize,
        requests: usize,
        published: Vec<u32>,
    }
    impl Device for Selection {
        type Incoming = u64;
        type Outgoing = ();
        type Error = &'static str;
        fn access(&self) -> Access {
            Access {
                device: true,
                focused: true,
            }
        }
        fn has_text(&self) -> bool {
            true
        }
        fn has_image(&self) -> bool {
            true
        }
        fn publish(&mut self, serial: u32) -> Result<(), String> {
            self.published.push(serial);
            Ok(())
        }
        type Peer = ();
        fn begin_error(_: BeginError) -> Self::Error {
            "storage"
        }
        fn open(&mut self, receiver: Receiver) -> Result<(u64, ()), Self::Error> {
            self.opened += 1;
            if self.opened == 2 {
                return Err("unavailable");
            }
            assert!(!receiver.expired(5030));
            assert!(receiver.expired(5031));
            Ok((31, ()))
        }
        fn receive_text(&mut self, _: &()) -> Result<(), String> {
            self.requests += 1;
            Ok(())
        }
        fn receive_image(&mut self, _: &()) -> Result<String, String> {
            self.requests += 1;
            Ok("image/png".into())
        }
    }

    #[test]
    fn endpoint_admission_precedes_open_and_transport() {
        for allowance in [Some(0), Some(1), None] {
            let policy = allowance
                .map(td_alloc::Alloc::new)
                .unwrap_or(td_alloc::Alloc::UNLIMITED);
            let mut device = Selection::default();
            let result = receive(
                &mut device,
                Receiver::text_in(&policy, 31, MAX_BYTES),
                Selection::receive_text,
            );
            if allowance == Some(0) {
                assert!(matches!(result, Err(StartError::Endpoint("storage"))));
                assert_eq!((device.opened, device.requests), (0, 0));
            } else {
                assert!(result.is_ok());
                assert_eq!((device.opened, device.requests), (1, 1));
            }
        }
        let mut device = Selection::default();
        let storage = td_alloc::Alloc::UNLIMITED;
        let result = receive(&mut device, Receiver::image_in(&storage, 31), |_, _| {
            Err::<(), _>("lost".into())
        });
        assert!(matches!(result,Err(StartError::Transport(s)) if s=="lost"));
        assert_eq!(device.opened, 1);
    }

    #[test]
    fn the_window_adapter_limits_serial_and_feedback_to_one_callback() -> Result<(), String> {
        let mut board = Transfers::default();
        let mut device = Selection::default();
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut clipboard =
            WindowClipboard::new_in(&storage, &mut device, &mut board, Some(17), 31);
        assert_eq!(clipboard.paste_image(), Ok(()));
        assert_eq!(clipboard.paste(), Err(Refusal::Pasting));
        assert_eq!(clipboard.copy("text".into()), Ok(()));
        assert!(!clipboard.pasting());
        let mut notices = Vec::new();
        clipboard.finish(|why| notices.push(String::from(why)))?;
        let mut clipboard = WindowClipboard::new_in(&storage, &mut device, &mut board, None, 49);
        assert_eq!(clipboard.copy("another".into()), Err(Refusal::NoSerial));
        assert_eq!(clipboard.paste(), Err(Refusal::NoEndpoint));
        clipboard.finish(|why| notices.push(String::from(why)))?;
        assert_eq!((device.opened, device.requests), (2, 1));
        assert_eq!(device.published, [17]);
        assert_eq!(
            notices,
            [
                "paste cancelled: a copy replaced the selection",
                "paste refused: clipboard endpoint: unavailable"
            ]
        );
        Ok(())
    }

    #[test]
    fn a_busy_send_drops_only_its_new_right_and_release_ends_the_first() {
        use core::cell::Cell;
        struct Right<'a>(&'a Cell<u32>);
        impl Drop for Right<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let drops = Cell::new(0);
        let mut board = Transfers::<(), _>::default();
        board.offered.text = Some(Source::Legacy("test".into()));
        let mut notices = Vec::new();
        let mut opened = 0;
        let mut cancelled = 0;
        for (event, expected) in [
            (ClipboardEvent::Send(Right(&drops)), 0),
            (ClipboardEvent::Send(Right(&drops)), 1),
            (ClipboardEvent::Cancelled, 1),
            (ClipboardEvent::Released, 2),
        ] {
            board.event(
                event,
                |right, _| {
                    opened += 1;
                    Some(right)
                },
                |_| {
                    cancelled += 1;
                    Ok::<_, ()>(())
                },
                |why| notices.push(why),
            );
            assert_eq!(drops.get(), expected);
        }
        assert_eq!((opened, cancelled), (1, 1));
        assert!(notices.is_empty());
        assert!(!board.pending());
    }

    #[test]
    fn release_and_withdrawal_retire_each_endpoint_once() -> Result<(), Refusal> {
        use crate::window::Turn;
        for release in [true, false] {
            let mut transfers = Transfers::<u32, u32>::default();
            transfers.paste.text(
                Access {
                    device: true,
                    focused: true,
                },
                true,
                || Ok(1),
            )?;
            transfers.offered.outgoing = Some(2);
            let mut notices = Vec::new();
            let mut report = |why| notices.push(why);
            let cancel = |id| {
                assert_eq!(id, 2);
                Err(())
            };
            transfers.write(Turn::Busy, |_| false, |_| Err(()), &mut report);
            if release {
                transfers.release(cancel, &mut report);
                transfers.release(cancel, &mut report);
                assert_eq!(
                    notices,
                    [
                        "paste cancelled: the clipboard went away",
                        "clipboard send cancelled: destination restore failed"
                    ]
                );
            } else {
                transfers.withdraw(cancel, &mut report);
                transfers.withdraw(cancel, &mut report);
                assert!(transfers.pending());
                transfers.cancel_paste(Cancel::Focus, &mut report);
                assert_eq!(
                    notices,
                    [
                        "clipboard send cancellation failed",
                        "paste cancelled: focus lost"
                    ]
                );
            }
            assert!(!transfers.pending());
        }
        Ok(())
    }

    #[test]
    fn a_busy_turn_only_steps_an_expired_send() {
        use crate::window::Turn;
        let mut transfers = Transfers::<(), u32>::default();
        transfers.offered.outgoing = Some(0);
        let mut notices = Vec::new();
        for (turn, expired) in [(Turn::Busy, false), (Turn::Idle, false), (Turn::Busy, true)] {
            transfers.write(
                turn,
                |_| expired,
                |steps| {
                    *steps += 1;
                    if expired {
                        assert_eq!(*steps, 2);
                        Err(())
                    } else {
                        Ok(false)
                    }
                },
                |why| notices.push(why),
            );
        }
        assert_eq!(notices, ["clipboard send failed"]);
        assert!(!transfers.pending());
    }

    #[test]
    fn delivery_waits_for_idle_and_preserves_the_image_storage() -> Result<(), Refusal> {
        use crate::window::Turn;
        let access = Access {
            device: true,
            focused: true,
        };
        let mut paste = Paste::default();
        let bytes = vec![0xff, 1, 2];
        let storage = bytes.as_ptr();
        paste.image(access, true, || Ok((bytes, "IMAGE/PNG".into())))?;
        let receive = |paste: &mut Paste<Vec<u8>>, turn, focused| {
            paste.receive(turn, focused, |_| false, |_| Ok::<_, &str>(true), Ok)
        };
        assert_eq!(receive(&mut paste, Turn::Busy, true), Ok(None));
        assert!(matches!(receive(&mut paste,Turn::Idle,true),
            Ok(Some(Payload::Image{mime,bytes})) if mime == "IMAGE/PNG" && bytes.as_ptr()==storage));
        paste.text(access, true, || Ok(vec![0xff]))?;
        assert_eq!(
            receive(&mut paste, Turn::Idle, true),
            Err(Notice::Failed("clipboard text is not UTF-8"))
        );
        paste.text(access, true, || Ok(vec![b'a']))?;
        assert_eq!(
            receive(&mut paste, Turn::Idle, false),
            Err(Notice::FocusLost)
        );
        paste.text(access, true, || Ok(vec![]))?;
        assert_eq!(
            paste.receive(Turn::Busy, true, |_| true, |_| Err("deadline"), Ok),
            Err(Notice::Failed("deadline"))
        );
        assert!(!paste.active());
        Ok(())
    }

    #[test]
    fn callback_reports_local_failure_then_stops_at_the_first_transport_error() {
        let mut offer = Offered::<()>::default();
        let mut paste = Paste::<u32>::default();
        let access = Access {
            device: true,
            focused: true,
        };
        let mut callback = Callback::new(&mut offer, &mut paste, access, Some(8));
        assert_eq!(
            callback.image(true, || Err(StartError::Endpoint("full"))),
            Err(Refusal::NoEndpoint)
        );
        assert_eq!(
            callback.text(true, || Err(StartError::Transport("broken".into()))),
            Err(Refusal::NoDevice)
        );
        assert_eq!(callback.text(true, || Ok(1)), Err(Refusal::NoDevice));
        assert_eq!(
            callback.offer(Source::Legacy(Arc::from("unused")), |_| Ok(())),
            Err(Refusal::NoDevice)
        );
        let mut notified = false;
        assert_eq!(
            callback.finish(|why| {
                assert_eq!(why, "paste refused: clipboard endpoint: full");
                notified = true;
            }),
            Err("broken".into())
        );
        assert!(notified && !paste.active());
    }

    #[test]
    fn the_copy_serial_and_notice_belong_to_one_callback() -> Result<(), Refusal> {
        let mut offer = Offered::<()>::default();
        let mut paste = Paste::default();
        let access = Access {
            device: true,
            focused: true,
        };
        let mut callback = Callback::<_, _, &str>::new(&mut offer, &mut paste, access, Some(8));
        callback.text(true, || Ok(1))?;
        assert!(callback.pasting());
        callback.offer(Source::Legacy(Arc::from("copy")), |serial| {
            assert_eq!(serial, 8);
            Ok(())
        })?;
        assert!(!callback.pasting());
        let mut notices = 0;
        assert_eq!(callback.finish(|_| notices += 1), Ok(()));
        let mut next = Callback::<_, _, &str>::new(&mut offer, &mut paste, access, None);
        assert_eq!(
            next.offer(Source::Legacy(Arc::from("next")), |_| Ok(())),
            Err(Refusal::NoSerial)
        );
        assert_eq!(next.finish(|_| notices += 1), Ok(()));
        assert_eq!(notices, 1);
        Ok(())
    }

    #[test]
    fn paste_authority_and_exclusivity_precede_endpoint_creation() {
        let mut paste = Paste::default();
        let mut access = Access {
            device: false,
            focused: false,
        };
        let mut calls = 0;
        let mut start = || {
            calls += 1;
            Ok(())
        };
        assert_eq!(paste.text(access, true, &mut start), Err(Refusal::NoDevice));
        access.device = true;
        assert_eq!(paste.text(access, true, &mut start), Err(Refusal::NoFocus));
        access.focused = true;
        assert_eq!(
            paste.text(access, false, &mut start),
            Err(Refusal::NoSelection)
        );
        assert_eq!(
            paste.image(access, false, || Err(Refusal::NoEndpoint)),
            Err(Refusal::NoImage)
        );
        assert_eq!(paste.text(access, true, &mut start), Ok(()));
        assert_eq!(paste.text(access, false, &mut start), Err(Refusal::Pasting));
        assert_eq!(calls, 1);
        assert!(paste.cancel());
        assert!(!paste.cancel());
        assert_eq!(
            paste.text(access, true, || Err(Refusal::NoEndpoint)),
            Err(Refusal::NoEndpoint)
        );
        assert!(!paste.active());
    }

    #[test]
    fn only_the_completed_picture_reports_its_mime() {
        let mut paste = Paste::default();
        let access = Access {
            device: true,
            focused: true,
        };
        assert_eq!(
            paste.image(access, true, || Ok((1, String::from("IMAGE/PNG")))),
            Ok(())
        );
        assert_eq!(
            paste.advance(|n| {
                *n += 1;
                Ok::<_, ()>(false)
            }),
            Ok(None)
        );
        assert!(paste.active());
        assert_eq!(
            paste.advance(|_| Ok::<_, ()>(true)),
            Ok(Some((2, Some(String::from("IMAGE/PNG")))))
        );
        assert!(!paste.active());
        assert_eq!(
            paste.image(access, true, || Ok((3, String::from("image/jpeg")))),
            Ok(())
        );
        assert_eq!(paste.advance(|_| Err(9)), Err(9));
        assert_eq!(paste.text(access, true, || Ok(4)), Ok(()));
        assert_eq!(paste.advance(|_| Ok::<_, ()>(true)), Ok(Some((4, None))));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_delivery_keeps_one_owner_after_source_cancellation() {
        let budget = td_alloc::Budget::new(4096).unwrap();
        let empty = budget.used();
        let text = Source::Owned(OwnedText::copy(&budget, &"x".repeat(81)).unwrap());
        let access = Access {
            device: true,
            focused: true,
        };
        let mut offer = Offered::default();
        offer
            .offer(access, Some(31), text, |id| {
                assert_eq!(id, 31);
                Ok::<_, ()>(())
            })
            .unwrap();
        offer.send(Some).unwrap();
        let mut started = false;
        offer
            .send(|text| {
                started = true;
                Some(text)
            })
            .unwrap();
        assert!(!started);
        assert_eq!(
            offer.offer(
                access,
                Some(32),
                Source::Legacy("y".into()),
                |_| Ok::<_, ()>(())
            ),
            Err(OfferError::Refused(Refusal::Sending))
        );
        offer.cancelled();
        assert!(budget.used() > empty);
        offer
            .advance(|text| {
                assert_eq!(text.len(), 81);
                Ok::<_, ()>(false)
            })
            .unwrap();
        assert!(offer.sending());
        drop(offer.withdraw());
        assert_eq!(budget.used(), empty);
        assert!(!offer.sending());
        assert!(offer.send(Some).is_err());
    }

    #[test]
    fn local_refusal_preserves_an_offer_but_transport_failure_forgets_it() {
        let mut offer = Offered::<()>::default();
        let access = Access {
            device: true,
            focused: true,
        };
        let text = || Source::Legacy("old".into());
        assert_eq!(
            offer.offer(access, Some(1), text(), |_| Ok::<_, ()>(())),
            Ok(())
        );
        for (gate, expected) in [
            (
                Access {
                    device: false,
                    focused: false,
                },
                Refusal::NoDevice,
            ),
            (
                Access {
                    device: true,
                    focused: false,
                },
                Refusal::NoFocus,
            ),
            (access, Refusal::NoSerial),
        ] {
            assert_eq!(
                offer.offer(gate, None, Source::Legacy("new".into()), |_| Err(())),
                Err(OfferError::Refused(expected))
            );
        }
        assert_eq!(
            offer.send(|text| {
                assert_eq!(&*text, "old");
                Some(())
            }),
            Ok(())
        );
        assert_eq!(offer.advance(|_| Err(7)), Err(7));
        assert_eq!(
            offer.offer(access, Some(2), text(), |_| Err(9)),
            Err(OfferError::Transport(9))
        );
        assert!(offer.send(|_| Some(())).is_err());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn headless_copy_releases_the_last_owner_on_refusal() {
        let budget = td_alloc::Budget::new(4096).unwrap();
        let empty = budget.used();
        let text = OwnedText::copy(&budget, &"é".repeat(41)).unwrap();
        assert!(budget.used() > empty);
        assert_eq!(NoClipboard.copy_owned(text), Err(Refusal::NoDevice));
        assert_eq!(budget.used(), empty);
        assert_eq!(NoClipboard.paste_image(), Err(Refusal::NoDevice));
    }
}
