use super::{now, proxy, Control, Error};
use std::{
    io::{self, Read, Write},
    net::IpAddr,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};
use td_crypto::{
    ClockHandle, IdentitySelection, ServerConfig, ServerIdentity, TlsError, TlsProtocol,
    TlsSession, VerificationFailure,
};
use td_transport::{
    clock::{RuntimeClock, TlsClockSource},
    ports::{Clock, Deadline, FlushProgress, IoProgress, Transport},
    readiness_sys::{self, Interest},
    refusals::Refusals,
    tls_io::{TlsIo, TLS_WIRE_BYTES},
    transport::Socket,
};

struct Active {
    config: Arc<ServerConfig>,
    validity: (u64, u64),
}

pub(super) struct Keys {
    clock: Arc<dyn Clock>,
    source: Arc<ClockHandle>,
    active: RwLock<Option<Active>>,
    refusals: Mutex<Refusals>,
}
/// What became of a pair that was to be served.
pub(super) enum Installed {
    Yes,
    /// Its time has not come, or is over.
    NotNow,
    /// Nor will it be.
    Refused(TlsError),
}
fn transport(_: impl Sized) -> io::Error {
    io::ErrorKind::ConnectionAborted.into()
}
impl Keys {
    pub(super) fn new() -> Self {
        let clock: Arc<dyn Clock> = Arc::new(RuntimeClock::new());
        let source = Arc::new(ClockHandle::new(TlsClockSource::new(Arc::clone(&clock))));
        Self {
            clock,
            source,
            active: RwLock::new(None),
            refusals: Mutex::new(Refusals::default()),
        }
    }
    pub(super) fn install(
        &self,
        name: &str,
        (chain, key): (&[u8], &[u8]),
        time: i64,
    ) -> Result<Installed, Error> {
        let made = ServerIdentity::from_pem(chain, key, &[name], Some((time / 1000) as u64))
            .and_then(|id| {
                id.check_exact_dns_names()?;
                let validity = id.validity();
                let config = ServerConfig::new(
                    &[Arc::new(id)],
                    TlsProtocol::Http1,
                    IdentitySelection::RequiredName,
                    None,
                    Arc::clone(&self.source),
                )?;
                Ok(Active {
                    config: Arc::new(config),
                    validity,
                })
            });
        let next = match made {
            Ok(next) => next,
            Err(TlsError::Verification(
                VerificationFailure::NotYetValid | VerificationFailure::Expired,
            )) => return Ok(Installed::NotNow),
            Err(TlsError::Clock) => return Err(Error::Crypto),
            Err(error) => return Ok(Installed::Refused(error)),
        };
        *self.active.write().map_err(|_| Error::Conflict)? = Some(next);
        Ok(Installed::Yes)
    }

    /// Whether to name a peer that was refused; if so, how many were not since
    /// the last.
    pub(super) fn refused(&self, peer: IpAddr) -> Option<u64> {
        let now = self.clock.monotonic().ok()?;
        self.refusals.lock().ok()?.admit(peer, now)
    }
    pub(super) fn serve(
        &self,
        (client, peer): (impl Socket, IpAddr),
        port: u16,
        name: &str,
        socket: super::Application<'_>,
        control: &Control,
    ) -> io::Result<()> {
        let config = {
            let active = self.active.read().map_err(transport)?;
            let time = now().map_err(transport)? as u64 / 1000;
            let key = active
                .as_ref()
                .filter(|a| a.validity.0 <= time && time < a.validity.1)
                .ok_or_else(|| transport(()))?;
            Arc::clone(&key.config)
        };
        let start = self.clock.monotonic().map_err(transport)?;
        let limit = Deadline::after(start, 600_000).map_err(transport)?;
        let handshake = Deadline::after(start, 10_000).map_err(transport)?;
        let (mut input, mut output) = ([0; TLS_WIRE_BYTES], [0; TLS_WIRE_BYTES]);
        let tls = TlsIo::new(
            client,
            TlsSession::server(config).map_err(transport)?,
            Arc::clone(&self.clock),
            limit,
            handshake,
            &mut input,
            &mut output,
        )
        .map_err(transport)?;
        let end = Instant::now() + Duration::from_secs(10);
        let mut wire = Wire {
            tls,
            control,
            read_by: end,
        };
        if let Err(error) = wire.drive(end, |tls| tls.handshake()) {
            if let Some(reason) = wire.tls.refusal() {
                let peer = peer.to_canonical();
                match self.refused(peer) {
                    None => {}
                    Some(0) => eprintln!("td-https: no TLS with {peer}: {reason}"),
                    Some(more) => {
                        eprintln!("td-https: no TLS with {peer}: {reason} ({more} more not said)");
                    }
                }
            }
            return Err(error);
        }
        wire.read_by = until();
        let alloc = td_alloc::Alloc::UNLIMITED;
        proxy::relay(&mut wire, name, port, socket, &alloc)?;
        wire.flush()?;
        wire.drive(until(), |tls| {
            tls.close()
                .map(|p| (p == FlushProgress::Complete).then_some(()))
        })
    }
}

fn until() -> Instant {
    Instant::now() + Duration::from_secs(30)
}
type Session<'a, T> = TlsIo<T, &'a mut [u8; TLS_WIRE_BYTES]>;
struct Wire<'a, T: Socket> {
    tls: Session<'a, T>,
    control: &'a Control,
    read_by: Instant,
}
impl<'a, T: Socket> Wire<'a, T> {
    fn drive<R>(
        &mut self,
        deadline: Instant,
        mut step: impl FnMut(&mut Session<'a, T>) -> Result<Option<R>, td_transport::ports::Error>,
    ) -> io::Result<R> {
        while Instant::now() < deadline {
            if self.control.stopped() {
                return Err(transport(()));
            }
            let before = self.tls.begin_turn();
            if let Some(result) = step(&mut self.tls).map_err(transport)? {
                return Ok(result);
            }
            let turn = self.tls.wire_turn(before);
            if turn.moved {
                continue;
            }
            if !turn.read_blocked && !turn.write_blocked {
                return Err(transport(()));
            }
            let socket = self.tls.socket().map_err(transport)?;
            readiness_sys::wait(
                socket,
                Interest {
                    read: turn.read_blocked && !turn.write_blocked,
                    write: turn.write_blocked,
                },
                deadline.min(Instant::now() + Duration::from_millis(250)),
            )?;
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}
impl<T: Socket> Read for Wire<'_, T> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        self.drive(self.read_by, |tls| {
            Ok(match tls.read(out)? {
                IoProgress::Bytes(n) => Some(n),
                IoProgress::Closed => Some(0),
                IoProgress::Pending => None,
            })
        })
    }
}
impl<T: Socket> Write for Wire<'_, T> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.drive(until(), |tls| match tls.write(data)? {
            IoProgress::Bytes(n) => Ok(Some(n)),
            IoProgress::Closed => Err(td_transport::ports::Error::Tls),
            IoProgress::Pending => Ok(None),
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        self.drive(until(), |tls| {
            tls.flush()
                .map(|p| (p == FlushProgress::Complete).then_some(()))
        })
    }
}
