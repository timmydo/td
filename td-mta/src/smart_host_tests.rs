//! A smart host on loopback, whose answers a test decides.
use super::{
    relay_connect_tests::{command, sockets, Wire},
    *,
};
use crate::{
    clock::RuntimeClock,
    ports::{Deadline, Handshake, IoProgress, TlsTransport, Transport},
    transport::TcpTransport,
};
use std::sync::Mutex;

pub(crate) use super::relay_connect_tests::send;

/// What the smart host hears next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Heard<'a> {
    Mail(&'a str),
    Rcpt(&'a str),
    Data,
    /// It let the message begin, and reads on after this.
    Body,
    /// All of the message.
    Message(&'a str),
}

/// Its reply without the line end, or nothing to close the connection.
pub(crate) type Reply = Option<String>;
pub(crate) type Answer<'e> = dyn Fn(Heard<'_>) -> Reply + Sync + 'e;

/// What any polite smart host says.
pub(crate) fn polite(heard: Heard<'_>) -> Reply {
    Some(
        match heard {
            Heard::Data => "354 go on",
            _ => "250 fine",
        }
        .to_owned(),
    )
}

/// A message the smart host answered for with 250, and for whom.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Taken {
    pub from: String,
    pub to: Vec<String>,
    pub body: String,
}

pub(crate) struct SmartHost<'s, 'e> {
    scope: &'s std::thread::Scope<'s, 'e>,
    answer: &'e Answer<'e>,
    lease: GenerationLease<TlsPolicies>,
    pool: HandshakePool,
    pub clock: Arc<RuntimeClock>,
    /// It takes messages that are not ASCII.
    pub eight_bit: bool,
    pub taken: Arc<Mutex<Vec<Taken>>>,
}

impl<'s, 'e> SmartHost<'s, 'e> {
    pub(crate) fn new(scope: &'s std::thread::Scope<'s, 'e>, answer: &'e Answer<'e>) -> Self {
        Self {
            scope,
            answer,
            lease: Material::new().published(&super::source(false)),
            pool: HandshakePool::new(2).unwrap(),
            clock: Arc::new(RuntimeClock::new()),
            eight_bit: true,
            taken: Arc::default(),
        }
    }

    fn session(&self, id: TlsPolicyId) -> SessionReservation<Wire> {
        let (input, output) = buffers();
        TlsPolicies::reserve_session(self.lease.clone(), id, &self.pool, input, output)
            .unwrap()
            .construct()
            .unwrap()
    }

    /// Connect to it: the socket, and what the client needs for TLS on it.
    pub(crate) fn dial(&self) -> (TcpTransport, SessionReservation<Wire>) {
        let (client, server) = sockets();
        let held = self.session(TlsPolicies::listener(&self.lease, "smtp").unwrap());
        let (clock, taken, answer) = (self.clock.clone(), self.taken.clone(), self.answer);
        let offer = if self.eight_bit {
            "250-host\r\n250-8BITMIME\r\n250 AUTH PLAIN"
        } else {
            "250-host\r\n250 AUTH PLAIN"
        };
        self.scope
            .spawn(move || serve(server, held, clock, offer, answer, &taken));
        (
            client,
            self.session(TlsPolicies::relay(&self.lease).unwrap()),
        )
    }

    /// What it took so far.
    pub(crate) fn taken(&self) -> Vec<Taken> {
        self.taken.lock().unwrap().clone()
    }
}

fn path(line: &str) -> Option<&str> {
    Some(line.split_once('<')?.1.split_once('>')?.0)
}

fn serve(
    plain: TcpTransport,
    held: SessionReservation<Wire>,
    clock: Arc<RuntimeClock>,
    offer: &str,
    answer: &Answer<'_>,
    taken: &Mutex<Vec<Taken>>,
) {
    let end = Deadline::after(clock.sample().unwrap().monotonic, 600_000).unwrap();
    let mut tls = held.handoff(plain, &[], clock, end, end).ok().unwrap();
    loop {
        match tls.handshake(end) {
            Ok(Handshake::Complete(_)) => break,
            Ok(Handshake::Pending) => std::thread::yield_now(),
            Err(_) => return,
        }
    }
    send(&mut tls, b"220 ready\r\n");
    converse(&mut tls, offer, answer, taken);
}

/// Hear mail over `tls` until the client leaves or `answer` has none.
pub(crate) fn converse(
    tls: &mut impl Transport,
    offer: &str,
    answer: &Answer<'_>,
    taken: &Mutex<Vec<Taken>>,
) {
    let say = |tls: &mut _, reply: Reply| {
        let reply = reply?;
        send(tls, format!("{reply}\r\n").as_bytes());
        Some(reply)
    };
    let (mut from, mut to) = (String::new(), Vec::new());
    loop {
        let line = String::from_utf8(command(tls)).unwrap();
        let heard = match line.split([' ', ':', '\r']).next().unwrap() {
            "" => return,
            "EHLO" => {
                say(tls, Some(offer.into()));
                continue;
            }
            "AUTH" => {
                say(tls, Some("235 welcome".into()));
                continue;
            }
            "MAIL" => Heard::Mail(path(&line).unwrap()),
            "RCPT" => Heard::Rcpt(path(&line).unwrap()),
            "DATA" => Heard::Data,
            other => panic!("{other}"),
        };
        let Some(reply) = say(tls, answer(heard)) else {
            return;
        };
        match heard {
            Heard::Mail(address) => from = address.to_owned(),
            Heard::Rcpt(address) if reply.starts_with('2') => to.push(address.to_owned()),
            Heard::Data if reply.starts_with("354") => {
                if answer(Heard::Body).is_none() {
                    return;
                }
                let Some(body) = message(tls) else {
                    return;
                };
                let Some(reply) = say(tls, answer(Heard::Message(&body))) else {
                    return;
                };
                if reply.starts_with('2') {
                    let (from, to) = (from.clone(), std::mem::take(&mut to));
                    taken.lock().unwrap().push(Taken { from, to, body });
                }
            }
            _ => {}
        }
    }
}

/// The message as it was before it was sent, if all of it arrives.
fn message(peer: &mut impl Transport) -> Option<String> {
    let mut bytes = b"\r\n".to_vec();
    while !bytes.ends_with(b"\r\n.\r\n") {
        let mut part = [0; 4096];
        match peer.read(&mut part) {
            Ok(IoProgress::Bytes(count)) => bytes.extend_from_slice(&part[..count]),
            Ok(IoProgress::Pending) => std::thread::yield_now(),
            _ => return None,
        }
    }
    let text = String::from_utf8(bytes).unwrap();
    let text = text.strip_suffix(".\r\n")?.replace("\r\n.", "\r\n");
    Some(text.strip_prefix("\r\n")?.to_owned())
}
