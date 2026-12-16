//! Single-host HTTPS with ACME HTTP-01 and a local SCGI application.
mod certificates;
pub use certificates::Account;
mod limits;
mod proxy;
mod tls;
use crate::{
    acme::{
        self,
        challenge::{self, Control, Current},
        order::{self, Persistence, Settings},
        Error,
    },
    readiness_sys::PollSet,
};
use std::{
    io,
    net::TcpListener,
    os::unix::net::UnixStream,
    path::Path,
    sync::RwLock,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use td_crypto::TrustStore;

/// Each process serves a single fixed application on its own TLS origin.
#[derive(Clone, Copy)]
pub enum Application<'a> {
    Public(&'a Path),
    Review(&'a Path),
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
            let mut client = acme::http::Https {
                executable: &executable,
                directory: &settings.directory,
                trust: &trust,
                deadline: Instant::now() + acme::http::ATTEMPT_DURATION,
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
    listener: &TcpListener,
    keys: &tls::Keys,
    name: &str,
    socket: Application<'_>,
    control: &Control,
) -> io::Result<()> {
    let _stop = Stop(control);
    let (wake, _owner) = UnixStream::pair()?;
    while !control.stopped() {
        match listener.accept() {
            Ok((client, addr)) => {
                let Some(_permit) = limits.admit(addr.ip()) else {
                    continue;
                };
                let _ = keys.serve(client, name, socket, control);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut poll = PollSet::new(&wake);
                poll.add_tcp_listener(listener)?;
                poll.wait(Instant::now() + Duration::from_secs(1))?;
            }
            Err(e) if crate::transport::retry_accept(&e) => {
                thread::sleep(Duration::from_millis(20))
            }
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
    https.set_nonblocking(true).map_err(|_| Error::Transport)?;
    thread::scope(|scope| {
        let _stop = Stop(control);
        thread::Builder::new()
            .spawn_scoped(scope, || {
                let _stop = Stop(control);
                challenge::run(http, &current, control)
            })
            .map_err(|_| Error::Capacity)?;
        for _ in 0..limits::WORKERS {
            thread::Builder::new()
                .spawn_scoped(scope, || {
                    worker(&limits, &https, &keys, name, socket, control)
                })
                .map_err(|_| Error::Capacity)?;
        }
        orders(settings, &mut account, &keys, control)
    })
}
