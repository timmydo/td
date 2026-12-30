//! One process of the mail server, which does the work of one role.
use super::{adapter, failure, Failure};
use std::{
    ffi::OsString,
    io::{self, Write},
    net::TcpListener,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixListener,
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use td_crypto::TrustStore;
use td_mta::{
    machine::{Listening, Machine},
    network_time, ports,
    smtp_receiving::Control,
    tddb::{self, MailSchema, Process, Said, Store, Unready},
};
use td_mta_schema::write as store;

/// What a process may use for its connections to the store, on top of the
/// buffers that its configuration plans.
const BUDGET: usize = 512 << 20;

/// How often to look whether the machine is still the same.
const LOOK: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Eq, PartialEq)]
enum Role {
    Receive,
    Web,
    Relay,
    Upkeep,
    Acme,
    Copy,
}
impl Role {
    const ALL: &[(&str, Self)] = &[
        ("receive", Self::Receive),
        ("web", Self::Web),
        ("relay", Self::Relay),
        ("upkeep", Self::Upkeep),
        ("acme", Self::Acme),
        ("copy", Self::Copy),
    ];

    /// Its role in the store.
    fn of(self) -> store::Role {
        match self {
            Self::Receive => store::Role::Receive,
            Self::Web => store::Role::Frontend,
            Self::Relay => store::Role::Relay,
            Self::Upkeep => store::Role::Upkeep,
            Self::Acme => store::Role::Acme,
            Self::Copy => store::Role::Copy,
        }
    }
}

pub(super) struct Options {
    name: &'static str,
    role: Role,
    run: PathBuf,
    mail: PathBuf,
    resolvers: PathBuf,
    time: PathBuf,
    scratch: Option<String>,
}

pub(super) fn arguments(mut args: impl Iterator<Item = OsString>) -> Option<Options> {
    let role = args.next()?;
    let (name, role) = *Role::ALL.iter().find(|(name, _)| role == *name)?;
    let (mut run, mut mail, mut resolvers) = (None, None, None);
    let (mut time, mut scratch) = (None, None);
    while let Some(flag) = args.next() {
        let value = args.next()?;
        let place = match flag.to_str()? {
            "--run" => &mut run,
            "--mail" => &mut mail,
            "--resolvers" => &mut resolvers,
            "--time" => &mut time,
            "--scratch" if role == Role::Web => &mut scratch,
            _ => return None,
        };
        if place.replace(value).is_some() {
            return None;
        }
    }
    if scratch.is_none() && role == Role::Web {
        return None;
    }
    let path = |given: Option<OsString>, usual| given.map_or(PathBuf::from(usual), PathBuf::from);
    Some(Options {
        name,
        role,
        run: path(run, "/run/td-mta"),
        mail: path(mail, "/var/lib/td/mail"),
        resolvers: path(resolvers, "/etc/resolv.conf"),
        time: path(time, network_time::STATUS),
        scratch: scratch.map(OsString::into_string).transpose().ok()?,
    })
}

/// The listener that the launcher passed on standard input.
fn inherited() -> Result<OwnedFd, Failure> {
    let socket = io::stdin().as_fd().try_clone_to_owned();
    socket.map_err(|_| failure("listener", "io"))
}

pub(super) fn text(path: &Path, stage: &'static str) -> Result<String, Failure> {
    let bytes = td_fs::read_bounded(path, 4096).map_err(|_| failure(stage, "io"))?;
    String::from_utf8(bytes).map_err(|_| failure(stage, "invalid"))
}

pub(super) fn run(options: Options) -> Result<(), Failure> {
    // The first draw waits for the kernel's random generator, which no later
    // draw does. Take it before signals are blocked, so SIGTERM still ends
    // the wait.
    td_crypto::SystemEntropy::try_new().map_err(|_| failure("startup", "entropy"))?;
    let memory = |_| failure("startup", "capacity");
    let budget = td_alloc::Budget::new(BUDGET).map_err(memory)?;
    let schema = MailSchema::load(&budget).map_err(|error| adapter("schema", error))?;
    let mut listening = Listening::default();
    // One that is no socket of its kind has no address.
    let failed = |_| failure("listener", "io");
    let (mut listener, mut desk) = (None, None);
    match options.role {
        Role::Receive | Role::Web | Role::Acme => {
            let socket = TcpListener::from(inherited()?);
            let own = socket.local_addr().map_err(failed)?;
            match options.role {
                Role::Receive => listening.smtp = own,
                Role::Web => listening.https = own,
                _ => {}
            }
            listener = Some(socket);
        }
        Role::Copy => {
            let socket = UnixListener::from(inherited()?);
            socket.local_addr().map_err(failed)?;
            desk = Some(socket);
        }
        Role::Relay | Role::Upkeep => {}
    }
    let present = || {
        let line = text(&options.mail, "mail")?;
        let resolvers = text(&options.resolvers, "resolvers")?;
        Machine::new(&budget, &line, &resolvers, listening)
            .map_err(|error| adapter("machine", error))
    };
    let machine = present()?;
    super::signal_sys::block().map_err(|_| failure("signals", "io"))?;
    let stop = Control::default();
    let state = Mutex::new("starting");
    let over = AtomicBool::new(false);
    let process = Process {
        store: Store {
            schema: &schema,
            run: &options.run,
            budget: &budget,
        },
        machine: &machine,
        look: tddb::LOOK,
        time: &options.time,
        stop: &stop,
        say: &|said| {
            if let Ok(mut state) = state.lock() {
                *state = said.state();
            }
            say(options.name, said);
        },
    };
    let work = || -> Result<(), ports::Error> {
        match (options.role, listener, options.scratch.as_deref()) {
            (Role::Receive, Some(listener), _) => process.receive(&listener),
            (Role::Web, Some(listener), Some(scratch)) => process.web(&listener, scratch),
            (Role::Acme, Some(listener), _) => {
                let own = std::env::current_exe()?;
                process.certify(listener, &own)
            }
            (Role::Copy, ..) => {
                let desk = desk.ok_or(ports::Error::Invalid)?;
                let trust = TrustStore::public_roots().map_err(|_| ports::Error::Crypto)?;
                process.copy(&desk, &std::env::current_exe()?, &trust)
            }
            (Role::Relay, ..) => process.relay(),
            (Role::Upkeep, ..) => process.upkeep(),
            _ => Err(ports::Error::Invalid),
        }
    };
    thread::scope(|scope| {
        // Whether this one works is seen at its desk, not in the store.
        let signs = (options.role != Role::Copy)
            .then(|| scope.spawn(|| process.sign(options.role.of(), &state, &over)));
        let work = scope.spawn(work);
        let mut looked = Instant::now();
        while !work.is_finished() {
            if looked.elapsed() >= LOOK {
                // The supervisor starts it again with what is there now. A
                // file that cannot be used is still being written.
                if present().is_ok_and(|now| now.text() != machine.text()) {
                    stop.stop();
                }
                looked = Instant::now();
            }
            match super::signal_sys::requested() {
                Ok(false) => {}
                // Without signals nobody could end the process in order.
                Ok(true) | Err(_) => stop.stop(),
            }
            thread::sleep(Duration::from_millis(100));
        }
        over.store(true, Ordering::Release);
        if let Some(signs) = signs {
            signs.thread().unpark();
        }
        match work.join() {
            Ok(result) => result.map_err(|error| adapter(options.name, error)),
            Err(_) => Err(failure(options.name, "panicked")),
        }
    })
}

/// One line for the unit's log, which must not stop the work if it is lost.
fn say(name: &str, said: Said) {
    let state = said.state();
    let mut out = io::stdout().lock();
    let _ = match said {
        Said::Waiting(Unready::Store(error)) => writeln!(
            out,
            "{{\"schema\":1,\"service\":\"{name}\",\"state\":\"{state}\",\
             \"error\":\"{error:?}\"}}"
        ),
        _ => writeln!(
            out,
            "{{\"schema\":1,\"service\":\"{name}\",\"state\":\"{state}\"}}"
        ),
    }
    .and_then(|()| out.flush());
}
