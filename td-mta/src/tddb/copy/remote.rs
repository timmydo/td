//! The way to the other server: HTTPS, and what signs in there.
use super::super::settings::Secret;
use crate::{
    copying::{refused, Ask, Error, Remote},
    outbound_http::{self, Client, Request, ReusableClient},
    ports,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use td_alloc::{Budget, Buffer};
use td_crypto::TrustStore;

#[cfg(test)]
mod tests;

/// An answer that should be longer than this has a connection of its own. The
/// others share one, which ends after a minute: even 3 KiB a second do.
const SHORT: usize = 128 << 10;
/// How long a longer one may take: this, and as much as its length takes at
/// so many bytes a second. One that took too long is asked for again with
/// the time for the longest that is taken, on a connection of its own.
const ASKING: Duration = Duration::from_secs(60);
const SLOWEST: u64 = 16 << 10;

/// What a request shows to sign in.
pub(super) struct Basic(Secret);

impl Basic {
    /// Error Invalid says that no server would take it.
    pub(super) fn new(budget: &Budget, login: &str, password: &str) -> Result<Self, ports::Error> {
        const KIND: &[u8] = b"Basic ";
        let bad = |text: &str| text.is_empty() || text.chars().any(char::is_control);
        if bad(login) || bad(password) || login.contains(':') {
            return Err(ports::Error::Invalid);
        }
        let room = |length| {
            let room = Buffer::filled(budget, length, 0).map_err(|_| ports::Error::Capacity);
            room.map(Secret::new)
        };
        let mut plain = room(login.len() + 1 + password.len())?;
        let parts = [login.as_bytes(), b":", password.as_bytes()];
        let bytes = parts.into_iter().flatten();
        for (to, from) in plain.bytes_mut().iter_mut().zip(bytes) {
            *to = *from;
        }
        let mut header = room(KIND.len() + plain.bytes().len().div_ceil(3) * 4)?;
        let (kind, rest) = header
            .bytes_mut()
            .split_at_mut_checked(KIND.len())
            .ok_or(ports::Error::Capacity)?;
        kind.copy_from_slice(KIND);
        td_encoding::base64_into(plain.bytes(), rest).ok_or(ports::Error::Capacity)?;
        if header.bytes().len() > outbound_http::MAX_AUTHORIZATION {
            return Err(ports::Error::Invalid);
        }
        Ok(Self(header))
    }

    fn header(&self) -> Result<&str, Error> {
        std::str::from_utf8(self.0.bytes()).map_err(|_| Error::SignIn)
    }
}

/// The other server, asked for one thing at a time, over two connections at
/// most, as it has few for one client.
pub(super) struct Https<'a> {
    client: Client<'a>,
    kept: ReusableClient<'a>,
    basic: &'a Basic,
    go_on: &'a dyn Fn() -> bool,
    /// The last answer took too long.
    late: bool,
}

impl<'a> Https<'a> {
    /// `executable` is this program, which looks names up as a process of
    /// its own, and `origin` any address of that server. Once `go_on` says
    /// no, an answer that is still coming is left.
    pub(super) fn new(
        executable: &'a Path,
        origin: &'a str,
        trust: &'a TrustStore,
        basic: &'a Basic,
        go_on: &'a dyn Fn() -> bool,
    ) -> Result<Self, Error> {
        // Each connection ends by itself; what keeps them does not.
        let deadline = Instant::now().checked_add(Duration::from_secs(u32::MAX.into()));
        let deadline = deadline.ok_or(Error::Capacity)?;
        let client = || Client {
            executable,
            origin,
            trust,
            deadline,
        };
        Ok(Self {
            client: client(),
            kept: ReusableClient::new(client()).map_err(refused)?,
            basic,
            go_on,
            late: false,
        })
    }
}

/// How long a request may take on a connection of its own, or none if it
/// shares one. `late` says that the one before took too long.
fn alone(ask: &Ask<'_>, late: bool) -> Option<Duration> {
    let length = if late { ask.most } else { ask.likely };
    let slowly = Duration::from_secs(length as u64 / SLOWEST);
    (length > SHORT).then_some(ASKING + slowly)
}

impl Remote for Https<'_> {
    fn ask(
        &mut self,
        ask: Ask<'_>,
        take: &mut dyn FnMut(&[u8]) -> Result<(), outbound_http::Error>,
    ) -> Result<(), Error> {
        let request = Request {
            method: if ask.body.is_some() { "POST" } else { "GET" },
            url: ask.url,
            body: ask.body.unwrap_or_default(),
            content_type: "application/json",
            accept: "*/*",
            authorization: Some(self.basic.header()?),
            body_limit: ask.most,
        };
        let go_on = self.go_on;
        let take = |part: &[u8]| {
            if go_on() {
                take(part)
            } else {
                Err(outbound_http::Error::Transport)
            }
        };
        let done = match alone(&ask, self.late) {
            None => self.kept.exchange_success(request, take),
            Some(time) => Client {
                deadline: Instant::now() + time,
                ..self.client
            }
            .exchange_long(request, take),
        };
        self.late = matches!(done, Err(outbound_http::Error::Deadline));
        done.map(drop).map_err(refused)
    }
}
