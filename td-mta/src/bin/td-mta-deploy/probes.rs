//! Independent SMTP and HTTPS listener samples before and during the writer fence.
use crate::{common::write_durable, R};
use std::{
    io::{Cursor, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use td_alloc::{Alloc, Budget, BudgetShared, BudgetVec};
use td_crypto::{ClientConfig, ClockHandle, TlsProtocol, TlsSession, TrustStore};
use td_mta::{
    clock::{RuntimeClock, TlsClockSource},
    ports::{Clock, Deadline, FlushProgress, IoProgress, Transport},
    tls_io::{TlsIo, TLS_WIRE_BYTES},
    transport::TcpTransport,
};

const PROBES: &[(&str, u16)] = &[("smtp", 25), ("jmap", 443)];
const SAMPLE_LIMIT: usize = 32768;
pub(super) const SAMPLE_ALLOCATIONS: usize = 1 + PROBES.len();
// The fixed sample ceilings and shared worker control fit in the job allowance.
pub(super) const SAMPLE_BYTES: usize =
    1024 + PROBES.len() * SAMPLE_LIMIT * size_of::<(f64, bool)>();
type Rows = [Option<BudgetVec<(f64, bool)>>; PROBES.len()];
struct Records {
    stop: AtomicBool,
    data: Mutex<Rows>,
}
pub(super) struct Samples<'a>(MutexGuard<'a, Rows>);
impl Samples<'_> {
    pub(super) fn iter(&self) -> impl Iterator<Item = (&'static str, &[(f64, bool)])> {
        PROBES
            .iter()
            .zip(self.0.iter())
            .filter_map(|(&(name, _), values)| Some((name, values.as_ref()?.as_slice())))
    }
    fn write_json(&self, output: &mut impl Write) -> R<()> {
        let mut bytes = [0; 8192];
        let mut buffer = Cursor::new(bytes.as_mut_slice());
        buffer.write_all(b"{")?;
        for (stream, (name, samples)) in self.iter().enumerate() {
            if stream != 0 {
                buffer.write_all(b",")?;
            }
            write!(buffer, "\"{name}\":[")?;
            for (position, &(stamp, ok)) in samples.iter().enumerate() {
                // The remaining space fits a signed decimal f64 and row delimiters.
                if buffer.position() >= 7600 {
                    output.write_all(
                        buffer
                            .get_ref()
                            .get(..usize::try_from(buffer.position())?)
                            .ok_or("probe output length")?,
                    )?;
                    buffer.set_position(0);
                }
                if position != 0 {
                    buffer.write_all(b",")?;
                }
                if stamp.is_finite() {
                    let suffix = if stamp.fract() == 0.0 { ".0" } else { "" };
                    write!(buffer, "[{stamp}{suffix},{ok}]")?;
                } else {
                    write!(buffer, "[null,{ok}]")?;
                }
            }
            buffer.write_all(b"]")?;
        }
        buffer.write_all(b"}\n")?;
        output.write_all(
            buffer
                .get_ref()
                .get(..usize::try_from(buffer.position())?)
                .ok_or("probe output length")?,
        )?;
        Ok(())
    }
}
pub struct Probes<'a> {
    admission: &'a Alloc,
    name: String,
    records: BudgetShared<Records>,
    threads: [Option<JoinHandle<()>>; PROBES.len()],
    spare: Rows,
}
fn require(condition: bool, message: &'static str) -> R<()> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}
pub fn now() -> R<f64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64())
}

fn pause(end: Instant) -> R<()> {
    require(Instant::now() < end, "listener probe timeout")?;
    thread::sleep(Duration::from_millis(1));
    Ok(())
}
fn write(transport: &mut impl Transport, mut data: &[u8], end: Instant) -> R<()> {
    while !data.is_empty() {
        require(Instant::now() < end, "listener probe timeout")?;
        match transport.write(data)? {
            IoProgress::Bytes(n) if n != 0 => data = data.get(n..).ok_or("short probe write")?,
            IoProgress::Pending => pause(end)?,
            _ => return Err("closed probe stream".into()),
        }
    }
    while transport.flush()? == FlushProgress::Pending {
        pause(end)?;
    }
    Ok(())
}
fn line(transport: &mut impl Transport, end: Instant, buf: &mut [u8; 1024]) -> R<usize> {
    for (i, slot) in buf.iter_mut().enumerate() {
        require(Instant::now() < end, "listener probe timeout")?;
        loop {
            match transport.read(std::slice::from_mut(slot))? {
                IoProgress::Bytes(1) => break,
                IoProgress::Pending => pause(end)?,
                _ => return Err("short listener response".into()),
            }
        }
        if *slot == b'\n' {
            return Ok(i + 1);
        }
    }
    Err("listener line too long".into())
}
fn smtp(transport: &mut impl Transport, code: &[u8; 3], end: Instant) -> R<bool> {
    let mut starttls = false;
    for _ in 0..64 {
        let mut buf = [0; 1024];
        let n = line(transport, end, &mut buf)?;
        let msg = buf.get(..n).ok_or("SMTP length")?;
        require(
            msg.get(..3) == Some(code) && msg.ends_with(b"\r\n"),
            "unexpected SMTP response",
        )?;
        starttls |= msg
            .get(4..)
            .is_some_and(|v| v.eq_ignore_ascii_case(b"STARTTLS\r\n"));
        match msg.get(3) {
            Some(b' ') => return Ok(starttls),
            Some(b'-') => (),
            _ => return Err("SMTP framing".into()),
        }
    }
    Err("too many SMTP lines".into())
}
struct Listener {
    protocol: TlsProtocol,
    address: SocketAddr,
    clock: Arc<dyn Clock>,
    config: Arc<ClientConfig>,
    name: String,
    request: String,
}
impl Listener {
    fn production(admission: &Alloc, name: &str, public: &str) -> R<Self> {
        let &(_, port) = PROBES
            .iter()
            .find(|(n, _)| *n == name)
            .ok_or("unknown listener probe")?;
        let protocol = if name == "smtp" {
            TlsProtocol::Smtp
        } else {
            TlsProtocol::Http1
        };
        Self::new(
            admission,
            protocol,
            (Ipv4Addr::LOCALHOST, port).into(),
            &TrustStore::public_roots()?,
            Arc::new(RuntimeClock::new()),
            public,
        )
    }

    fn new(
        admission: &Alloc,
        protocol: TlsProtocol,
        address: SocketAddr,
        trust: &TrustStore,
        clock: Arc<dyn Clock>,
        name: &str,
    ) -> R<Self> {
        let config = ClientConfig::new(
            trust,
            Arc::new(ClockHandle::new(TlsClockSource::new(Arc::clone(&clock)))),
            protocol,
        )?;
        Ok(Self {
            protocol,
            address,
            clock,
            config: Arc::new(config),
            name: td_alloc::string_in(admission, name)?,
            request: td_alloc::format_in(
                admission,
                format_args!(
                    "GET /.well-known/jmap HTTP/1.1\r\nHost: {name}\r\nConnection: close\r\n\r\n"
                ),
            )?,
        })
    }

    fn probe(&self, timeout: Duration) -> R<()> {
        let end = Instant::now() + timeout;
        let deadline = Deadline::after(self.clock.monotonic()?, timeout.as_millis().try_into()?)?;
        let mut tcp =
            TcpTransport::from_stream(TcpStream::connect_timeout(&self.address, timeout)?)?;
        if self.protocol == TlsProtocol::Smtp {
            smtp(&mut tcp, b"220", end)?;
            write(&mut tcp, b"EHLO probe.invalid\r\n", end)?;
            require(smtp(&mut tcp, b"250", end)?, "SMTP STARTTLS unavailable")?;
            write(&mut tcp, b"STARTTLS\r\n", end)?;
            smtp(&mut tcp, b"220", end)?;
        }
        let session = TlsSession::client(Arc::clone(&self.config), &self.name)?;
        let (mut input, mut output) = ([0u8; TLS_WIRE_BYTES], [0u8; TLS_WIRE_BYTES]);
        let mut tls = TlsIo::new(
            tcp,
            session,
            Arc::clone(&self.clock),
            deadline,
            deadline,
            &mut input,
            &mut output,
        )
        .map_err(|_| "TLS probe setup")?;
        while tls.handshake()?.is_none() {
            pause(end)?;
        }
        if self.protocol == TlsProtocol::Smtp {
            write(&mut tls, b"EHLO probe.invalid\r\n", end)?;
            smtp(&mut tls, b"250", end)?;
            write(&mut tls, b"QUIT\r\n", end)?;
            smtp(&mut tls, b"221", end)?;
        } else {
            write(&mut tls, self.request.as_bytes(), end)?;
            let mut buf = [0; 1024];
            let n = line(&mut tls, end, &mut buf)?;
            let header = std::str::from_utf8(buf.get(..n).ok_or("HTTP length")?)?;
            let mut fields = header.split_ascii_whitespace();
            require(
                header.ends_with("\r\n")
                    && matches!(fields.next(), Some("HTTP/1.0" | "HTTP/1.1"))
                    && fields.next() == Some("401"),
                "JMAP authentication challenge",
            )?;
        }
        Ok(())
    }
}

impl<'a> Probes<'a> {
    pub fn new(admission: &'a Alloc, budget: &Budget, name: &str) -> R<Self> {
        let records = BudgetShared::new(
            budget,
            Records {
                stop: AtomicBool::new(false),
                data: Mutex::new([const { None }; PROBES.len()]),
            },
        )?;
        Ok(Self {
            admission,
            name: td_alloc::string_in(admission, name)?,
            records,
            threads: [const { None }; PROBES.len()],
            spare: [const { None }; PROBES.len()],
        })
    }
    pub fn probe(&self, name: &str) -> R<()> {
        Listener::production(self.admission, name, &self.name)?.probe(Duration::from_secs(1))
    }
    pub fn start(&mut self, require_ready: bool) -> R<()> {
        self.start_with(require_ready, |admission, name, public| {
            let listener = Listener::production(admission, name, public)?;
            Ok(move |timeout| listener.probe(timeout))
        })
    }
    fn start_with<P: Fn(Duration) -> R<()> + Send + 'static>(
        &mut self,
        require_ready: bool,
        mut prepare: impl FnMut(&Alloc, &str, &str) -> R<P>,
    ) -> R<()> {
        require(
            self.samples()?.iter().next().is_none(),
            "listener probes already started",
        )?;
        let mut listeners = [const { None }; PROBES.len()];
        for (listener, &(name, _)) in listeners.iter_mut().zip(PROBES) {
            let prepared = prepare(self.admission, name, &self.name)?;
            if require_ready {
                prepared(Duration::from_secs(1))?;
            }
            *listener = Some((prepared, self.records.try_clone()?));
        }
        let budget = self.records.budget();
        let missing = self.spare.iter().filter(|row| row.is_none()).count();
        drop(budget.charge(missing * SAMPLE_LIMIT * size_of::<(f64, bool)>())?);
        // Keep any backing already obtained if another owner claims bytes
        // between the group check and an individual reservation.
        for row in &mut self.spare {
            if row.is_none() {
                *row = Some(td_alloc::BudgetVec::with_capacity(budget, SAMPLE_LIMIT)?);
            }
        }
        std::mem::swap(
            &mut *self.records.data.lock().map_err(|_| "probe records")?,
            &mut self.spare,
        );
        self.records.stop.store(false, Ordering::Release);
        for (index, (slot, prepared)) in self.threads.iter_mut().zip(listeners).enumerate() {
            let (listener, records) = prepared.ok_or("missing listener")?;
            let worker = thread::Builder::new().spawn(move || {
                while !records.stop.load(Ordering::Acquire) {
                    let start = Instant::now();
                    let ok = listener(Duration::from_secs(1)).is_ok();
                    let Ok(mut rows) = records.data.lock() else {
                        break;
                    };
                    let Some(samples) = rows.get_mut(index).and_then(Option::as_mut) else {
                        break;
                    };
                    let Ok(stamp) = now() else { break };
                    if samples.len() == SAMPLE_LIMIT
                        || samples.push_within_capacity((stamp, ok)).is_err()
                    {
                        break;
                    }
                    drop(rows);
                    thread::park_timeout(
                        Duration::from_millis(500).saturating_sub(start.elapsed()),
                    );
                }
            });
            match worker {
                Ok(handle) => *slot = Some(handle),
                Err(error) => {
                    self.stop();
                    std::mem::swap(
                        &mut *self.records.data.lock().map_err(|_| "probe records")?,
                        &mut self.spare,
                    );
                    for row in self.spare.iter_mut().flatten() {
                        row.clear();
                    }
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }
    pub(super) fn samples(&self) -> R<Samples<'_>> {
        Ok(Samples(
            self.records.data.lock().map_err(|_| "probe records")?,
        ))
    }
    fn stop(&mut self) {
        self.records.stop.store(true, Ordering::Release);
        for handle in self.threads.iter_mut().filter_map(Option::take) {
            handle.thread().unpark();
            let _ = JoinHandle::join(handle);
        }
    }
    pub fn finish(&mut self, admission: &Alloc, path: &Path) -> R<()> {
        self.stop();
        write_durable(admission, path, |file| self.samples()?.write_json(file))
    }
}
impl Drop for Probes<'_> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[path = "tests/probes.rs"]
mod tests;
