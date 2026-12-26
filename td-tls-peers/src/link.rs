//! td-tls over a stream: both handshakes, and the data after them.
use crate::process::PATIENCE;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{SystemTime, UNIX_EPOCH};
use td_primitives::ec::p256::SecretKey;
use td_tls::{
    frame, room_for, room_to_read, Alpn, Asked, ClientHandshake, Connection, Entropy, Error,
    Established, Failure, Identity, Progress, Protocol, Received, ServerHandshake, Service, Suite,
    Trust, Version, MAX_CHAIN, MAX_CONTENT, MAX_FLIGHT, MAX_HELLO,
};
use td_x509::{Anchor, Anchors, ServerName};

/// How a connection ended for td.
#[derive(Debug, PartialEq)]
pub enum End {
    Tls(Error),
    /// The stream ended with no word of it.
    Cut,
    /// Not a matter of TLS: the test itself went wrong.
    Broken(String),
}

fn broken(error: impl std::fmt::Display) -> End {
    End::Broken(error.to_string())
}

/// Changes a record on its way, and says so: only one is changed.
pub type Edit = fn(&mut [u8]) -> bool;

/// What td's client asks for.
#[derive(Clone, Copy)]
pub struct Ask<'a> {
    pub name: &'a str,
    pub oldest: Version,
    pub alpn: Alpn,
    /// The one root it trusts, in DER.
    pub root: &'a [u8],
    /// To what it receives.
    pub edit: Option<Edit>,
}

/// How td's server answers.
#[derive(Clone, Copy)]
pub struct Host<'a> {
    /// The name it answers to; none for any, or none asked for.
    pub name: Option<&'a str>,
    /// Certificates in DER, end to end.
    pub chain: &'a [u8],
    pub key: &'a SecretKey,
    pub oldest: Version,
    pub alpn: Alpn,
    /// The root of the clients it takes, which must then show a certificate.
    pub clients: Option<&'a [u8]>,
    /// To what it receives.
    pub edit: Option<Edit>,
}

/// The name every certificate here is for.
pub const NAME: &str = "host.example";

/// A connection that stands.
pub struct Td {
    records: Records,
    connection: Connection,
    pub suite: Suite,
    pub protocol: Option<Protocol>,
    /// Whether the client had to try again with another group.
    pub retried: bool,
    /// What the peer presented.
    pub certificates: Vec<Vec<u8>>,
    data: Vec<u8>,
}

struct Records {
    stream: UnixStream,
    wire: Vec<u8>,
    sent: Option<Edit>,
    received: Option<Edit>,
}

impl Records {
    fn new(stream: UnixStream, received: Option<Edit>) -> Result<Self, End> {
        stream.set_nonblocking(false).map_err(broken)?;
        stream.set_read_timeout(Some(PATIENCE)).map_err(broken)?;
        stream.set_write_timeout(Some(PATIENCE)).map_err(broken)?;
        Ok(Self {
            stream,
            wire: vec![],
            sent: None,
            received,
        })
    }

    /// The next whole record, or none if the stream ends before one.
    fn next(&mut self) -> Result<Vec<u8>, End> {
        loop {
            let length = frame(&self.wire).map_err(End::Tls)?;
            if let Some(length) = length.filter(|length| *length <= self.wire.len()) {
                let rest = self.wire.split_off(length);
                let mut record = std::mem::replace(&mut self.wire, rest);
                self.received = self.received.filter(|edit| !edit(&mut record));
                return Ok(record);
            }
            let mut part = [0; 4096];
            match self.stream.read(&mut part) {
                Ok(0) => return Err(End::Cut),
                Ok(length) => self
                    .wire
                    .extend_from_slice(part.get(..length).unwrap_or_default()),
                // One that was reset is one that was cut.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Err(End::Cut),
                Err(e) => return Err(broken(e)),
            }
        }
    }

    fn send(&mut self, bytes: Option<&mut [u8]>) -> Result<(), End> {
        let bytes = bytes.ok_or_else(|| broken("a length past the buffer"))?;
        if bytes.is_empty() {
            return Ok(());
        }
        self.sent = self.sent.filter(|edit| !edit(bytes));
        self.stream.write_all(bytes).map_err(broken)
    }

    /// Wait for the peer to go. One that still writes reads what was last sent
    /// to it only afterwards, so what it has to say is let by.
    fn leave(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Write);
        let mut part = [0; 4096];
        while let Ok(1..) = self.stream.read(&mut part) {}
    }

    /// Send a failure's alert, which the peer may no longer be there to hear.
    fn fail(&mut self, failure: Failure, out: &mut [u8]) -> End {
        let _ = self.send(out.get_mut(..failure.written));
        self.leave();
        End::Tls(failure.error)
    }

    /// `flights` were sent before the last of the handshake's.
    fn done(self, established: Established<Vec<u8>>, flights: usize) -> Result<Td, End> {
        let certificates = established
            .peer
            .certificates()
            .map_err(End::Tls)?
            .map(|list| list.map(<[u8]>::to_vec).collect());
        Ok(Td {
            records: self,
            connection: established.connection,
            suite: established.suite,
            protocol: established.protocol,
            retried: flights > 1,
            certificates: certificates.unwrap_or_default(),
            data: vec![],
        })
    }
}

fn now() -> Result<u64, End> {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    Ok(since.map_err(broken)?.as_secs())
}

fn anchor(root: &[u8]) -> Result<Anchor<'_>, End> {
    Anchor::from_certificate(root).map_err(|error| broken(format!("the root: {error}")))
}

pub fn connect(stream: UnixStream, ask: &Ask<'_>) -> Result<Td, End> {
    let mut records = Records::new(stream, ask.edit)?;
    let anchors = [anchor(ask.root)?];
    let trust = Trust {
        anchors: Anchors::Listed(&anchors),
        now: now()?,
    };
    let mut out = vec![0; MAX_FLIGHT];
    let (mut handshake, length) = ClientHandshake::start(
        &ServerName::parse(ask.name).map_err(broken)?,
        ask.oldest,
        ask.alpn,
        Entropy::system().map_err(End::Tls)?,
        vec![0; room_to_read(MAX_CHAIN, ask.oldest)],
        &mut out,
    )
    .map_err(End::Tls)?;
    records.send(out.get_mut(..length))?;
    let mut flights = 1;
    loop {
        let mut record = records.next()?;
        match handshake.receive(&mut record, &trust, &mut out) {
            Ok(Progress::More(more, length)) => {
                records.send(out.get_mut(..length))?;
                flights += usize::from(length > 0);
                handshake = more;
            }
            Ok(Progress::Done(established, length)) => {
                records.send(out.get_mut(..length))?;
                let tls13 = established.connection.version() == Version::Tls13;
                return records.done(established, if tls13 { flights } else { 1 });
            }
            Err(failure) => return Err(records.fail(failure, &mut out)),
        }
    }
}

pub fn serve(stream: UnixStream, host: &Host<'_>) -> Result<Td, End> {
    let mut records = Records::new(stream, host.edit)?;
    let anchors = match host.clients {
        Some(root) => vec![anchor(root)?],
        None => vec![],
    };
    let mine = Identity {
        chain: host.chain,
        key: host.key,
    };
    let service = Service {
        identity: &|asked| {
            let meant = |name| asked == Asked::Name(name);
            host.name.is_none_or(meant).then_some(mine)
        },
        oldest: host.oldest,
        alpn: host.alpn,
        clients: match host.clients {
            Some(_) => Some(Trust {
                anchors: Anchors::Listed(&anchors),
                now: now()?,
            }),
            None => None,
        },
    };
    let mut out = vec![0; room_for(host.chain.len())];
    let storage = vec![0; room_for(MAX_CHAIN).max(MAX_HELLO)];
    let mut handshake = ServerHandshake::new(Entropy::system().map_err(End::Tls)?, storage);
    let mut flights = 0;
    loop {
        let mut record = records.next()?;
        match handshake.receive(&mut record, &service, &mut out) {
            Ok(Progress::More(more, length)) => {
                records.send(out.get_mut(..length))?;
                flights += usize::from(length > 0);
                handshake = more;
            }
            Ok(Progress::Done(established, length)) => {
                records.send(out.get_mut(..length))?;
                return records.done(established, flights);
            }
            Err(failure) => return Err(records.fail(failure, &mut out)),
        }
    }
}

impl Td {
    pub fn version(&self) -> Version {
        self.connection.version()
    }

    pub fn send(&mut self, data: &[u8]) -> Result<(), End> {
        let mut out = vec![0; MAX_CONTENT + Connection::ROOM];
        for part in data.chunks(MAX_CONTENT) {
            let length = self.connection.send(part, &mut out).map_err(End::Tls)?;
            self.records.send(out.get_mut(..length))?;
        }
        Ok(())
    }

    /// One record's worth. False once the peer has closed.
    fn receive(&mut self) -> Result<bool, End> {
        let mut record = self.records.next()?;
        let mut alert = [0; 2 + Connection::ROOM];
        match self.connection.receive(&mut record, &mut alert) {
            Ok(Received::Data(data)) => self.data.extend_from_slice(data),
            Ok(Received::Answer(length)) => self.records.send(alert.get_mut(..length))?,
            Ok(Received::Nothing) => {}
            Ok(Received::Closed) => return Ok(false),
            Err(failure) => return Err(self.records.fail(failure, &mut alert)),
        }
        Ok(true)
    }

    /// The next data, or none once the peer has closed.
    pub fn next(&mut self) -> Result<Option<Vec<u8>>, End> {
        while self.data.is_empty() {
            if !self.receive()? {
                return Ok(None);
            }
        }
        Ok(Some(std::mem::take(&mut self.data)))
    }

    /// Wait for the peer to end the stream.
    pub fn leave(&mut self) {
        self.records.leave();
    }

    /// The next `length` bytes of data.
    pub fn read(&mut self, length: usize) -> Result<Vec<u8>, End> {
        while self.data.len() < length {
            if !self.receive()? {
                return Err(broken("closed before the data"));
            }
        }
        let rest = self.data.split_off(length);
        Ok(std::mem::replace(&mut self.data, rest))
    }

    /// Read to the end, which is `Ok` only for an orderly close.
    pub fn end(&mut self) -> Result<(), End> {
        while self.receive()? {}
        Ok(())
    }

    /// Say that there is no more; the peer may be gone already.
    pub fn close(&mut self) -> Result<(), End> {
        let mut out = [0; 2 + Connection::ROOM];
        let length = self.connection.close(&mut out).map_err(End::Tls)?;
        let _ = self.records.send(out.get_mut(..length));
        Ok(())
    }

    /// Change a record sent.
    pub fn edit(&mut self, edit: Edit) {
        self.records.sent = Some(edit);
    }

    /// Change a record received.
    pub fn edit_received(&mut self, edit: Edit) {
        self.records.received = Some(edit);
    }
}
