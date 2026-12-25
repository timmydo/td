//! What a handshake gives its caller.
use super::connection::Connection;
use super::message::{Certificates, Protocol, HEADER};
use super::suite::{Suite, Version};
use super::Error;

/// What one record led to, and how much of the caller's output to send.
#[allow(clippy::large_enum_variant)] // The cure is a box, and there is no heap.
pub enum Progress<H, S> {
    More(H, usize),
    Done(Established<S>, usize),
}

/// A connection just made.
pub struct Established<S> {
    pub connection: Connection,
    pub protocol: Option<Protocol>,
    pub suite: Suite,
    pub peer: Peer<S>,
}

/// The certificates the peer was authenticated by, in the handshake's storage.
pub struct Peer<S> {
    storage: S,
    kept: usize,
    version: Version,
}

/// What a message leads to.
#[allow(clippy::large_enum_variant)] // As above.
pub(crate) enum Next<T> {
    State(T),
    Done(Connection, Option<Protocol>, Suite),
}

impl<S: AsRef<[u8]>> Peer<S> {
    pub(crate) fn new((storage, kept): (S, usize), version: Version) -> Self {
        Self {
            storage,
            kept,
            version,
        }
    }

    /// In DER, the leaf first, as presented. None is `None`: a client that was
    /// not asked for any.
    pub fn certificates(&self) -> Result<Option<Certificates<'_>>, Error> {
        if self.kept == 0 {
            return Ok(None);
        }
        let body = self.storage.as_ref().get(HEADER..self.kept);
        Certificates::parse(body.ok_or(Error::Decode)?, self.version).map(Some)
    }

    pub fn into_storage(self) -> S {
        self.storage
    }
}
