//! Clipboard requests independent of the display transport.
pub use crate::clipboard_text::{OwnedText, TextError, MAX_BYTES};
use td_std::sync::Arc;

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
