use super::{Error, Frame, Header, Message, Packet};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};

impl From<BudgetError> for Error {
    fn from(_: BudgetError) -> Self {
        Self::Memory
    }
}

/// Keep with the window's end of a connection. Never derive from a
/// received document or request number.
pub struct Peer(BudgetShared<()>);

impl Peer {
    pub fn try_clone(&self) -> Result<Self, Error> {
        Ok(Self(self.0.try_clone()?))
    }
    fn same(&self, other: &Self) -> bool {
        BudgetShared::ptr_eq(&self.0, &other.0)
    }
}

struct Site<P> {
    https: bool,
    host: BudgetString,
    peer: Peer,
    process: P,
    shown: u64,
}

/// One window, in a single privacy mode. P owns the connection and
/// must end its child on drop, including during eviction.
pub struct Sites<P> {
    sites: BudgetVec<Site<P>>,
    limit: usize,
    pub(super) sequence: u64,
}

#[derive(PartialEq, Eq)]
enum Pending {
    Idle,
    Task,
    Warned,
    Paint,
    Stopped,
}

/// Exclusive window-side handle for one incarnation of a document.
pub struct Route {
    peer: Peer,
    document: u64,
    request: u64,
    pending: Pending,
}

impl Route {
    pub fn peer(&self) -> &Peer {
        &self.peer
    }
    pub fn document(&self) -> u64 {
        self.document
    }
    pub fn request(&self) -> u64 {
        self.request
    }
    fn frame<'a>(&self, message: Message<'a>) -> Frame<'a> {
        Frame {
            document: self.document,
            request: self.request,
            message,
        }
    }
}

impl<P> Sites<P> {
    pub fn new(memory: &Budget, limit: usize) -> Result<Self, Error> {
        if !(1..=32).contains(&limit) {
            return Err(Error::Limit);
        }
        Ok(Self {
            sites: td_alloc::BudgetVec::with_capacity(memory, limit)?,
            limit,
            sequence: 0,
        })
    }
    fn tick(&mut self) -> Result<u64, Error> {
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Limit)?;
        Ok(self.sequence)
    }
    fn index(&self, peer: &Peer) -> Result<usize, Error> {
        self.sites
            .iter()
            .position(|s| s.peer.same(peer))
            .ok_or(Error::Stale)
    }
    pub fn process(&mut self, peer: &Peer) -> Result<&mut P, Error> {
        let at = self.index(peer)?;
        Ok(&mut self.sites.get_mut(at).ok_or(Error::Stale)?.process)
    }
    /// On disconnect or a malformed frame, retire every route on
    /// that connection. Reloading the site creates a fresh peer.
    pub fn disconnected(&mut self, peer: &Peer) -> bool {
        self.index(peer)
            .ok()
            .and_then(|i| self.sites.remove(i))
            .is_some()
    }
    /// Both directions of a private-mode transition end all children.
    pub fn clear(&mut self) {
        self.sites.clear()
    }
    /// Only foreground presentation, never a background timer or
    /// unsolicited child message, refreshes the eviction order.
    pub fn shown(&mut self, route: &Route) -> Result<(), Error> {
        let i = self.index(&route.peer)?;
        let stamp = self.tick()?;
        self.sites.get_mut(i).ok_or(Error::Stale)?.shown = stamp;
        Ok(())
    }
    /// The window supplies an already admitted final URL. Choose the
    /// site from that very address, before any content runs.
    pub fn load<'a>(
        &mut self,
        url: &'a str,
        markup: &'a str,
        launch: impl FnOnce(Peer) -> Option<P>,
    ) -> Result<(Route, Packet<'a>), Error> {
        let document = self.tick()?;
        let packet = Frame {
            document,
            request: document,
            message: Message::Load { url, markup },
        }
        .encode()?;
        let address = crate::address::parse(self.sites.budget(), url).map_err(|e| match e {
            td_url::AddressError::Storage => Error::Memory,
            _ => Error::Format,
        })?;
        let peer = if let Some(s) = self.sites.iter().find(|s| {
            s.https == address.https && s.host.as_str() == address.destination.host.as_str()
        }) {
            s.peer.try_clone()?
        } else {
            let b = self.sites.budget();
            let host = BudgetString::copy(b, &address.destination.host)?;
            let identity = Peer(BudgetShared::new(b, ())?);
            let route = identity.try_clone()?;
            let receiver = identity.try_clone()?;
            if self.sites.len() == self.limit {
                let victim = self
                    .sites
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, s)| s.shown)
                    .map(|(i, _)| i)
                    .ok_or(Error::Stale)?;
                self.sites.remove(victim).ok_or(Error::Stale)?;
            }
            let process = launch(receiver).ok_or(Error::Launch)?;
            self.sites
                .push_within_capacity(Site {
                    https: address.https,
                    host,
                    peer: identity,
                    process,
                    shown: 0,
                })
                .map_err(|_| Error::Limit)?;
            route
        };
        Ok((
            Route {
                peer,
                document,
                request: document,
                pending: Pending::Task,
            },
            packet,
        ))
    }

    pub fn begin(
        &mut self,
        route: &mut Route,
        message: Message<'_>,
    ) -> Result<Packet<'static>, Error> {
        self.index(&route.peer)?;
        if route.pending == Pending::Stopped {
            return Err(Error::Stale);
        }
        if message == Message::Stop {
            route.pending = Pending::Stopped;
            return route.frame(Message::Stop).encode();
        }
        if route.pending != Pending::Idle {
            return Err(Error::Busy);
        }
        let command = match message {
            Message::Click { x, y } => Message::Click { x, y },
            Message::Timer => Message::Timer,
            Message::Paint => Message::Paint,
            _ => return Err(Error::Direction),
        };
        route.request = self.tick()?;
        route.pending = if command == Message::Paint {
            Pending::Paint
        } else {
            Pending::Task
        };
        route.frame(command).encode()
    }

    /// Consumes the route, even when a response is still in flight.
    pub fn release(&self, route: Route) -> Result<Packet<'static>, Error> {
        self.index(&route.peer)?;
        route.frame(Message::Release).encode()
    }

    /// Reject an unsolicited body before allocating for it. On
    /// refusal, retire the channel or drain exactly the refused body
    /// under a separate deadline before processing another header.
    pub fn admit(&self, source: &Peer, route: &Route, h: Header) -> Result<(), Error> {
        self.transition(source, route, h.document(), h.request(), h.kind)
            .map(|_| ())
    }

    fn transition(
        &self,
        source: &Peer,
        route: &Route,
        document: u64,
        request: u64,
        kind: u32,
    ) -> Result<Pending, Error> {
        self.index(source)?;
        if !source.same(&route.peer) || document != route.document || request != route.request {
            return Err(Error::Stale);
        }
        match (&route.pending, kind) {
            (Pending::Stopped | Pending::Idle, _) => Err(Error::Stale),
            (Pending::Task, 7) => Ok(Pending::Warned),
            (Pending::Task | Pending::Warned, 8) => Ok(Pending::Idle),
            (Pending::Paint, 9) => Ok(Pending::Idle),
            (_, 10) => Ok(Pending::Stopped),
            _ => Err(Error::Direction),
        }
    }

    /// `source` is the receiver identity saved at launch. Painted
    /// bodies still require validation against the window's request.
    pub fn accept<'a>(
        &self,
        source: &Peer,
        route: &mut Route,
        frame: Frame<'a>,
    ) -> Result<Message<'a>, Error> {
        let kind = match frame.message {
            Message::Slow => 7,
            Message::Done { .. } => 8,
            Message::Painted(bytes) if (16..=super::MAX_PAINT).contains(&bytes.len()) => 9,
            Message::Painted(_) => return Err(Error::Limit),
            Message::Failed => 10,
            _ => return Err(Error::Direction),
        };
        route.pending = self.transition(source, route, frame.document, frame.request, kind)?;
        Ok(frame.message)
    }
}
