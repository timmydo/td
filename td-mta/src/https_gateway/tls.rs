use super::{now, proxy, Control, Error};
use crate::{
    clock::{RuntimeClock, TlsClockSource},
    ports::{Clock, Deadline, FlushProgress, IoProgress, Transport},
    readiness_sys::{self, Connected, Interest},
    tls_io::{TlsIo, TLS_WIRE_BYTES},
    transport::TcpTransport,
};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use td_crypto::{
    ClockHandle, IdentitySelection, ServerConfig, ServerIdentity, TlsProtocol, TlsSession,
};

struct Active {
    config: Arc<ServerConfig>,
    validity: (u64, u64),
}

pub(super) struct Keys {
    clock: Arc<dyn Clock>,
    source: Arc<ClockHandle>,
    active: RwLock<Option<Active>>,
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
        }
    }
    pub(super) fn install(
        &self,
        name: &str,
        (chain, key): (&[u8], &[u8]),
        time: i64,
    ) -> Result<bool, Error> {
        use td_crypto::{TlsError, VerificationFailure};
        let id = match ServerIdentity::from_pem(chain, key, &[name], Some((time / 1000) as u64)) {
            Ok(id) => id,
            Err(TlsError::Verification(
                VerificationFailure::NotYetValid | VerificationFailure::Expired,
            )) => return Ok(false),
            Err(_) => return Err(Error::Crypto),
        };
        id.check_exact_dns_names().map_err(|_| Error::Crypto)?;
        let validity = id.validity();
        let config = match ServerConfig::new(
            &[Arc::new(id)],
            TlsProtocol::Http1,
            IdentitySelection::RequiredName,
            None,
            Arc::clone(&self.source),
        ) {
            Ok(config) => config,
            Err(TlsError::Verification(
                VerificationFailure::NotYetValid | VerificationFailure::Expired,
            )) => return Ok(false),
            Err(_) => return Err(Error::Crypto),
        };
        let next = Active {
            config: Arc::new(config),
            validity,
        };
        *self.active.write().map_err(|_| Error::Conflict)? = Some(next);
        Ok(true)
    }
    pub(super) fn serve(
        &self,
        client: TcpStream,
        name: &str,
        socket: super::Application<'_>,
        control: &Control,
    ) -> io::Result<()> {
        let port = client.local_addr()?.port();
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
            TcpTransport::from_stream(client).map_err(transport)?,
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
        wire.drive(end, |tls| tls.handshake())?;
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
type Session<'a> = TlsIo<TcpTransport, &'a mut [u8; TLS_WIRE_BYTES]>;
struct Wire<'a> {
    tls: Session<'a>,
    control: &'a Control,
    read_by: Instant,
}
impl<'a> Wire<'a> {
    fn drive<T>(
        &mut self,
        deadline: Instant,
        mut step: impl FnMut(&mut Session<'a>) -> Result<Option<T>, crate::ports::Error>,
    ) -> io::Result<T> {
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
                Connected::Tcp(socket),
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
impl Read for Wire<'_> {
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
impl Write for Wire<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.drive(until(), |tls| match tls.write(data)? {
            IoProgress::Bytes(n) => Ok(Some(n)),
            IoProgress::Closed => Err(crate::ports::Error::Tls),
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
