//! Exclusive socket-free TLS progress with consumed failure state.
use crate::{
    tls_error::certificate_error, BlockedOn, ClientConfig, ClockHandle, Digest, HandshakeInfo,
    PeerEvidence, ServerConfig, ServerIdentity, Sha256, TlsError, TlsPhase, TlsProgress,
    TlsProtocol, TlsStatus, TlsVersion, VerificationFailure,
};
use std::{
    cell::Cell,
    ops::Range,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
};
use td_tls::{
    self as engine, Alpn, Asked, ClientHandshake, Connection, Entropy, Established, Failure,
    Progress, Received, ServerHandshake, Service, Trust, Version, MAX_CHAIN, MAX_CONTENT,
    MAX_FLIGHT,
};
use td_x509::ServerName;

/// The outer types of records that are told apart before td-tls has them.
const ALERT: u8 = 21;

/// A single exclusive connection. On an error, discard any caller output and
/// all previously obtained handshake evidence; status/abort/drop remain usable.
pub struct TlsSession {
    live: Option<Live>,
    status: TlsStatus,
}

enum Role {
    Client(Arc<ClientConfig>),
    Server(Arc<ServerConfig>),
}

impl Role {
    fn clock(&self) -> &ClockHandle {
        match self {
            Self::Client(config) => &config.clock,
            Self::Server(config) => &config.clock,
        }
    }
}

#[allow(clippy::large_enum_variant)] // One is made per session, and moved little.
enum State {
    Client(ClientHandshake<Vec<u8>>),
    Server(ServerHandshake<Vec<u8>>),
    Open(Connection),
}

struct Live {
    /// Taken for each step, which fails for good if it does not put one back.
    state: Option<State>,
    role: Role,
    /// The server identity this session proves itself with, once it is chosen.
    selected: Option<usize>,
    /// The last record, opened where it lies, and what of it is unread.
    input: Vec<u8>,
    plaintext: Range<usize>,
    /// Records to send, and how much of them the caller has.
    output: Vec<u8>,
    drained: usize,
    status: TlsStatus,
}

impl TlsSession {
    pub fn client(config: Arc<ClientConfig>, name: &str) -> Result<Self, TlsError> {
        super::identity::validate_name(name)?;
        Self::start(|| Live::client(config, name))
    }

    pub fn server(config: Arc<ServerConfig>) -> Result<Self, TlsError> {
        Self::start(|| Live::server(config))
    }

    fn start(make: impl FnOnce() -> Result<Live, TlsError>) -> Result<Self, TlsError> {
        // All that is changed is made in here, and dropped by an unwind.
        let live = catch_unwind(AssertUnwindSafe(make)).map_err(|_| TlsError::Crypto)??;
        Ok(Self {
            status: live.status,
            live: Some(live),
        })
    }

    pub fn status(&self) -> TlsStatus {
        self.status
    }

    pub fn receive_record(
        &mut self,
        wire: &[u8],
        socket_unwritten: bool,
    ) -> Result<TlsProgress, TlsError> {
        self.run(|live, now| live.receive(wire, socket_unwritten, now))
    }

    pub fn drain_ciphertext(&mut self, output: &mut [u8]) -> Result<usize, TlsError> {
        self.run(|live, _| {
            let pending = live.output.get(live.drained..).ok_or(TlsError::Crypto)?;
            let count = copy(pending, output);
            live.drained += count;
            if live.drained == live.output.len() {
                live.drained = 0;
                live.output.clear();
                live.shrink();
            }
            Ok(count)
        })
    }

    pub fn read_plaintext(&mut self, output: &mut [u8]) -> Result<TlsProgress, TlsError> {
        self.run(|live, _| {
            if live.status.handshake.is_none() {
                return Ok(live.handshake_blocked());
            }
            if live.status.read_closed && live.plaintext.is_empty() {
                return Ok(TlsProgress::Eof);
            }
            if output.is_empty() {
                return Ok(TlsProgress::Bytes(0));
            }
            if live.plaintext.is_empty() {
                return Ok(TlsProgress::Blocked(BlockedOn::PeerInput));
            }
            let pending = live.input.get(live.plaintext.clone());
            let count = copy(pending.ok_or(TlsError::Crypto)?, output);
            live.plaintext.start += count;
            Ok(TlsProgress::Bytes(count))
        })
    }

    pub fn queue_plaintext(&mut self, input: &[u8]) -> Result<TlsProgress, TlsError> {
        self.run(|live, _| {
            if live.status.write_closed {
                return Err(TlsError::Invalid);
            }
            if live.status.handshake.is_none() {
                return Ok(live.handshake_blocked());
            }
            if input.is_empty() {
                return Ok(TlsProgress::Bytes(0));
            }
            if live.status.ciphertext_pending != 0 {
                return Ok(TlsProgress::Blocked(BlockedOn::DrainCiphertext));
            }
            let chunk = input.get(..MAX_CONTENT).unwrap_or(input);
            live.queue(chunk, Connection::is_worn)?;
            Ok(TlsProgress::Bytes(chunk.len()))
        })
    }

    /// Closing before Finished is terminal Invalid; use abort to cancel a handshake.
    pub fn close(&mut self) -> Result<(), TlsError> {
        self.run(|live, _| {
            if live.status.write_closed {
                return Ok(());
            }
            if live.status.handshake.is_none() {
                return Err(TlsError::Invalid);
            }
            live.close_write()
        })
    }

    pub fn transport_eof(&mut self) -> Result<(), TlsError> {
        self.run(|live, _| {
            if live.status.read_closed {
                Ok(())
            } else {
                Err(TlsError::Protocol)
            }
        })
    }

    pub fn abort(&mut self) {
        if self.status.phase != TlsPhase::Failed {
            self.fail(TlsError::Invalid);
        }
    }

    fn fail(&mut self, error: TlsError) {
        self.live = None;
        self.status = TlsStatus {
            phase: TlsPhase::Failed,
            plaintext_pending: 0,
            ciphertext_pending: 0,
            wants_input: false,
            write_ready: false,
            read_closed: true,
            write_closed: true,
            handshake: None,
            error: Some(error),
        };
    }

    /// Run one operation at one time of the shared clock. The state is
    /// consumed: only a success puts it back.
    fn run<T>(
        &mut self,
        operation: impl FnOnce(&mut Live, u64) -> Result<T, TlsError>,
    ) -> Result<T, TlsError> {
        if let Some(error) = self.status.error {
            return Err(error);
        }
        let Some(mut live) = self.live.take() else {
            self.fail(TlsError::Crypto);
            return Err(TlsError::Crypto);
        };
        // On unwind the consumed connection is dropped, never restored. Slices
        // borrowed by the operation carry no invariant and are discarded on error.
        let result = catch_unwind(AssertUnwindSafe(move || {
            let now = live.role.clock().now()?;
            live.check_material(now)?;
            let result = operation(&mut live, now)?;
            // One that another session's callback retired meanwhile.
            live.role.clock().health()?;
            live.publish();
            Ok((live, result))
        }))
        .map_err(|_| TlsError::Crypto)
        .and_then(|result| result);
        match result {
            Ok((live, value)) => {
                self.status = live.status;
                self.live = Some(live);
                Ok(value)
            }
            Err(error) => {
                self.fail(error);
                Err(error)
            }
        }
    }
}

impl std::fmt::Debug for TlsSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsSession")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Live {
    fn new(state: State, role: Role) -> Self {
        Self {
            state: Some(state),
            role,
            selected: None,
            input: Vec::new(),
            plaintext: 0..0,
            output: Vec::new(),
            drained: 0,
            status: TlsStatus {
                phase: TlsPhase::Handshaking,
                plaintext_pending: 0,
                ciphertext_pending: 0,
                wants_input: false,
                write_ready: false,
                read_closed: false,
                write_closed: false,
                handshake: None,
                error: None,
            },
        }
    }

    fn client(config: Arc<ClientConfig>, name: &str) -> Result<Self, TlsError> {
        config.clock.now()?;
        let name = ServerName::parse(name).map_err(|_| TlsError::Invalid)?;
        let mut output = zeroed(MAX_FLIGHT)?;
        let (handshake, written) = ClientHandshake::start(
            &name,
            Version::Tls12,
            alpn(config.protocol),
            Entropy::system().map_err(engine_error)?,
            zeroed(engine::room_to_read(MAX_CHAIN, Version::Tls12))?,
            &mut output,
        )
        .map_err(engine_error)?;
        output.truncate(written);
        let mut live = Self::new(State::Client(handshake), Role::Client(config));
        live.output = output;
        live.publish();
        Ok(live)
    }

    fn server(config: Arc<ServerConfig>) -> Result<Self, TlsError> {
        let now = config.clock.now()?;
        if let [only] = config.identities.as_slice() {
            only.check_validity(Some(now))?;
        }
        let entropy = Entropy::system().map_err(engine_error)?;
        let handshake = ServerHandshake::new(entropy, zeroed(config.storage())?);
        let mut live = Self::new(State::Server(handshake), Role::Server(config));
        live.publish();
        Ok(live)
    }

    /// Until the handshake is done, the certificate chosen for it is still good.
    fn check_material(&self, now: u64) -> Result<(), TlsError> {
        let (Role::Server(config), Some(index), None) =
            (&self.role, self.selected, self.status.handshake)
        else {
            return Ok(());
        };
        let identity = config.identities.get(index).ok_or(TlsError::Crypto)?;
        identity.check_validity(Some(now))
    }

    fn receive(
        &mut self,
        wire: &[u8],
        socket_unwritten: bool,
        now: u64,
    ) -> Result<TlsProgress, TlsError> {
        if engine::frame(wire).map_err(engine_error)? != Some(wire.len()) {
            return Err(TlsError::Protocol);
        }
        let consumed = TlsProgress::Bytes(wire.len());
        let is_alert = wire.first() == Some(&ALERT);
        let handshake = self.status.handshake;
        if handshake.is_none() && is_alert {
            return Err(TlsError::Protocol);
        }
        if self.status.read_closed {
            return Ok(consumed);
        }
        if !self.plaintext.is_empty() {
            return Ok(TlsProgress::Blocked(BlockedOn::DrainPlaintext));
        }
        if self.status.ciphertext_pending != 0 || socket_unwritten {
            match handshake {
                None => return Ok(TlsProgress::Blocked(BlockedOn::DrainCiphertext)),
                // TLS 1.2 answers a close at once, and cannot after records
                // that are sealed and may not be left out.
                Some(info) if info.version == TlsVersion::V12 && is_alert => {
                    return Err(TlsError::Protocol);
                }
                Some(_) => {}
            }
        }
        self.input.clear();
        self.plaintext = 0..0;
        append(&mut self.input, wire)?;
        match self.state.take().ok_or(TlsError::Crypto)? {
            State::Client(handshake) => self.client_step(handshake, now)?,
            State::Server(handshake) => self.server_step(handshake, now)?,
            State::Open(connection) => self.open_step(connection, Connection::is_worn)?,
        }
        Ok(consumed)
    }

    fn client_step(
        &mut self,
        handshake: ClientHandshake<Vec<u8>>,
        now: u64,
    ) -> Result<(), TlsError> {
        let Role::Client(config) = &self.role else {
            return Err(TlsError::Crypto);
        };
        resize(&mut self.output, MAX_FLIGHT)?;
        let trust = Trust {
            anchors: config.roots.anchors(),
            now,
        };
        let progress = handshake
            .receive(&mut self.input, &trust, &mut self.output)
            .map_err(failure)?;
        self.progress(progress, State::Client)
    }

    fn server_step(
        &mut self,
        handshake: ServerHandshake<Vec<u8>>,
        now: u64,
    ) -> Result<(), TlsError> {
        let Role::Server(config) = &self.role else {
            return Err(TlsError::Crypto);
        };
        resize(&mut self.output, config.flight())?;
        // What the lookup found, and why it refused.
        let (selected, refused) = (Cell::new(self.selected), Cell::new(None));
        let choose = |asked: Asked<'_>| -> Result<(usize, &ServerIdentity), TlsError> {
            let index = config.select(match asked {
                Asked::Nobody => None,
                Asked::Name(name) => Some(name),
                Asked::Address(_) => return Err(TlsError::Protocol),
            })?;
            let identity = config.identities.get(index).ok_or(TlsError::Crypto)?;
            identity.check_validity(Some(now))?;
            Ok((index, identity))
        };
        let identity = |asked: Asked<'_>| match choose(asked) {
            Ok((index, identity)) => {
                selected.set(Some(index));
                Some(identity.lend())
            }
            Err(error) => {
                refused.set(Some(error));
                None
            }
        };
        let service = Service {
            identity: &identity,
            oldest: Version::Tls12,
            alpn: alpn(config.protocol),
            clients: config.clients.as_ref().map(|roots| Trust {
                anchors: roots.anchors(),
                now,
            }),
        };
        let progress = handshake
            .receive(&mut self.input, &service, &mut self.output)
            .map_err(|error| refused.take().unwrap_or(failure(error)))?;
        self.selected = selected.get();
        self.progress(progress, State::Server)
    }

    /// Keep what a step of either handshake led to.
    fn progress<H>(
        &mut self,
        progress: Progress<H, Vec<u8>>,
        more: impl FnOnce(H) -> State,
    ) -> Result<(), TlsError> {
        let (state, written) = match progress {
            Progress::More(handshake, written) => (more(handshake), written),
            Progress::Done(established, written) => {
                self.status.handshake = Some(self.evidence(&established)?);
                (State::Open(established.connection), written)
            }
        };
        self.output.truncate(written);
        self.shrink();
        self.state = Some(state);
        Ok(())
    }

    /// Give back what a handshake needed for its output and a record does not.
    fn shrink(&mut self) {
        if self.status.handshake.is_some() {
            self.output.shrink_to(MAX_CONTENT + Connection::ROOM);
        }
    }

    fn evidence(&self, established: &Established<Vec<u8>>) -> Result<HandshakeInfo, TlsError> {
        let peer = match &self.role {
            Role::Client(_) => PeerEvidence::VerifiedServerName,
            Role::Server(config) if config.clients.is_none() => PeerEvidence::Unauthenticated,
            Role::Server(_) => {
                let certificates = established.peer.certificates().map_err(engine_error)?;
                let leaf = certificates.and_then(|mut chain| chain.next());
                let mut hash = Sha256::try_new().map_err(|_| TlsError::Crypto)?;
                hash.update(leaf.ok_or(TlsError::Crypto)?)
                    .map_err(|_| TlsError::Crypto)?;
                PeerEvidence::VerifiedClientLeaf(hash.finish().map_err(|_| TlsError::Crypto)?)
            }
        };
        let version = match established.connection.version() {
            Version::Tls12 => TlsVersion::V12,
            Version::Tls13 => TlsVersion::V13,
        };
        Ok(HandshakeInfo { version, peer })
    }

    fn open_step(
        &mut self,
        mut connection: Connection,
        worn: fn(&Connection) -> bool,
    ) -> Result<(), TlsError> {
        let start = self.input.as_ptr() as usize;
        let mut answer = [0; Connection::ROOM];
        let received = connection.receive(&mut self.input, &mut answer);
        let (mut closed, mut answered) = (false, false);
        match received.map_err(failure)? {
            Received::Data(data) => {
                let at = (data.as_ptr() as usize)
                    .checked_sub(start)
                    .ok_or(TlsError::Crypto)?;
                self.plaintext = at..at + data.len();
            }
            Received::Nothing => {}
            Received::Answer(length) => {
                let answer = answer.get(..length).ok_or(TlsError::Crypto)?;
                append(&mut self.output, answer)?;
                answered = true;
            }
            Received::Closed => closed = true,
        }
        let answers = closed && connection.version() == Version::Tls12;
        self.state = Some(State::Open(connection));
        self.status.read_closed |= closed;
        if answers && !self.status.write_closed {
            self.close_write()?;
        }
        if answered {
            self.close_worn(worn)?;
        }
        Ok(())
    }

    fn close_write(&mut self) -> Result<(), TlsError> {
        self.status.write_closed = true;
        self.seal(2, |connection, out| connection.close(out))
    }

    fn queue(&mut self, data: &[u8], worn: fn(&Connection) -> bool) -> Result<(), TlsError> {
        self.seal(data.len(), |connection, out| connection.send(data, out))?;
        self.close_worn(worn)
    }

    /// A key `worn` by what was sealed has one record left, which is the
    /// close's: the peer is told, and the next write fails as any after a close.
    fn close_worn(&mut self, worn: fn(&Connection) -> bool) -> Result<(), TlsError> {
        match &self.state {
            Some(State::Open(connection)) if worn(connection) => self.close_write(),
            _ => Ok(()),
        }
    }

    /// Append what `make` seals of so many bytes.
    fn seal(
        &mut self,
        length: usize,
        make: impl FnOnce(&mut Connection, &mut [u8]) -> Result<usize, engine::Error>,
    ) -> Result<(), TlsError> {
        let Some(State::Open(connection)) = &mut self.state else {
            return Err(TlsError::Crypto);
        };
        let at = self.output.len();
        resize(&mut self.output, at + length + Connection::ROOM)?;
        let out = self.output.get_mut(at..).ok_or(TlsError::Crypto)?;
        let written = make(connection, out).map_err(engine_error)?;
        self.output.truncate(at + written);
        Ok(())
    }

    fn handshake_blocked(&self) -> TlsProgress {
        TlsProgress::Blocked(if self.status.ciphertext_pending != 0 {
            BlockedOn::DrainCiphertext
        } else {
            BlockedOn::PeerInput
        })
    }

    /// Say in `status` what the buffers and the two halves now are.
    fn publish(&mut self) {
        let status = &mut self.status;
        status.plaintext_pending = self.plaintext.len();
        status.ciphertext_pending = self.output.len() - self.drained;
        let (open, flushed) = (status.handshake.is_some(), status.ciphertext_pending == 0);
        status.wants_input =
            !status.read_closed && status.plaintext_pending == 0 && (open || flushed);
        status.write_ready = !status.write_closed && open && flushed;
        status.phase = match (status.read_closed, status.write_closed) {
            (true, true) if flushed => TlsPhase::Closed,
            (true, _) | (_, true) => TlsPhase::Closing,
            _ if open => TlsPhase::Open,
            _ => TlsPhase::Handshaking,
        };
    }
}

fn alpn(protocol: TlsProtocol) -> Alpn {
    match protocol {
        TlsProtocol::Http1 => Alpn::Http1,
        TlsProtocol::Smtp => Alpn::None,
    }
}

/// As much of `from` as `to` takes.
fn copy(from: &[u8], to: &mut [u8]) -> usize {
    let count = from.len().min(to.len());
    for (slot, byte) in to.iter_mut().zip(from) {
        *slot = *byte;
    }
    count
}

fn append(to: &mut Vec<u8>, bytes: &[u8]) -> Result<(), TlsError> {
    to.try_reserve_exact(bytes.len())
        .map_err(|_| TlsError::Capacity)?;
    to.extend_from_slice(bytes);
    Ok(())
}

fn zeroed(length: usize) -> Result<Vec<u8>, TlsError> {
    let mut bytes = Vec::new();
    resize(&mut bytes, length)?;
    Ok(bytes)
}

fn resize(bytes: &mut Vec<u8>, length: usize) -> Result<(), TlsError> {
    bytes
        .try_reserve_exact(length.saturating_sub(bytes.len()))
        .map_err(|_| TlsError::Capacity)?;
    bytes.resize(length, 0);
    Ok(())
}

/// The peer is told nothing: a failed session sends no record, so its alert is
/// left where td-tls wrote it.
fn failure(failure: Failure) -> TlsError {
    engine_error(failure.error)
}

fn engine_error(error: engine::Error) -> TlsError {
    use engine::Error as E;
    match error {
        E::Certificate(error) => certificate_error(error),
        E::Uncertified => TlsError::Verification(VerificationFailure::Missing),
        E::Signature => TlsError::Verification(VerificationFailure::Signature),
        E::Limit | E::Buffer => TlsError::Capacity,
        E::Random | E::Worn | E::Identity => TlsError::Crypto,
        E::Unbound => TlsError::Unbound,
        E::Renegotiation => TlsError::Renegotiation,
        E::Version => TlsError::Version,
        E::Negotiation => TlsError::Negotiation,
        _ => TlsError::Protocol,
    }
}

#[cfg(test)]
#[path = "tests/session.rs"]
mod tests;
