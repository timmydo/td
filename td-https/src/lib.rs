//! Single-host HTTPS with ACME HTTP-01 and a local SCGI application.
#![forbid(unsafe_code)]
mod certificates;
mod limits;
mod proxy;
mod routed;
mod router;
mod scgi;
mod tls;

pub use certificates::Account;
pub use routed::run_routed;
pub use router::{route, Routes};
use std::{
    io,
    net::TcpListener,
    os::unix::net::UnixStream,
    path::Path,
    sync::RwLock,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use td_acme::{
    challenge::{self, Control, Current},
    order::{self, Persistence, Settings},
    Error,
};
use td_crypto::TrustStore;
use td_transport::{
    listen::{Client, Listener},
    readiness_sys::PollSet,
    transport::{retry_accept, TcpTransport},
    unix_transport::UnixTransport,
};

/// Each process serves a single fixed application on its own TLS origin.
#[derive(Clone, Copy)]
pub struct Application<'a> {
    socket: &'a Path,
    profile: Profile<'a>,
}

#[derive(Clone, Copy)]
enum Profile<'a> {
    Public,
    Git,
    Session { cookie: &'a str },
}

impl<'a> Application<'a> {
    /// Public SCGI without browser credentials.
    pub fn public(socket: &'a Path) -> Self {
        Self {
            socket,
            profile: Profile::Public,
        }
    }

    /// Public SCGI plus Git-Protocol negotiation.
    pub fn git(socket: &'a Path) -> Self {
        Self {
            socket,
            profile: Profile::Git,
        }
    }

    /// Root-only forms with browser origin metadata and one host-only cookie.
    pub fn session(socket: &'a Path, cookie: &'a str) -> Option<Self> {
        let suffix = cookie.strip_prefix("__Host-")?;
        if cookie.len() > 64
            || suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        Some(Self {
            socket,
            profile: Profile::Session { cookie },
        })
    }
}

fn now() -> Result<i64, Error> {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Deadline)?
            .as_millis(),
    )
    .map_err(|_| Error::Deadline)
}

fn orders(
    settings: &Settings,
    account: &mut Account<'_>,
    keys: &tls::Keys,
    control: &Control,
) -> Result<(), Error> {
    let trust = TrustStore::public_roots().map_err(|_| Error::Crypto)?;
    let executable = std::env::current_exe().map_err(|_| Error::Transport)?;
    let mut state = account.resume()?;
    let name = settings.names.first().ok_or(Error::Invalid)?;
    let mut load = state.expires_ms > 0;
    let mut refresh = Instant::now();
    while !control.stopped() {
        let time = now()?;
        if Instant::now() >= refresh || time >= state.next_ms {
            account.challenge(&state)?;
            if load && time < state.expires_ms {
                load = !keys.install(name, account.pair()?, time)?;
            }
            refresh = Instant::now() + Duration::from_secs(30);
        }
        if time >= state.next_ms {
            let mut client = td_acme::http::Https {
                executable: &executable,
                directory: &settings.directory,
                trust: &trust,
                deadline: Instant::now() + td_acme::http::ATTEMPT_DURATION,
            };
            account.published = false;
            if let Err(e) = order::advance(settings, &mut state, &mut client, account, time) {
                if matches!(e, Error::Database | Error::Conflict) {
                    return Err(e);
                }
                state = account.resume()?;
                state.failed(time);
                if let Error::RetryAt(at) = e {
                    state.next_ms = state.next_ms.max(at);
                }
                account.save(&state, None)?;
                eprintln!("td-https: ACME {e:?}, retry at {} ms UTC", state.next_ms);
            }
            if account.published {
                load = !keys.install(name, account.pair()?, now()?)?;
                if !load {
                    eprintln!("td-https: loaded certificate for {name}");
                }
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
    Err(Error::Transport)
}

struct Stop<'a>(&'a Control);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

fn worker(
    limits: &limits::Limits,
    listener: &Listener,
    port: u16,
    keys: &tls::Keys,
    name: &str,
    socket: Application<'_>,
    control: &Control,
) -> io::Result<()> {
    let _stop = Stop(control);
    let (wake, _owner) = UnixStream::pair()?;
    while !control.stopped() {
        match listener.accept() {
            Ok((Client::Direct(client), Some(ip))) => {
                let Some(_permit) = limits.admit(ip) else {
                    continue;
                };
                if let Ok(io) = TcpTransport::from_stream(client) {
                    let _ = keys.serve(io, port, name, socket, control);
                }
            }
            Ok((Client::Routed(client), None)) => {
                if let Ok(io) = UnixTransport::from_stream(client) {
                    let _ = keys.serve(io, port, name, socket, control);
                }
            }
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut poll = PollSet::new(&wake);
                listener.register(&mut poll)?;
                poll.wait(Instant::now() + Duration::from_secs(1))?;
            }
            Err(e) if retry_accept(&e) => thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Both listeners are pre-bound. The caller has accepted the CA terms.
pub fn run(
    settings: &Settings,
    state: &Path,
    socket: Application<'_>,
    http: TcpListener,
    https: TcpListener,
    control: &Control,
) -> Result<(), Error> {
    let port = https.local_addr().map_err(|_| Error::Transport)?.port();
    serve(
        settings,
        state,
        socket,
        Listener::Direct(http),
        Listener::Direct(https),
        port,
        control,
    )
}

fn serve(
    settings: &Settings,
    state: &Path,
    socket: Application<'_>,
    http: Listener,
    https: Listener,
    port: u16,
    control: &Control,
) -> Result<(), Error> {
    let [name] = settings.names.as_slice() else {
        return Err(Error::Invalid);
    };
    let alloc = td_alloc::Alloc::UNLIMITED;
    let mut names = Vec::new();
    td_alloc::push_in(
        &alloc,
        &mut names,
        td_alloc::string_in(&alloc, name).map_err(|_| Error::Capacity)?,
    )
    .map_err(|_| Error::Capacity)?;
    let current = RwLock::new(Current {
        names,
        token: String::new(),
        authorization: String::new(),
        expires: Instant::now(),
    });
    let mut account = Account::open(state, settings, &current, &alloc)?;
    let keys = tls::Keys::new();
    let limits = limits::Limits::default();
    https.nonblocking().map_err(|_| Error::Transport)?;
    thread::scope(|scope| {
        let _stop = Stop(control);
        thread::Builder::new()
            .spawn_scoped(scope, || {
                let _stop = Stop(control);
                challenge::serve(http, &current, control)
            })
            .map_err(|_| Error::Capacity)?;
        for _ in 0..limits::WORKERS {
            thread::Builder::new()
                .spawn_scoped(scope, || {
                    worker(&limits, &https, port, &keys, name, socket, control)
                })
                .map_err(|_| Error::Capacity)?;
        }
        orders(settings, &mut account, &keys, control)
    })
}
