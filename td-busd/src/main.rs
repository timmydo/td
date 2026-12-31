#![deny(unsafe_code)]

//! td-busd — td's session D-Bus broker.
//!
//! The wire format, the `EXTERNAL` handshake, and the socket they happen on
//! (UNSAFE.md, td-busd). `run` binds the session bus and serves it; `probe` is
//! what applications/architecture.md's `ready=` line calls to decide the bus is up.
//!
//! A connection says `Hello`, earns a `:1.N`, and is addressable by unique or
//! well-known name. Directed calls and replies are relayed with an
//! authenticated `SENDER`; the broker serves the bounded name, credential and
//! match-rule methods documented in applications/bus.md. Permitted signals
//! broadcast once to each matching, visible recipient, including filtered
//! `NameOwnerChanged` transitions.
//!
//! Jail identity (applications/bus.md#jail-identity) is here too, on td's own
//! interface rather than the specification's: `td.Jail1.Register` and
//! `td.Jail1.Complete` at `/td/Jail1` record which jailed instance a process
//! belongs to, and
//! `lineage` answers that question for a connection. The stock deployment
//! policy constrains that answer using its kernel UID before it drives
//! per-connection visibility, ownership and signal policy.
//!
//! What no call gets is silence. A caller waiting on a serial that will never
//! be answered hangs rather than fails, so a call this broker cannot serve is
//! ANSWERED with an error saying so rather than dropped. A signal or a reply
//! is consumed without one, because nothing is waiting on it and the
//! specification reserves replies for calls. A CALL marked
//! `NO_REPLY_EXPECTED` is consumed without a reply too — but the two
//! registration methods still do their work, because the flag withdraws the
//! answer and not the request.

use td_alloc as allocation;

#[allow(
    dead_code,
    reason = "the shared application policy's other includers read the parts the broker does not"
)]
mod app_policy;
mod auth;
mod authscript;
#[allow(
    dead_code,
    reason = "the shared client primitives also serve td-open, td-portal and td-secret"
)]
mod bus_client;
mod corpus;
mod lineage;
mod match_rule;
mod message;
mod name;
mod policy;
mod recorded;
mod registry;
mod session;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-svc-model/src/stat_fields.rs"
)]
mod stat_fields;
mod sys;
mod tabs;
#[cfg(test)]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-fs/src/temp_dir.rs")]
mod test_temp;
mod transport;
mod wire;
// The workload account ledger the application policy resolves uids from.
#[allow(
    dead_code,
    reason = "the broker reads the ledger; td-firstboot seeds it"
)]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/workload_accounts.rs"
)]
mod workload_accounts;

use std::borrow::Cow;
use std::env;
use std::path::Path;
use std::process;
use std::sync::Arc;
use std::thread;

fn usage() -> String {
    "usage: td-busd selftest | run --socket PATH | run-session | firefox-tabs | probe PATH | application PATH APP_ID".into()
}

/// How long to wait after a failed accept before trying again, and how many
/// failures in a row end the process. Together they bound a standing failure
/// to a few seconds of backoff rather than an unbounded spin.
const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);
const MAX_ACCEPT_FAILURES: usize = 32;

/// How many refusals in a row share one journal line. A refusal is cheap to
/// provoke — connect, be over the share, be closed — so saying every one is a
/// log flood a peer can write on demand.
const REFUSALS_PER_LINE: usize = 64;

/// This process's uid, without a syscall of its own: procfs owns `/proc/self`
/// as the process does. `getuid(2)` would be a fourth entry on
/// UNSAFE.md, td-busd for a number a `stat` already answers.
fn current_uid() -> Result<u32, String> {
    let entry = std::fs::metadata("/proc/self")
        .map_err(|error| format!("cannot read /proc/self: {error}"))?;
    Ok(std::os::unix::fs::MetadataExt::uid(&entry))
}

fn report_io_error(operation: &'static str, error: std::io::Error) {
    use std::io::Write;
    let why = transport::Diagnostic::Io(operation, error);
    let _ = writeln!(std::io::stderr().lock(), "td-busd: {why}");
}

fn report_admission_refusal(quota: &transport::Quota, pid: i32, why: impl std::fmt::Display) {
    let refusals = quota.admission_refused();
    if refusals == 1 || refusals.is_multiple_of(REFUSALS_PER_LINE) {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr().lock(),
            "td-busd: refused pid {pid} ({refusals} in a row): {why}"
        );
    }
}

/// Bind the bus and serve it. Never returns while the listener is good: a
/// broker that exited zero having served nothing would satisfy its supervision
/// unit and leave every portal call hanging.
fn run(socket: &Path, session: bool) -> Result<String, Cow<'static, str>> {
    let profile = if session {
        session::check(current_uid()?)?;
        Some(session::load_policy()?)
    } else {
        None
    };
    let bound = if session {
        transport::bind_session(socket)
    } else {
        transport::bind(socket)
    }
    .map_err(|error| format!("cannot listen on {}: {error}", socket.display()))?;
    serve_bound(bound, profile)
}

fn serve_bound(
    bound: transport::Bound,
    profile: Option<app_policy::Policy>,
) -> Result<String, Cow<'static, str>> {
    let mut guid_text = [0; auth::GUID_LEN];
    let text = transport::guid_text(&mut guid_text)
        .map_err(|error| format!("cannot make a guid: {error}"))?;
    // Validated once HERE, so a guid this bus cannot use fails at startup
    // rather than once per peer in a thread whose failure nobody is reading.
    auth::Guid::new(text).map_err(|error| format!("bad guid: {error:?}"))?;
    eprintln!("td-busd: listening on {} as {text}", bound.path().display());

    // The quota is shared with every connection thread and outlives this
    // function's frame, so it is an `Arc` rather than a borrow. Each worker
    // takes its own fixed-size copy of the bus GUID.
    let admission = allocation::Alloc::UNLIMITED;
    let storage = allocation::Budget::root_in(&admission, usize::MAX, usize::MAX)
        .map_err(|_| "no storage for admission")?;
    let quota = Arc::new(transport::Quota::start(storage)?);
    let bus = Arc::new(registry::Bus::new());
    // Every jail instance this broker knows. Shared with every connection
    // thread: the registration methods write it and every accept reads it.
    let instances = Arc::new(match profile {
        Some(policy) => lineage::Instances::for_session(policy),
        None => lineage::Instances::new(),
    });

    // Consecutive failed accepts. Reset by any success, so a busy bus that
    // sheds the occasional peer never approaches the ceiling.
    let mut failures = 0usize;
    // DETACHED threads, not `thread::scope`. A scope joins every thread it
    // spawned before it returns, and a connection thread returns only when its
    // peer leaves — so the give-up below, written inside a scope, would wait
    // for the silent peers whose existence is the reason it is giving up. The
    // threshold would be reached and the process would hang anyway, which is
    // the failure it was added to prevent.
    for peer in bound.listener().incoming() {
        let stream = match peer {
            Ok(stream) => {
                failures = 0;
                stream
            }
            // One failed accept is not a failed bus: a peer that hung up
            // between connect and accept is ordinary. A STANDING one is a
            // different thing, and logging-and-continuing is a livelock:
            // `EMFILE` does not dequeue the pending connection, so the next
            // `accept` fails on the same peer immediately, at one journal line
            // per iteration and a core at 100% — for ever, since `incoming()`
            // never ends. Back off, and give up before the log is the only
            // thing on the disk. Giving up is right rather than defeatist:
            // `td-svc` restarts this, and a broker that cannot accept is one
            // no new client can reach however long it spins.
            Err(error) => {
                failures += 1;
                report_io_error("accept", error);
                if failures >= MAX_ACCEPT_FAILURES {
                    return Err("too many consecutive accept failures".into());
                }
                thread::sleep(ACCEPT_BACKOFF);
                continue;
            }
        };
        // Reserve the cheap global/per-process place on the listener thread.
        // The lineage walk may read a deep process chain, so it runs in the
        // bounded worker this reservation accounts for rather than serially
        // holding every later accept behind it.
        let credential = match transport::peer_of(&stream) {
            Ok(credential) => credential,
            Err(error) => {
                report_io_error("cannot identify a peer: getsockopt(SO_PEERCRED)", error);
                continue;
            }
        };
        if !instances.admits(credential.uid) {
            report_admission_refusal(
                &quota,
                credential.pid,
                format_args!("uid {} has no session bus role", credential.uid),
            );
            continue;
        }
        let reservation = match quota.try_reserve(credential.pid) {
            Ok(reservation) => reservation,
            // Refusing is a CLOSE: there is nothing to say before a handshake,
            // and a peer left holding an accepted socket that nobody will ever
            // read is worse off than one told nothing.
            Err(why) => {
                report_admission_refusal(&quota, credential.pid, &why);
                drop(stream);
                continue;
            }
        };

        let directory = Arc::clone(&bus);
        let registered = Arc::clone(&instances);
        let limits = Arc::clone(&quota);
        let spawned = thread::Builder::new().spawn(move || {
            let identified = match transport::Connection::identify(&stream, &registered) {
                Ok(identified) => identified,
                Err(error) => {
                    report_io_error("cannot identify a peer: getsockopt(SO_PEERCRED)", error);
                    return;
                }
            };
            let admitted = match reservation.admit(identified.admission_key()) {
                Ok(admitted) => admitted,
                Err(why) => {
                    report_admission_refusal(&limits, credential.pid, &why);
                    return;
                }
            };
            // `admitted` stays in this frame, so the peer's place is given
            // back when the worker ends, however it ends.
            let _admitted = admitted;
            let text = std::str::from_utf8(&guid_text).map_err(|_| auth::AuthError::BadGuid);
            match text.and_then(auth::Guid::new) {
                Ok(guid) => serve_one(
                    stream,
                    guid,
                    &_admitted,
                    &directory,
                    &registered,
                    identified,
                ),
                Err(error) => eprintln!("td-busd: bad guid: {error:?}"),
            }
        });
        if let Err(error) = spawned {
            // A thread this process cannot make is not a peer it can serve.
            // `Scope::spawn` PANICS here rather than returning, and this binary
            // is built `panic=abort` — so the obvious spelling takes the whole
            // bus down at exactly the moment it is under most pressure.
            report_io_error("cannot serve a peer", error);
        }
    }
    Err("the listener stopped accepting".into())
}

/// One peer, from accept to whatever ended it.
fn serve_one(
    stream: std::os::unix::net::UnixStream,
    guid: auth::Guid<'_>,
    admitted: &transport::Admitted,
    bus: &registry::Bus,
    instances: &lineage::Instances,
    identified: transport::IdentifiedPeer,
) {
    use std::io::Write;

    let pid = identified.pid();
    match transport::Connection::accept_identified(
        stream,
        guid,
        admitted.quota(),
        bus,
        instances,
        identified,
    ) {
        Ok(mut connection) => {
            admitted.quota().admission_succeeded();
            let peer = connection.credential();
            let ended = connection.serve();
            // Named by the kernel's account of the peer rather than by
            // anything it said about itself, and by the uid the connection was
            // actually CHARGED to, which is `None` for one refused before
            // BEGIN.
            let who = format_args!(
                "pid {} uid {} (authenticated {:?})",
                peer.pid,
                peer.uid,
                connection.authenticated_uid()
            );
            match ended {
                transport::Ended::PeerLeft => {}
                transport::Ended::Registration(why) => {
                    let _ = writeln!(std::io::stderr().lock(), "td-busd: dropped {who}: {why}");
                }
                transport::Ended::NoGrantMemory => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who} for lack of grant storage"
                    );
                }
                transport::Ended::PortalToken(why) => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who}: cannot make a portal token: {why}"
                    );
                }
                transport::Ended::PortalPreparation(why) => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who}: cannot prepare the portal: {why}"
                    );
                }
                transport::Ended::NoQueryMemory => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who} for lack of directory query storage"
                    );
                }
                transport::Ended::NoMatchMemory => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who} for lack of match rule storage"
                    );
                }
                transport::Ended::NoNameMemory => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who} for lack of name ownership storage"
                    );
                }
                transport::Ended::InvalidFreight => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who} for inconsistent descriptor accounting"
                    );
                }
                transport::Ended::NoPendingMemory => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who} for lack of pending call storage"
                    );
                }
                transport::Ended::NoInboxMemory => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who} for lack of receive storage"
                    );
                }
                transport::Ended::NoMemory => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-busd: dropped {who} for lack of queue space"
                    );
                }
                transport::Ended::Refused(why) => {
                    let _ = writeln!(std::io::stderr().lock(), "td-busd: refused {who}: {why}");
                }
                transport::Ended::Failed(why) => {
                    let _ = writeln!(std::io::stderr().lock(), "td-busd: dropped {who}: {why}");
                }
            }
        }
        Err(error) => report_admission_refusal(admitted.quota(), pid, error),
    }
}

fn dispatch(args: &[String]) -> Result<String, Cow<'static, str>> {
    let result = match args.first().map(String::as_str) {
        Some("selftest") if args.len() == 1 => {
            let codec = corpus::selftest()?;
            let admission = allocation::Alloc::UNLIMITED;
            let storage = allocation::Budget::root_in(&admission, usize::MAX, usize::MAX)
                .map_err(|_| "no storage for admission")?;
            let quota = transport::Quota::start(storage)?;
            let socket = transport::loopback(current_uid()?, quota)?;
            Ok(format!("{codec}\n{socket}"))
        }
        Some("selftest") => Err(format!("selftest takes no arguments\n{}", usage())),
        Some("run") => match args.get(1).map(String::as_str) {
            Some("--socket") if args.len() == 3 => {
                return run(
                    Path::new(args.get(2).map(String::as_str).unwrap_or("")),
                    false,
                )
            }
            _ => Err(format!("run needs --socket PATH\n{}", usage())),
        },
        Some("run-session") if args.len() == 1 => return run(Path::new(session::SOCKET), true),
        Some("firefox-tabs") if args.len() == 1 => return tabs::serve(current_uid()?),
        Some("run-session") => Err(format!("run-session takes no arguments\n{}", usage())),
        Some("probe") if args.len() == 2 => {
            let path = Path::new(args.get(1).map(String::as_str).unwrap_or(""));
            transport::probe(path, current_uid()?)
        }
        Some("probe") => Err(format!("probe takes one socket path\n{}", usage())),
        Some("application") if args.len() == 3 => {
            let path = Path::new(args.get(1).map(String::as_str).unwrap_or(""));
            let app_id = args.get(2).map(String::as_str).unwrap_or("");
            transport::probe_application(path, current_uid()?, app_id)
        }
        Some("application") => Err(format!(
            "application takes one socket path and one td application id\n{}",
            usage()
        )),
        Some(other) => Err(format!("unrecognised subcommand '{other}'\n{}", usage())),
        None => Err(usage()),
    };
    result.map_err(Cow::Owned)
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(summary) => println!("{summary}"),
        Err(failure) => {
            eprintln!("td-busd: {failure}");
            process::exit(2);
        }
    }
}

#[cfg(test)]
const SOURCES: &[(&str, &str)] = &[
    ("app_policy", include_str!("app_policy.rs")),
    ("main", include_str!("main.rs")),
    ("auth", include_str!("auth.rs")),
    ("sys", include_str!("sys.rs")),
    ("tabs", include_str!("tabs.rs")),
    ("transport", include_str!("transport.rs")),
    ("authscript", include_str!("authscript.rs")),
    ("bus_client", include_str!("bus_client.rs")),
    ("corpus", include_str!("corpus.rs")),
    (
        "stat_fields",
        include_str!("../../td-svc-model/src/stat_fields.rs"),
    ),
    ("lineage", include_str!("lineage.rs")),
    ("match_rule", include_str!("match_rule.rs")),
    ("message", include_str!("message.rs")),
    ("name", include_str!("name.rs")),
    ("policy", include_str!("policy.rs")),
    ("recorded", include_str!("recorded.rs")),
    ("registry", include_str!("registry.rs")),
    ("session", include_str!("session.rs")),
    ("test_temp", include_str!("../../td-fs/src/temp_dir.rs")),
    ("wire", include_str!("wire.rs")),
    (
        "workload_accounts",
        include_str!("../../engine/src/workload_accounts.rs"),
    ),
];

#[cfg(test)]
fn source(module: &str) -> &'static str {
    SOURCES
        .iter()
        .find(|(name, _)| *name == module)
        .map(|(_, text)| *text)
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use td_source_scan::strip_comments;

    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }

    #[test]
    fn selftest_is_the_only_subcommand_that_does_anything() {
        assert!(dispatch(&argv(&["selftest"])).is_ok());
        assert!(dispatch(&argv(&["selftest", "extra"])).is_err());
        assert!(dispatch(&argv(&[])).is_err());
        assert!(dispatch(&argv(&["monitor"])).is_err());
    }

    /// The supervision units in applications/architecture.md spell both of these, and
    /// both need their arguments. A `run` that took none would bind whatever
    /// path an empty string names; a `probe` that took none would report a bus
    /// it never contacted.
    #[test]
    fn the_supervised_subcommands_need_their_arguments() {
        assert!(
            dispatch(&["run-session".into(), "--socket".into(), "/x".into()])
                .unwrap_err()
                .starts_with("run-session takes no arguments")
        );
        for wrong in [
            vec!["run"],
            vec!["run", "/run/user/1000/bus"],
            vec!["run", "--socket"],
            vec!["run", "--socket", "a", "b"],
            vec!["probe"],
            vec!["probe", "a", "b"],
            vec!["application"],
            vec!["application", "a"],
            vec!["application", "a", "firefox", "extra"],
        ] {
            let refusal = match dispatch(&argv(&wrong)) {
                Ok(output) => panic!("{wrong:?} claimed success: {output}"),
                Err(refusal) => refusal,
            };
            assert!(refusal.contains("usage:"), "{wrong:?}: {refusal}");
        }
    }

    /// Connect, and report whether the bus closed the connection without
    /// serving it. `Ok(0)` from a read is the refusal: there is nothing to say
    /// before a handshake, so a refused peer sees EOF.
    #[cfg(test)]
    fn refused_within(path: &Path, within: std::time::Duration) -> bool {
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        let deadline = std::time::Instant::now() + within;
        while std::time::Instant::now() < deadline {
            if let Ok(mut over) = UnixStream::connect(path) {
                if over
                    .set_read_timeout(Some(std::time::Duration::from_millis(500)))
                    .is_ok()
                {
                    let mut byte = [0u8; 1];
                    if matches!(over.read(&mut byte), Ok(0)) {
                        return true;
                    }
                }
            }
            thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }

    fn test_runtime_path(name: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("td-busd-{name}-{}-{nonce}", process::id()))
    }

    #[test]
    fn session_bind_never_creates_a_missing_runtime() {
        let dir = test_runtime_path("missing");
        assert!(!dir.exists());
        assert!(transport::bind_session(&dir.join("bus")).is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn session_listener_enforces_kernel_admission_before_authentication() {
        let dir = test_runtime_path("session");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("bus");
        let bound = transport::bind_session(&path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o666
        );
        thread::spawn(move || {
            let _ = serve_bound(
                bound,
                Some(app_policy::Policy::join(
                    app_policy::Declarations::new(session::HUMAN_UID, Vec::new()).unwrap(),
                    workload_accounts::Ledger::default(),
                )),
            );
        });
        let stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
        assert_eq!(
            handshake(&stream).is_some(),
            [0, session::HUMAN_UID].contains(&current_uid().unwrap())
        );
        drop(stream);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Complete the client half of EXTERNAL and return the bus's guid. `None`
    /// means this peer was not served — which is what distinguishes a
    /// connection the bus took from one it accepted and closed.
    #[cfg(test)]
    fn handshake(stream: &std::os::unix::net::UnixStream) -> Option<String> {
        use std::io::{Read, Write};

        let mut stream = stream.try_clone().ok()?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok()?;
        let uid = current_uid().ok()?;
        let hex: String = uid
            .to_string()
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        stream
            .write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())
            .ok()?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            match stream.read(&mut byte) {
                Ok(0) | Err(_) => return None,
                Ok(_) => line.push(byte[0]),
            }
            if line.len() > 128 {
                return None;
            }
        }
        String::from_utf8(line)
            .ok()?
            .trim_end()
            .strip_prefix("OK ")
            .map(str::to_string)
    }

    /// applications/bus.md's ceiling, against a real bus, from ONE process — which is the
    /// share half rather than the global half, and is what a test running in
    /// a single process can reach. A proved unconfined peer has no jail
    /// instance, so every connection it makes carries the same process
    /// fallback key and the bus closes the one past the instance share.
    ///
    /// That is the point of the share: reaching the GLOBAL ceiling from one
    /// peer is precisely what applications/bus.md says must not lock everyone else off the bus.
    /// The quota's own unit tests cover both halves with synthetic instance
    /// keys; this one proves the accept loop consults it at all.
    #[test]
    fn the_bus_holds_one_peer_to_its_share_and_closes_the_next() {
        use std::os::unix::net::UnixStream;

        let dir = std::env::temp_dir().join(format!("td-busd-ceiling-{}", process::id()));
        std::fs::create_dir_all(&dir).expect("scratch");
        let path = dir.join("bus");
        let serving = path.clone();
        // `run` never returns while its listener is good, so it stays parked
        // on this thread for the life of the test binary.
        thread::spawn(move || {
            let _ = run(&serving, false);
        });
        let mut waited = 0;
        while !path.exists() && waited < 200 {
            thread::sleep(std::time::Duration::from_millis(10));
            waited += 1;
        }
        assert!(path.exists(), "the bus never bound {}", path.display());

        // Hold this process's whole share open. Each is a peer that connects
        // and says nothing, which is the shape being defended against.
        let mut held = Vec::new();
        for which in 0..transport::MAX_CONNECTIONS_PER_INSTANCE {
            match UnixStream::connect(&path) {
                Ok(stream) => held.push(stream),
                Err(error) => panic!("peer {which} could not connect: {error}"),
            }
        }

        // Poll for the refusal rather than sleeping a fixed time and hoping.
        // The accept loop has to have taken all of the above before the next
        // connection is the one over the line; a fixed sleep that is too short
        // under a loaded parallel test binary makes this test fail on timing
        // rather than on behaviour.
        assert!(
            refused_within(&path, std::time::Duration::from_secs(20)),
            "the bus served a peer past this one's share"
        );

        // And the share is not a one-way door: letting one go makes room, and
        // the peer that takes it is SERVED — proved by completing the
        // handshake, not by a write. A one-byte write to an AF_UNIX socket
        // succeeds whether the far end accepted it, closed it, or never read
        // it, so the first draft of this half asserted nothing at all: gutting
        // the quota's release entirely still passed it.
        held.pop();
        let mut room = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if let Ok(stream) = UnixStream::connect(&path) {
                if let Some(guid) = handshake(&stream) {
                    room = Some(guid);
                    break;
                }
            }
            thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            room.is_some(),
            "no peer was served after one left, so the share is never given back"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The listener reserves globally before the worker walks lineage, and
    /// the worker charges the exact identity it then gives to the connection.
    ///
    /// The transport tests pin both transformations in isolation. This source
    /// pin joins them across `run`: replacing the instance key with the cheap
    /// peer pid would otherwise leave every behavioural test green, because
    /// this process's real-bus peer is deliberately unconfined.
    #[test]
    fn the_accept_worker_charges_the_identity_it_serves() {
        let main = source("main");
        let Some(run) = main.find("fn run(") else {
            panic!("run is gone");
        };
        let Some(end) = main.get(run..).and_then(|body| body.find("fn serve_one(")) else {
            panic!("run no longer ends at serve_one");
        };
        let body = main.get(run..run + end).unwrap_or("");
        let reserved = body.find("quota.try_reserve(credential.pid)");
        let spawned = body.find("thread::Builder::new().spawn");
        let identified = body.find("Connection::identify(&stream, &registered)");
        let charged = body.find("reservation.admit(identified.admission_key())");
        let served = charged.and_then(|at| {
            body.get(at..)
                .and_then(|tail| tail.find("                    identified,"))
                .map(|found| at.saturating_add(found))
        });
        match (reserved, spawned, identified, charged, served) {
            (Some(reserved), Some(spawned), Some(identified), Some(charged), Some(served)) => {
                assert!(
                    reserved < spawned,
                    "lineage starts without a reserved place"
                );
                assert!(
                    spawned < identified,
                    "lineage still runs on the listener thread"
                );
                assert!(
                    identified < charged,
                    "admission precedes the identity answer"
                );
                assert!(
                    charged < served,
                    "the charged identity is not the one served"
                );
            }
            shape => panic!("the accept/identify/admit path changed shape: {shape:?}"),
        }
    }

    /// A probe against a path nothing is listening on FAILS. `ready=` reads
    /// this exit status, so a probe that shrugged would declare a bus that
    /// does not exist to be up.
    #[test]
    fn a_probe_against_nothing_fails() {
        let missing = "/nonexistent/td-busd/socket";
        match dispatch(&argv(&["probe", missing])) {
            Ok(output) => panic!("probe claimed success: {output}"),
            Err(refusal) => assert!(refusal.contains("connect"), "{refusal}"),
        }
    }

    /// UNSAFE.md, td-busd, pinned. The roster there is worth what these
    /// assertions are worth: the file says two scoped allows in one module and
    /// three syscalls, and this is what makes that a checked property rather
    /// than a sentence somebody wrote once.
    ///
    /// The keyword is built at runtime so this test's own text is not what it
    /// finds.
    #[test]
    fn only_the_syscall_layer_names_the_keyword() {
        let keyword = format!("un{}", "safe");
        let lint = format!("{keyword}_code");
        // `deny`, not `forbid`: the two scoped allows below could not exist
        // under `forbid`.
        assert_eq!(
            source("main").matches(&format!("#![deny({lint})]")).count(),
            1,
            "main.rs must deny the lint exactly once"
        );
        assert_eq!(
            source("main")
                .matches(&format!("#![forbid({lint})]"))
                .count(),
            0,
            "forbid would make the scoped allows impossible"
        );
        for (module, text) in SOURCES {
            let bare = text
                .matches(&keyword)
                .count()
                .saturating_sub(text.matches(&lint).count());
            if *module == "sys" {
                continue;
            }
            assert_eq!(bare, 0, "{module} names the {keyword} keyword");
        }
    }

    /// Two scoped allows, of two DIFFERENT shapes, and one assembly body.
    /// applications/bus.md turned down a hand-rolled descriptor owner precisely to take the
    /// second one, so its count is a decision and not an accident.
    ///
    /// The adoption has two CALLERS — `receive` and `peer_pidfd` — and stays
    /// one allow, which is the property worth pinning: a second adoption site
    /// is a second place to get the ordering rule wrong, and the ordering rule
    /// is the whole discipline UNSAFE.md, td-busd records for it.
    #[test]
    fn the_syscall_layer_is_exactly_two_allows_and_one_instruction() {
        let keyword = format!("un{}", "safe");
        let lint = format!("{keyword}_code");
        let sys = source("sys");
        assert_eq!(
            sys.matches(&format!("#[allow({lint})]")).count(),
            2,
            "the td-busd surface is one syscall body and one descriptor adoption"
        );
        // One assembly block, one `syscall` instruction in it.
        assert_eq!(sys.matches("core::arch::asm!").count(), 1);
        assert_eq!(sys.matches("\"syscall\"").count(), 1);
        // One block per allow. `"{keyword} {{"` also matches the adoption's
        // one-line block, so this counts the opening rather than adding two
        // overlapping searches together — which the first draft did, and got
        // three.
        assert_eq!(
            sys.matches(&format!("{keyword} {{")).count(),
            2,
            "an added block is an amendment"
        );
        assert_eq!(
            sys.matches("OwnedFd::from_raw_fd").count(),
            1,
            "the adoption appears once and nowhere else"
        );
    }

    /// The ACCEPT arm, not just the helper it calls.
    ///
    /// `a_kernel_that_gives_no_pidfd_leaves_the_peer_unidentified` asserts
    /// what `unidentifiable` returns and says nothing about `accept` still
    /// calling it. On a kernel that HAS the option every test takes the `Ok`
    /// arm, so mutating the `Err` arm to `Unconfined` — the exact fail-open
    /// this whole design exists to prevent — leaves the helper and its test
    /// untouched. A review found that mutation surviving the entire suite.
    #[test]
    fn the_accept_path_refuses_a_peer_it_cannot_identify() {
        let transport = strip_comments(source("transport"));
        assert!(
            transport.contains("Err(why) => Self::unidentifiable(instances, why),"),
            "accept no longer routes a missing pidfd to unidentifiable"
        );
        // And the answer it must never reach appears nowhere in the module.
        // `Unconfined` is a conclusion only `lineage` is in a position to
        // draw, and the transport naming it at all would be the shape of the
        // mutation above.
        let grant = format!("Identity::{}", "Unconfined");
        assert_eq!(
            transport.matches(&grant).count(),
            0,
            "the transport names the grant only lineage may conclude"
        );
    }

    /// The registry's two arms are told who is calling by the KERNEL.
    ///
    /// `credential.pid` is a number sampled at `connect(2)`, and both arms
    /// used it. The difference is invisible to a test that runs both ends in
    /// one process — there the two answers agree, and would agree under the
    /// mutation — and visible only once the caller has been reaped and its
    /// number handed on, which no in-process test can stage on demand. So the
    /// source is pinned: the pid the registry is given comes from
    /// `caller_pid`, and the sampled number appears in these two arms not at
    /// all.
    #[test]
    fn the_registry_is_told_who_is_calling_by_the_kernel() {
        // COMMENTS STRIPPED FIRST. A reviewer defeated the raw-text version by
        // commenting the guard out: the text `self.caller(&RealProcfs)` was
        // still there to be counted while the behaviour was gone, and all 236
        // tests passed. td-jail's confinement module learnt this the same way
        // and its comment says so; this is the same stripper.
        let transport = strip_comments(source("transport"));
        let Some(from) = transport.find("fn jail_register(") else {
            panic!("the registration arm is gone");
        };
        let Some(span) = transport[from..].find("fn credentials_for(") else {
            panic!("the two arms no longer end where this test slices them");
        };
        let arms = transport.get(from..from + span).unwrap_or("");
        assert_eq!(
            arms.matches("self.caller(&RealProcfs)").count(),
            2,
            "a registry arm stopped asking the kernel who is calling"
        );
        // Every mention of the sampled credential EXCEPT its uid, which is
        // the one field that legitimately comes from `SO_PEERCRED`: applications/bus.md says
        // registration is authenticated by uid. Counting the whole word and
        // subtracting `.uid` rather than searching for `.pid` is deliberate —
        // one alias binding, `let sampled = self.credential;`, walks past the
        // narrower spelling, and a reviewer wrote exactly that mutation.
        //
        // `self.credentials_for(` is subtracted for a duller reason: it
        // starts with the same eleven characters, so a helper in this slice
        // that merely CALLS it reads to the count above as a use of the
        // sampled credential. That fired once, on a helper that did exactly
        // that and nothing else.
        let sampled = format!("self.{}", "credential");
        let uid = format!("{sampled}.uid");
        let resolver = format!("{sampled}s_for(");
        assert_eq!(
            arms.matches(&sampled)
                .count()
                .saturating_sub(arms.matches(&uid).count())
                .saturating_sub(arms.matches(&resolver).count()),
            0,
            "a registry arm went back to the number sampled at connect"
        );
    }

    /// `Hello`'s reply is queued BEFORE the name is published, and nothing
    /// else in this suite says so.
    ///
    /// The ordering is load-bearing in the direction that has no observable
    /// consequence here: publishing first would let another peer's message
    /// reach a client before the reply that tells the client its own name,
    /// which is what `say_hello`'s comment exists to prevent. A reviewer
    /// swapped the two statements and all 241 tests stayed green, so the
    /// contract lived only in a comment. It is a source-level ordering the
    /// compiler cannot express, which is what this module is for.
    ///
    /// It also underwrites `Peer::arriving`'s barrier, whose whole argument
    /// is that `publish` is the LAST thing `say_hello` does.
    #[test]
    fn a_name_is_published_after_its_hello_is_answered() {
        let transport = strip_comments(source("transport"));
        let Some(from) = transport.find("fn say_hello(") else {
            panic!("say_hello is gone");
        };
        let Some(span) = transport[from..].find("fn bus_method(") else {
            panic!("say_hello no longer ends where this test slices it");
        };
        let body = transport.get(from..from + span).unwrap_or("");
        let queued = body.find("self.queue_own(reply)");
        let published = body.find(".publish(");
        match (queued, published) {
            (Some(queued), Some(published)) => assert!(
                queued < published,
                "the name is published before its Hello is answered"
            ),
            (queued, published) => {
                panic!("say_hello no longer both answers and publishes: {queued:?} {published:?}")
            }
        }
    }

    /// The policy is consulted BEFORE the directory on the send path.
    ///
    /// An ordering, so no behavioural test can hold it: both orders refuse
    /// the same message with the same error, and only the TIMING differs.
    /// `route` walks the peer list and stops early when it finds the name, so
    /// deciding after it makes a refusal take a different amount of work
    /// depending on whether the name it will not admit to is there — which is
    /// the one fact the refusal is shaped to withhold. A reviewer found the
    /// first draft in the wrong order, and a mutation putting it back
    /// survived the whole suite.
    #[test]
    fn the_send_path_asks_the_policy_before_the_directory() {
        let transport = strip_comments(source("transport"));
        let Some(from) = transport.find("fn route(") else {
            panic!("the routing arm is gone");
        };
        let Some(span) = transport[from..].find("fn deliver(") else {
            panic!("the routing arm no longer ends where this test slices it");
        };
        let body = transport.get(from..from + span).unwrap_or("");
        let asked = body.find("may_talk(");
        // Two spellings reach the directory: the plain lookup, and the one
        // that resolves and records a call under the same lock. The policy
        // has to precede whichever a future edit puts first.
        let looked = ["self.bus.route(", "self.bus.route_expecting("]
            .iter()
            .filter_map(|needle| body.find(needle))
            .min();
        match (asked, looked) {
            (Some(asked), Some(looked)) => assert!(
                asked < looked,
                "the directory is consulted before the policy"
            ),
            (asked, looked) => {
                panic!("the send path no longer both asks and looks: {asked:?} {looked:?}")
            }
        }
    }

    /// A reply is decided by OWNERSHIP, before the talk set is consulted.
    ///
    /// The two are different questions and the order records which governs. A
    /// method return is addressed by `reply_serial` to a caller that already
    /// reached this connection, so filtering it by the sender's talk set drops
    /// the answer to a call the broker itself delivered — applications/bus.md grants a sandbox
    /// the portal's replies, so the symmetric direction cannot be a denial.
    /// What replaces the filter is stricter, not weaker: the reply is carried
    /// only if this connection is the one that call was routed to.
    ///
    /// Pinned at the source because the harness cannot reach it. Every peer on
    /// one test bus shares an identity — both ends of a socketpair are the
    /// test process — so a bus with a confined callee and an unconfined caller
    /// cannot be built, and a reply arm that consulted the talk set would pass
    /// every test in the suite.
    #[test]
    fn a_reply_is_decided_by_ownership_and_not_by_the_talk_set() {
        let transport = strip_comments(source("transport"));
        let Some(from) = transport.find("fn route(") else {
            panic!("the routing arm is gone");
        };
        let Some(span) = transport[from..].find("fn deliver(") else {
            panic!("the routing arm no longer ends where this test slices it");
        };
        let body = transport.get(from..from + span).unwrap_or("");
        let claimed = body.find("claim_reply(");
        let filtered = body.find("may_talk(");
        match (claimed, filtered) {
            (Some(claimed), Some(filtered)) => assert!(
                claimed < filtered,
                "a reply is filtered by the talk set before its ownership is asked"
            ),
            (claimed, filtered) => {
                panic!("the send path no longer both claims and filters: {claimed:?} {filtered:?}")
            }
        }
    }

    /// The reservation is ONE gate, ahead of the dispatch on the caller.
    ///
    /// `may_own` used to be a single expression with no ordering to get
    /// wrong. It now has three arms and a grant list, and what keeps a
    /// permission file from claiming `org.freedesktop.portal.Desktop` is that
    /// the reservation is decided before the broker looks at who is asking.
    ///
    /// Behaviour is pinned by `nobody_may_own_a_reserved_name`, which asks on
    /// behalf of a caller that WAS granted a reserved name. This pins the
    /// SHAPE, and the two are not the same claim: a rewrite that applied the
    /// reservation inside each arm passes that test — it is exactly
    /// equivalent today — and leaves the next arm somebody adds unguarded,
    /// with no test failing to say so.
    ///
    /// It took three attempts, and the failures are worth recording because
    /// each looked sufficient. The first compared where `is_reserved_name`
    /// and the grant first APPEARED, which the per-arm rewrite satisfies
    /// because the pattern binding comes later in the text. The second added
    /// "before `match caller`, and exactly once", which a reviewer defeated
    /// by hoisting the call into a `let reserved = …` above the match and
    /// writing `!reserved` into each arm — one call, before the dispatch, and
    /// the gate gone. What actually has to be true is that the reservation
    /// RETURNS, so this pins the early exit between the two.
    ///
    /// A source pin bounds spellings, not semantics, and this one is no
    /// exception: it says the function refuses before it dispatches, in the
    /// one shape that sentence has. That is worth having and is not proof.
    #[test]
    fn the_reservation_is_one_gate_before_may_own_dispatches() {
        let policy = strip_comments(source("policy"));
        let Some(from) = policy.find("pub fn may_own(") else {
            panic!("may_own is gone");
        };
        let body = policy.get(from..).unwrap_or("");
        let Some(span) = body.find("\n}") else {
            panic!("may_own no longer ends where this test slices it");
        };
        let body = body.get(..span).unwrap_or("");
        // The GATE as one span, rather than two landmarks with an ordering
        // between them. A reviewer defeated the landmark version by adding an
        // unrelated early return -- `if matches!(caller, Identity::Unknown(_))
        // { return false; }` -- between the hoisted reservation and the
        // match: `is_reserved_name` still came first, a `return false` still
        // came second, `match caller` still came third, and the reservation
        // was a value the arms could forget. Landmarks in the right order do
        // not say the FIRST is what the SECOND returns for; the span does.
        let gate = "if is_reserved_name(name) {\n        return false;\n    }";
        let Some(gate_at) = body.find(gate) else {
            panic!("may_own no longer opens with the reservation gate: {body}");
        };
        let Some(dispatch) = body.find("match caller") else {
            panic!("may_own no longer dispatches on the caller");
        };
        assert!(
            gate_at < dispatch,
            "the reservation no longer RETURNS before the dispatch, so it is \
             a value each arm may apply or forget rather than a gate"
        );
        assert_eq!(
            body.matches("is_reserved_name(").count(),
            1,
            "the reservation is asked more than once, so one of them is the \
             one a later arm will be written without"
        );
        // And exactly one early exit, which is the gate's. A second `return`
        // above the match is how the landmark version was defeated, and it is
        // also how a future arm-specific shortcut would creep in.
        assert_eq!(
            body.matches("return ").count(),
            1,
            "may_own returns early somewhere other than the reservation \
             gate, so the gate is no longer the only thing between the \
             caller and the dispatch"
        );
    }

    /// A holder is told about ITSELF, by its own unique name.
    ///
    /// `askable`'s second arm admits a peer asking about a well-known name it
    /// holds. The name it then answers ABOUT is the load-bearing part and no
    /// behaviour test can reach it: resolving the well-known name in the gate
    /// and looking the answer up by that same well-known name is two lookups
    /// with a gap, and in the gap the name can change hands — so the reply
    /// would carry the NEW holder's uid and pid to a caller admitted for
    /// holding it a moment ago. Answering by the caller's own unique name is
    /// correct whatever happens in the gap. Both spellings pass every test
    /// in this crate, which is exactly why the rule is stated here.
    #[test]
    fn a_holder_is_told_about_itself_and_not_about_the_name() {
        let transport = strip_comments(source("transport"));
        let Some(from) = transport.find("fn askable<'n>(") else {
            panic!(
                "askable is gone, so the holder exemption moved somewhere \
                    this test does not watch"
            );
        };
        let body = transport.get(from..).unwrap_or("");
        let Some(span) = body.find("\n    }") else {
            panic!("askable no longer ends where this test slices it");
        };
        let body = body.get(..span).unwrap_or("");
        assert!(
            body.contains("let unique = self.unique.as_deref()?;")
                && body.contains("let owner = self.bus.owner_of(name)?;")
                && body
                    .trim_end()
                    .ends_with("(owner.as_str()? == unique).then_some(unique)"),
            "the holder exemption answers about a name rather than about the \
             caller, so the peer it describes is whoever holds that name when \
             the second lookup runs: {body}"
        );
        assert_eq!(
            body.matches("owner_of(").count(),
            1,
            "the holder exemption resolves the name more than once, which is \
             the gap this rule exists to close"
        );
    }

    /// A host pid leaves the broker through `usable_pid`, and its one call
    /// site outside the tests is `pid_to_tell`, which asks `may_learn_pid`
    /// first. A handler that read the credential's pid directly would pass
    /// every test that drives a confined caller, since those ask through the
    /// two handlers that already go by `pid_to_tell`; this pins that there
    /// is no third way out.
    #[test]
    fn a_host_pid_leaves_only_through_pid_to_tell() {
        let transport = strip_comments(source("transport"));
        let production = transport.split("\nmod tests {").next().unwrap_or("");
        let Some(from) = production.find("fn pid_to_tell(") else {
            panic!(
                "pid_to_tell is gone, so the pid rule moved somewhere this \
                    test does not watch"
            );
        };
        let body = production.get(from..).unwrap_or("");
        let Some(span) = body.find("\n    }") else {
            panic!("pid_to_tell no longer ends where this test slices it");
        };
        let body = body.get(..span).unwrap_or("");
        assert!(
            body.contains("may_learn_pid(") && body.contains("usable_pid("),
            "pid_to_tell no longer asks the policy before it reads the pid: {body}"
        );
        let calls = production
            .matches("usable_pid(")
            .count()
            .saturating_sub(production.matches("fn usable_pid(").count());
        assert_eq!(
            calls, 1,
            "a host pid is read somewhere other than pid_to_tell, which the \
             policy does not guard"
        );
    }

    /// The adoption's ORDERING in `peer_pidfd`, which is the INVERSE of
    /// `receive`'s and is the one thing about this surface a reader is most
    /// likely to "fix".
    ///
    /// `receive` adopts before it refuses, because every descriptor a
    /// `recvmsg` reports is already installed and a refusal ahead of the
    /// adoption leaks one per malformed message. `peer_pidfd` refuses before
    /// it adopts, so that `adopt` is never handed a negative number —
    /// `OwnedFd` has a validity niche and `-1` is outside it. UNSAFE.md, td-busd
    /// records both orders and says which is which.
    ///
    /// Pinned in the source because no behaviour can hold it: every kernel td
    /// runs on answers a whole `i32` or fails, so the wrong order passes every
    /// test there is. What it does NOT hold is the case a first draft credited
    /// it with — a wrong option number answering a full `i32` of not-a-
    /// descriptor. That one aborts the process either way, and
    /// `the_two_socket_options_are_pinned_by_value` is what stands in front of
    /// it.
    #[test]
    fn the_pidfd_is_judged_before_it_is_adopted() {
        let sys = source("sys");
        let body = sys
            .split_once("pub fn peer_pidfd")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap_or("<no peer_pidfd>");
        let adopt = body.find("adopt(number)");
        let judge = body.find("check_pidfd_answer(");
        assert!(
            adopt.is_some() && judge.is_some(),
            "peer_pidfd no longer has the shape this test reads"
        );
        assert!(judge < adopt, "the pidfd is adopted before it is judged");
        // And the judgement is PROPAGATED. `io::Result` is `#[must_use]`, so
        // dropping the `?` on the floor takes a deliberate binding to silence
        // — which is exactly the shape a plausible refactor has, and which no
        // behaviour can catch on a kernel that never gives a bad answer.
        assert!(
            body.contains("check_pidfd_answer(number, length)?;"),
            "peer_pidfd does not propagate what it judged"
        );
    }

    /// The socket options, by number.
    ///
    /// Both are pinned at their own call site rather than taken as arguments:
    /// a wrapper accepting a level and an option name would be a general
    /// `getsockopt`, and the roster says two named reads. A third appearing
    /// here is an `UNSAFE.md` amendment rather than a diff.
    #[test]
    fn the_two_socket_options_are_pinned_by_value() {
        let sys = source("sys");
        for (name, value) in [("SO_PEERCRED", "17"), ("SO_PEERPIDFD", "77")] {
            assert!(
                sys.contains(&format!("const {name}: i32 = {value};")),
                "{name} is not pinned to {value}"
            );
            assert_eq!(
                sys.matches(&format!("{name} as usize")).count(),
                1,
                "{name} is passed to more than one call"
            );
        }
        assert_eq!(
            sys.matches("const SO_").count(),
            2,
            "the td-busd surface reads two options"
        );
    }

    /// The asm OPTIONS, which are the property the compiler cannot be told
    /// about any other way. `nomem`/`readonly` must stay absent: the kernel
    /// writes `MsgHdr::flags` and `MsgHdr::control_len` through a pointer, and
    /// only a bare `asm!`'s implied memory clobber makes the compiler treat
    /// those buffers as written.
    ///
    /// This test is the reason that matters. Adding `nomem` in a DEBUG build
    /// fails nothing else at all — measured — so behaviour does not catch it;
    /// in release it also breaks a descriptor test, by which point the reason
    /// looks like an unrelated EFAULT. `td-util`, `td-sh` and `td-jail` each
    /// pin this about their own bodies, and the first draft of this surface
    /// pinned allow counts and syscall numbers and not this: the one contract
    /// that is load-bearing by ABSENCE, and so the one no reader can see is
    /// being relied on.
    #[test]
    fn the_syscall_body_keeps_the_memory_clobber_it_depends_on() {
        let sys = source("sys");
        // The options CLAUSE, not the file: the doc comment above the body
        // names both forbidden options in order to explain why they are
        // absent, and a whole-file scan finds its own explanation. The first
        // draft did exactly that and redded on the prose it was documenting.
        let clause = sys
            .split_once("core::arch::asm!")
            .and_then(|(_, body)| body.split_once("options("))
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(inside, _)| inside)
            .unwrap_or("<no options clause>");
        assert_eq!(
            clause, "nostack, preserves_flags",
            "the options clause is pinned whole"
        );
        // The registers of the x86-64 syscall ABI, named rather than inferred.
        for register in [
            "inlateout(\"rax\")",
            "in(\"rdi\")",
            "in(\"rsi\")",
            "in(\"rdx\")",
            "in(\"r10\")",
            "in(\"r8\")",
            "lateout(\"rcx\")",
            "lateout(\"r11\")",
        ] {
            assert!(sys.contains(register), "{register} is not in the body");
        }
    }

    /// The roster, by number. `close(2)` is deliberately absent — taking the
    /// `OwnedFd` means `std` does every close — and a fourth number appearing
    /// here is an amendment to `UNSAFE.md` rather than a diff.
    #[test]
    fn the_syscall_numbers_are_the_rostered_three() {
        let sys = source("sys");
        for (name, number) in [
            ("SYS_SENDMSG", "46"),
            ("SYS_RECVMSG", "47"),
            ("SYS_GETSOCKOPT", "55"),
        ] {
            assert!(
                sys.contains(&format!("const {name}: usize = {number};")),
                "{name} is not pinned to {number}"
            );
        }
        assert_eq!(
            sys.matches("const SYS_").count(),
            3,
            "the td-busd surface is three syscalls"
        );
        assert!(
            !sys.contains("SYS_CLOSE"),
            "close(2) is not on this roster: OwnedFd closes"
        );
    }

    /// The callers. `sys` is reachable only from `transport`, which is
    /// narrower than applications/bus.md's draft — that named `auth.rs` too, and the handshake
    /// turned out to need no syscall of its own, because `transport` feeds it
    /// bytes it has already read.
    #[test]
    fn only_the_transport_reaches_the_syscall_layer() {
        // Built at runtime so this test's own text is not what it finds, which
        // is what lets `main` be scanned like every other module. Excluding it
        // — as the first draft did, to dodge the literals above — meant the
        // test could not catch the one file most likely to acquire a call.
        let reach = format!("{}::", "sys");
        let qualified = format!("crate::{}", "sys");
        for (module, text) in SOURCES {
            if matches!(*module, "sys" | "transport") {
                continue;
            }
            let bare = text
                .matches(&reach)
                .count()
                .saturating_sub(text.matches(&format!("\"{reach}")).count());
            assert_eq!(bare, 0, "{module} reaches the syscall layer");
            assert!(
                !text.contains(&format!("use {qualified}")),
                "{module} imports the syscall layer"
            );
        }
        assert!(
            source("transport").contains(&format!("use {qualified}")),
            "the transport is the caller the roster names"
        );
    }

    /// A module missing from `SOURCES` is one the scan above cannot see.
    #[test]
    fn the_scan_covers_every_module_the_crate_declares() {
        let declared: Vec<&str> = source("main")
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("mod ")
                    .and_then(|rest| rest.strip_suffix(';'))
            })
            .collect();
        assert!(!declared.is_empty(), "no module declarations were found");
        for module in &declared {
            assert!(
                SOURCES.iter().any(|(name, _)| name == module),
                "{module} is declared but not scanned"
            );
        }
        assert_eq!(
            declared.len() + 1,
            SOURCES.len(),
            "SOURCES lists something the crate does not declare"
        );
    }
}
