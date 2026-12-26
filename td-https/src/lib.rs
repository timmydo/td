//! Single-host HTTPS with ACME HTTP-01 and a local SCGI application.
#![forbid(unsafe_code)]
mod admission;
mod certificates;
mod limits;
mod proxy;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
#[path = "tests/refused.rs"]
mod refused_tests;
mod scgi;
mod tls;

pub use certificates::Account;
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
};

/// Each process serves a single fixed application on its own TLS origin.
#[derive(Clone, Copy)]
pub struct Application<'a> {
    socket: &'a Path,
    profile: Profile<'a>,
}

mod gateway;
use gateway::Profile;
use td_http::http_request as request;

impl<'a> Application<'a> {
    /// Public SCGI without browser credentials.
    pub fn public(socket: &'a Path) -> Self {
        Self {
            socket,
            profile: Profile::Public,
        }
    }

    /// Forms at two fixed paths with browser origin metadata and one
    /// host-only cookie.
    pub fn session(socket: &'a Path, cookie: &'a str) -> Option<Self> {
        Some(Self {
            socket,
            profile: gateway::session(cookie)?,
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

/// How long after a new certificate that was refused another is ordered.
const ANOTHER_MS: i64 = 86_400_000;

/// Serve the pair that is kept; whether that is still to be done. A refused one
/// is as none: another is ordered, at once if this one was found here, and a
/// day later if it is what an order brought. `failures` holds that over a
/// restart, as only a new certificate clears it.
fn load(
    keys: &tls::Keys,
    name: &str,
    account: &mut Account<'_>,
    state: &mut order::State,
    time: i64,
) -> Result<bool, Error> {
    let error = match keys.install(name, account.pair()?, time)? {
        tls::Installed::Yes => {
            eprintln!("td-https: loaded certificate for {name}");
            return Ok(false);
        }
        tls::Installed::NotNow => return Ok(true),
        tls::Installed::Refused(error) => error,
    };
    if state.failures == 0 {
        state.failures = 1;
        state.next_ms = if account.published {
            time.saturating_add(ANOTHER_MS)
        } else {
            time
        };
        account.save(state, None)?;
    }
    let at = state.next_ms;
    eprintln!(
        "td-https: the certificate of {name} is of no use, {error}; next order at {at} ms UTC"
    );
    Ok(false)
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
    let mut unloaded = state.expires_ms > 0;
    let mut refresh = Instant::now();
    while !control.stopped() {
        let time = now()?;
        if Instant::now() >= refresh || time >= state.next_ms {
            account.challenge(&state)?;
            if unloaded && time < state.expires_ms {
                account.published = false;
                unloaded = load(keys, name, account, &mut state, time)?;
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
                unloaded = load(keys, name, account, &mut state, now()?)?;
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
            Ok((Client(client), ip)) => {
                let Some(_permit) = limits.admit(ip) else {
                    continue;
                };
                if let Ok(io) = TcpTransport::from_stream(client) {
                    let _ = keys.serve((io, ip), port, name, socket, control);
                }
            }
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
    let (http, https) = (Listener(http), Listener(https));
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
