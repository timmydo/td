//! Bounded, nonblocking clipboard endpoints under an explicit clock:
//! the text a window offered, written to the right a
//! `wl_data_source.send` hands it (`Outgoing`), and the selection's
//! text or picture, read from the private socket pair a
//! `wl_data_offer.receive` is given the far end of (`Incoming`). Each
//! transfer has a five-second deadline from `begin` and makes at most
//! four I/O attempts a step, of 16 KiB, or 256 KiB for a picture, so a
//! peer that stalls or floods holds up no turn; a failure is terminal
//! and no prefix of a failed or unfinished transfer is ever handed on.
//! These are transport owners, not clipboard ownership: the data
//! device, its offers and the live source are the client's (`client`),
//! and what is offered or pasted is the consumer's. The widget window
//! (`window`) owns one of each; td-editor's window owns its own
//! `Outgoing` and an `Incoming` of its own that admits the paste as it
//! arrives.
//!
//! The send's right is a pipe or socket the compositor created, whose
//! open-file description it may still share; `Outgoing` adds
//! `O_NONBLOCK` to that description's status word through the raw
//! module's two pinned `fcntl` commands (UNSAFE.md, td-ui) and restores the
//! exact original word when it is done or cancelled, best-effort on
//! drop. The receive's endpoint is this process's own socket, made
//! nonblocking by safe `std`.

use crate::sys;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
pub use td_widgets::clipboard::{OwnedText, TextError, MAX_BYTES};
pub(crate) use td_widgets::transfer::Source as Text;
pub use td_widgets::transfer::MAX_IMAGE_BYTES;
use td_widgets::transfer::{Attempt, BeginError, Error, Receiver, Sender};

static STORAGE: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

fn attempt(result: io::Result<usize>) -> Attempt<io::Error> {
    match result {
        Ok(n) => Attempt::Count(n),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Attempt::Interrupted,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Attempt::Blocked,
        Err(e) => Attempt::Failed(e),
    }
}

const O_NONBLOCK: usize = 0o4000;
const O_ACCMODE: usize = 3;

/// The received write endpoint, never a regular file or a device. Its
/// status flags are the open-file description's, shared with whoever
/// else holds it, so the exact original word is restored on close.
struct Destination {
    file: Option<File>,
    original: usize,
}

impl Destination {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        let file = File::from(fd);
        let kind = file.metadata()?.file_type();
        if !kind.is_fifo() && !kind.is_socket() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let original = sys::status(&file)?;
        if !matches!(original & O_ACCMODE, 1 | 2) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        // The owner exists before the flag is set, so every exit after
        // it, a refused readback included, restores the original word.
        let destination = Self {
            file: Some(file),
            original,
        };
        let file = destination
            .file
            .as_ref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))?;
        sys::set_status(file, original | O_NONBLOCK)?;
        if sys::status(file)? != original | O_NONBLOCK {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        Ok(destination)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))?
            .write(bytes)
    }

    /// Restores the original status word with readback; std closes the
    /// descriptor after. Once.
    fn close(&mut self) -> io::Result<()> {
        let Some(file) = self.file.take() else {
            return Ok(());
        };
        sys::set_status(&file, self.original)?;
        if sys::status(&file)? != self.original {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        Ok(())
    }
}

impl Drop for Destination {
    fn drop(&mut self) {
        // Best effort: a drop cannot report a restoration that failed.
        let _ = self.close();
    }
}

/// An immutable UTF-8 text and the one exclusively used pipe or socket
/// it is written to. Status flags are shared with descriptor duplicates:
/// no other owner may concurrently write or change those flags.
/// Completion and cancel restore them; drop makes the same best-effort
/// attempt but cannot report an error. As with ordinary std pipe writes,
/// a broken pipe assumes Rust's default ignored SIGPIPE disposition;
/// embedders must not restore the default signal action.
pub struct Outgoing {
    destination: Destination,
    sender: Sender,
}

impl Outgoing {
    /// Whether a pending transfer must time out without writing more.
    pub fn expired(&self, now: u64) -> bool {
        self.sender.expired(now)
    }

    /// Owns the exact destination, refusing a non-pipe/socket or a
    /// read-only endpoint and a text past `MAX_BYTES`, and makes it
    /// nonblocking, read back, before any write.
    pub fn begin(fd: OwnedFd, text: Arc<str>, now: u64) -> io::Result<Self> {
        Self::begin_text(fd, Text::Legacy(text), now)
    }

    /// Retains the payload's original admission through completion or drop.
    pub fn begin_owned(fd: OwnedFd, text: OwnedText, now: u64) -> io::Result<Self> {
        Self::begin_text(fd, Text::Owned(text), now)
    }

    pub(crate) fn begin_text(fd: OwnedFd, text: Text, now: u64) -> io::Result<Self> {
        let sender =
            Sender::new(text, now).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(Self {
            destination: Destination::new(fd)?,
            sender,
        })
    }

    /// True once every byte was written and the flags restored. Failure
    /// is permanent and closes the endpoint; the peer may have received
    /// a prefix.
    pub fn step(&mut self, now: u64) -> io::Result<bool> {
        self.sender
            .step(
                now,
                &mut self.destination,
                |destination, bytes| attempt(destination.write(bytes)),
                Destination::close,
            )
            .map_err(|error| match error {
                Error::Deadline => io::Error::from(io::ErrorKind::TimedOut),
                Error::Io(error) => error,
                _ => io::Error::from(io::ErrorKind::InvalidData),
            })
    }

    /// Closes early, reporting a restoration that failed. Bytes already
    /// sent cannot be retracted.
    pub fn cancel(mut self) -> io::Result<()> {
        self.destination.close()
    }
}

/// A bounded reader of the selection's text, or its picture, over a
/// private socket pair; dropping it cancels the paste. The bytes are
/// handed on only whole, at EOF, text as UTF-8; bytes past the budget
/// (`MAX_BYTES`, or `MAX_IMAGE_BYTES` for a picture), a failed read or
/// a missed deadline poisons the transfer for good.
pub struct Incoming {
    stream: UnixStream,
    receiver: Receiver,
}

/// Keep known failures inline until a caller actually needs an io::Error.
#[derive(Debug)]
pub enum PasteError {
    Reason(&'static str),
    Io(io::Error),
}

impl From<&'static str> for PasteError {
    fn from(reason: &'static str) -> Self {
        Self::Reason(reason)
    }
}

impl From<BeginError> for PasteError {
    fn from(error: BeginError) -> Self {
        match error {
            BeginError::Clock => PasteError::Reason("clipboard clock exhausted"),
            BeginError::Storage => PasteError::Io(io::ErrorKind::OutOfMemory.into()),
        }
    }
}
impl From<io::Error> for PasteError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl PasteError {
    fn into_io(self) -> io::Error {
        match self {
            Self::Reason(reason) => io::Error::other(reason),
            Self::Io(error) => error,
        }
    }
}

impl std::fmt::Display for PasteError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reason(reason) => out.write_str(reason),
            Self::Io(error) if error.kind() == io::ErrorKind::OutOfMemory => {
                out.write_str("storage refused")
            }
            Self::Io(error) if error.kind() == io::ErrorKind::FileTooLarge => {
                out.write_str("the clipboard holds more than a paste takes")
            }
            // The OS description may itself require a heap allocation.
            Self::Io(error) => match error.raw_os_error() {
                Some(code) => write!(out, "os error {code}"),
                None => write!(out, "{:?}", error.kind()),
            },
        }
    }
}

fn read_error(error: Error<io::Error>) -> PasteError {
    match error {
        Error::Failed => PasteError::Reason("clipboard read already failed"),
        Error::Backwards => PasteError::Reason("clipboard clock moved backwards"),
        Error::Deadline => PasteError::Reason("clipboard read deadline"),
        Error::Length => PasteError::Reason("clipboard read length"),
        Error::Limit => PasteError::Io(io::ErrorKind::FileTooLarge.into()),
        Error::Storage => PasteError::Io(io::ErrorKind::OutOfMemory.into()),
        Error::Io(error) => PasteError::Io(error),
    }
}

/// Text transfers whose consumer admits each prefix as it arrives.
pub struct TextReader(td_widgets::transfer::ReadPump);
impl TextReader {
    pub fn begin_in(admission: &dyn td_alloc::Reservations, now: u64) -> io::Result<Self> {
        td_widgets::transfer::ReadPump::text_in(admission, now)
            .map(Self)
            .map_err(|e| PasteError::from(e).into_io())
    }
    pub fn expired(&self, now: u64) -> bool {
        self.0.expired(now)
    }
    pub fn complete(&self) -> bool {
        self.0.complete()
    }
    pub fn step(
        &mut self,
        now: u64,
        stream: &mut impl Read,
        check: impl FnOnce() -> io::Result<()>,
        mut push: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<bool> {
        self.0
            .step(
                now,
                check,
                |bytes| attempt(stream.read(bytes)),
                |bytes| push(bytes).map_err(Error::Io),
            )
            .map_err(|e| read_error(e).into_io())
    }
}

impl Incoming {
    /// Whether a pending transfer must time out without reading more.
    pub fn expired(&self, now: u64) -> bool {
        self.receiver.expired(now)
    }

    /// The receiver and the producer endpoint to hand the selection's
    /// offer; the caller drops its own copy of that endpoint after the
    /// hand-off, so EOF can arrive.
    pub fn begin(now: u64) -> io::Result<(Self, File)> {
        Self::begin_bounded(now, MAX_BYTES)
    }

    /// Receive UTF-8 text with a smaller application-specific byte limit.
    pub fn begin_bounded(now: u64, limit: usize) -> io::Result<(Self, File)> {
        Self::open_text(&STORAGE, now, limit).map_err(PasteError::into_io)
    }
    pub(crate) fn open_text(
        storage: &dyn td_alloc::Reservations,
        now: u64,
        limit: usize,
    ) -> Result<(Self, File), PasteError> {
        Self::open(Receiver::text_in(storage, now, limit))
    }

    /// The same for a picture, under `MAX_IMAGE_BYTES`.
    pub fn begin_image(now: u64) -> io::Result<(Self, File)> {
        Self::open_image(&STORAGE, now).map_err(PasteError::into_io)
    }
    pub(crate) fn open_image(
        storage: &dyn td_alloc::Reservations,
        now: u64,
    ) -> Result<(Self, File), PasteError> {
        Self::open(Receiver::image_in(storage, now))
    }

    fn open(receiver: Result<Receiver, BeginError>) -> Result<(Self, File), PasteError> {
        let receiver = receiver.map_err(PasteError::from)?;
        Self::with_receiver(receiver)
    }
    pub(crate) fn with_receiver(receiver: Receiver) -> Result<(Self, File), PasteError> {
        let (stream, peer) = UnixStream::pair()?;
        stream.set_nonblocking(true)?;
        Ok((Self { stream, receiver }, File::from(OwnedFd::from(peer))))
    }

    /// True only after EOF. A failure is permanent.
    pub fn step(&mut self, now: u64) -> io::Result<bool> {
        self.read_step(&STORAGE, now).map_err(PasteError::into_io)
    }
    pub(crate) fn read_step(
        &mut self,
        storage: &dyn td_alloc::Reservations,
        now: u64,
    ) -> Result<bool, PasteError> {
        self.receiver
            .step_in(storage, now, |bytes| attempt(self.stream.read(bytes)))
            .map_err(read_error)
    }

    /// The text, whole, of a transfer that reached EOF; not UTF-8 is a
    /// failure, as an unfinished transfer is.
    pub fn finish(self) -> io::Result<String> {
        self.into_text().map_err(PasteError::into_io)
    }
    pub(crate) fn into_text(self) -> Result<String, PasteError> {
        td_widgets::clipboard::Payload::text(self.into_bytes()?).map_err(PasteError::Reason)
    }

    /// The bytes, whole, of a transfer that reached EOF.
    pub fn finish_bytes(self) -> io::Result<Vec<u8>> {
        self.into_bytes().map_err(PasteError::into_io)
    }
    pub(crate) fn into_bytes(self) -> Result<Vec<u8>, PasteError> {
        self.receiver.finish().ok_or(PasteError::Reason(
            "clipboard transfer has no successful EOF",
        ))
    }
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn caller_can_refuse_either_scratch_or_payload() {
        let none = td_alloc::Alloc::new(0);
        let refused = |error: PasteError| error.into_io().kind() == io::ErrorKind::OutOfMemory;
        assert!(Incoming::open_text(&none, 0, MAX_BYTES).is_err_and(refused));
        assert!(Incoming::open_image(&none, 0).is_err_and(refused));
        let (mut incoming, mut peer) = Incoming::open_text(&STORAGE, 0, MAX_BYTES).unwrap();
        peer.write_all(b"prefix").unwrap();
        assert!(incoming.read_step(&none, 0).is_err_and(refused));
        assert!(incoming.finish_bytes().is_err());
    }
}
