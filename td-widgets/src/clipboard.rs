//! Clipboard requests independent of the display transport.
pub use crate::clipboard_text::{OwnedText, TextError, MAX_BYTES};
use crate::transfer::Source;
use td_std::{string::String, sync::Arc};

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
