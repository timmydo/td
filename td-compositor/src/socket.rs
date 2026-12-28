use crate::session::SocketPolicy;
use std::fs::{self, Permissions};
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub fn remove_stale(path: &Path, kind: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => match UnixStream::connect(path) {
            Ok(_) => Err(format!(
                "refusing to replace live {kind} socket {}",
                path.display()
            )),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                fs::remove_file(path)
                    .map_err(|e| format!("remove stale {kind} socket {}: {e}", path.display()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "probe existing {kind} socket {}: {error}",
                path.display()
            )),
        },
        Ok(_) => Err(format!(
            "refusing to replace non-socket {kind} path {}",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("stat {kind} socket {}: {error}", path.display())),
    }
}

/// How long a listener waits after a failed accept or a refused start.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// How often a listener that keeps failing says so.
const ACCEPT_REPORT: Duration = Duration::from_secs(60);

/// Accept for the life of the process: every listener of this program runs
/// through here.
///
/// A full descriptor table, a kernel short of memory and a refused thread
/// pass, and returning on one would cost a session its windows or leave a
/// socket dead until the next. A failed accept leaves its caller queued, so
/// the wait is what keeps the loop from spinning on it. `start` answers an
/// error for a connection it could not give a thread; that connection is
/// closed and the loop waits the same way.
pub(crate) fn serve_connections(
    connections: impl Iterator<Item = std::io::Result<UnixStream>>,
    label: &str,
    start: impl FnMut(UnixStream) -> Result<(), String>,
) {
    serve_connections_with(connections, label, start, thread::sleep);
}

fn serve_connections_with(
    connections: impl Iterator<Item = std::io::Result<UnixStream>>,
    label: &str,
    mut start: impl FnMut(UnixStream) -> Result<(), String>,
    mut wait: impl FnMut(Duration),
) {
    let mut reported: Option<Instant> = None;
    for connection in connections {
        let (refused, unstarted);
        let error: &dyn std::fmt::Display = match connection {
            Ok(stream) => match start(stream) {
                Ok(()) => continue,
                Err(error) => {
                    unstarted = error;
                    &unstarted
                }
            },
            Err(error) => {
                refused = error;
                &refused
            }
        };
        if reported.is_none_or(|at| at.elapsed() >= ACCEPT_REPORT) {
            reported = Some(Instant::now());
            eprintln!("td-compositor: {label}: {error}; still listening");
        }
        wait(ACCEPT_RETRY);
    }
}

/// A bound on answering ONE caller, so a caller that never reads cannot stop
/// the socket answering anyone else.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// A bound readiness socket. Dropping it unlinks the path, so a program that
/// exits leaves nothing for the next one to refuse.
///
/// It does NOT retire the listener: that thread owns the descriptor and parks
/// in `accept`, which safe `std` cannot interrupt any more than it can a PTY
/// reader's `read`. Its only retirement is process exit — sound because these
/// are one process per session, and closing the session IS exiting. The
/// consequence is a contract rather than a mechanism: nothing may join it.
pub struct Published {
    path: PathBuf,
}

impl Drop for Published {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Bind a mode-0600 readiness socket that answers every caller with `answer`.
///
/// ONE publisher for both personalities. The demo answers nothing and the
/// terminal answers its grid, and an empty answer is not a special case — it
/// is a `write_all` of no bytes, so accept-and-drop falls out of the same
/// path rather than being a second copy of it.
/// `thread_name` is `'static` rather than `&str` because it is not runtime
/// data: `thread::Builder::name` panics at spawn on an interior NUL, and this
/// crate does not panic. Both callers pass a literal, and the signature is
/// what keeps it that way.
pub fn publish(
    path: &Path,
    thread_name: &'static str,
    answer: Vec<u8>,
) -> Result<Published, String> {
    publish_inner(path, thread_name, answer, None, SocketPolicy::Private)
}

/// Publish an answer that becomes stale when the observed resource departs.
/// `live` is latched false by that resource's owner; later callers receive EOF
/// rather than evidence produced by a connection which no longer exists.
pub fn publish_while(
    path: &Path,
    thread_name: &'static str,
    answer: Vec<u8>,
    live: Arc<AtomicBool>,
    policy: SocketPolicy,
) -> Result<Published, String> {
    publish_inner(path, thread_name, answer, Some(live), policy)
}

fn publish_inner(
    path: &Path,
    thread_name: &'static str,
    answer: Vec<u8>,
    live: Option<Arc<AtomicBool>>,
    policy: SocketPolicy,
) -> Result<Published, String> {
    remove_stale(path, "readiness")?;
    let listener = UnixListener::bind(path)
        .map_err(|e| format!("bind readiness socket {}: {e}", path.display()))?;
    // The guard is taken HERE, one line after the socket exists, so every `?`
    // below unlinks it on the way out. Hand-written cleanup at each failure
    // was a branch no test could reach — nothing after a successful bind can
    // be made to fail from inside this process — so it was a leak waiting for
    // whichever failure got added next without one.
    let published = Published {
        path: path.to_path_buf(),
    };
    fs::set_permissions(path, Permissions::from_mode(policy.mode()))
        .map_err(|e| format!("chmod readiness socket {}: {e}", path.display()))?;
    thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            serve(
                listener.incoming(),
                thread_name,
                &answer,
                live.as_deref(),
                policy,
            )
        })
        .map_err(|e| format!("start readiness listener {}: {e}", path.display()))?;
    Ok(published)
}

fn serve(
    connections: impl Iterator<Item = std::io::Result<UnixStream>>,
    label: &str,
    answer: &[u8],
    live: Option<&AtomicBool>,
    policy: SocketPolicy,
) {
    serve_connections(connections, label, |mut connection| {
        if policy.admit(&connection).is_err()
            || live.is_some_and(|live| !live.load(Ordering::Acquire))
        {
            return Ok(());
        }
        // A caller that hung up mid-answer is the caller's business — but a
        // caller that never READS would park this thread in `write` and stop
        // every later probe, so the wait is bounded even though an answer is
        // far too small to fill a socket buffer today.
        let _ = connection.set_write_timeout(Some(ANSWER_TIMEOUT));
        let _ = connection.write_all(answer);
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// A caller whose reads are BOUNDED. Every read below is against the live
    /// listener thread and `cargo test` has no per-test timeout, so a
    /// publisher that stopped answering would hang the gate rather than
    /// redden it.
    fn caller(path: &Path) -> UnixStream {
        let stream = UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        stream
    }

    fn scratch(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "td-publish-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn an_empty_answer_is_accept_and_drop_rather_than_a_second_path() {
        let directory = scratch("empty");
        let path = directory.join("ready");
        let published = publish(&path, "test-ready", Vec::new()).unwrap();
        // The literal the design specifies, not the constant under test.
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut stream = caller(&path);
        let mut said = Vec::new();
        stream.read_to_end(&mut said).unwrap();
        assert!(said.is_empty(), "the demo's socket said something");

        drop(published);
        assert!(!path.exists());
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn an_answer_reaches_every_caller_not_just_the_first() {
        let directory = scratch("answer");
        let path = directory.join("ready");
        let published = publish(&path, "test-ready", b"hello\n".to_vec()).unwrap();
        for _ in 0..3 {
            let mut stream = caller(&path);
            let mut said = String::new();
            stream.read_to_string(&mut said).unwrap();
            assert_eq!(said, "hello\n");
        }
        drop(published);
        assert!(!path.exists());
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn a_caller_that_hangs_up_first_does_not_stop_the_next_one() {
        let directory = scratch("aborted");
        let path = directory.join("ready");
        let published = publish(&path, "test-ready", b"still here\n".to_vec()).unwrap();
        for _ in 0..8 {
            drop(UnixStream::connect(&path).unwrap());
        }
        let mut stream = caller(&path);
        let mut said = String::new();
        stream.read_to_string(&mut said).unwrap();
        assert_eq!(said, "still here\n", "the socket stopped answering");
        drop(published);
        fs::remove_dir(&directory).unwrap();
    }

    /// The loop takes an ITERATOR rather than the listener, because a failed
    /// accept is what has to be survived and no in-process test can make a
    /// real listener produce one. A long run is survived, each failure with
    /// its wait.
    #[test]
    fn a_listener_waits_out_failed_accepts_and_refused_starts() {
        const FAILURES: usize = 1_000;
        let (first, _first_peer) = UnixStream::pair().unwrap();
        let (second, mut peer) = UnixStream::pair().unwrap();
        let aborted = || Err(std::io::Error::from_raw_os_error(24));
        let connections = std::iter::repeat_with(aborted).take(FAILURES).chain([
            Ok(first),
            aborted(),
            Ok(second),
        ]);
        let mut starts = 0;
        let mut waits = Vec::new();
        serve_connections_with(
            connections,
            "test",
            |mut stream| {
                starts += 1;
                // The first connection finds no thread to serve it.
                if starts == 1 {
                    return Err("no thread".into());
                }
                stream.write_all(b"answered\n").unwrap();
                Ok(())
            },
            |wait| waits.push(wait),
        );
        assert_eq!(starts, 2);
        assert_eq!(waits, vec![ACCEPT_RETRY; FAILURES + 2]);
        let mut said = String::new();
        peer.read_to_string(&mut said).unwrap();
        assert_eq!(said, "answered\n");
    }

    /// No listener keeps an accept loop of its own, where a failure could
    /// end it again.
    #[test]
    fn every_listener_runs_through_serve_connections() {
        for (name, source) in [
            ("control.rs", include_str!("control.rs")),
            ("desktop.rs", include_str!("desktop.rs")),
            ("screenshot.rs", include_str!("screenshot.rs")),
            ("server.rs", include_str!("server.rs")),
            ("session.rs", include_str!("session.rs")),
        ] {
            let production = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
            assert_eq!(
                production.matches("serve_connections(").count(),
                1,
                "{name}"
            );
            assert!(!production.contains("in listener.incoming()"), "{name}");
            assert!(!production.contains(".accept()"), "{name}");
        }
    }

    #[test]
    fn a_latched_departure_withholds_the_old_answer() {
        let directory = scratch("latched");
        let path = directory.join("ready");
        let live = Arc::new(AtomicBool::new(true));
        let published = publish_while(
            &path,
            "latched-ready",
            b"same-client\n".to_vec(),
            Arc::clone(&live),
            SocketPolicy::Private,
        )
        .unwrap();

        let mut first = caller(&path);
        let mut said = String::new();
        first.read_to_string(&mut said).unwrap();
        assert_eq!(said, "same-client\n");

        live.store(false, Ordering::Release);
        let mut after = caller(&path);
        said.clear();
        after.read_to_string(&mut said).unwrap();
        assert!(said.is_empty(), "a departed resource retained readiness");

        drop(published);
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn session_readiness_withholds_evidence_from_other_identities() {
        let (caller, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        serve(
            std::iter::once(Ok(caller)),
            "test",
            b"ready\n",
            None,
            SocketPolicy::HumanSession,
        );
        let mut answer = String::new();
        peer.read_to_string(&mut answer).unwrap();
        let uid = crate::session::process_uid().unwrap();
        assert_eq!(answer, if uid == 1000 { "ready\n" } else { "" });
    }

    /// The name is what an operator reading `ps -T` sees, so it has to reach
    /// the KERNEL rather than just the builder — dropping the `.name(...)`
    /// call leaves everything else here green. Bounded and polled because std
    /// names the thread from inside it: `publish` can return first.
    #[test]
    fn the_listener_thread_carries_the_name_it_was_published_under() {
        let directory = scratch("named");
        let path = directory.join("ready");
        let published = publish(&path, "named-ready", Vec::new()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut named = false;
        while !named && std::time::Instant::now() < deadline {
            for task in fs::read_dir("/proc/self/task").unwrap() {
                let comm = task.unwrap().path().join("comm");
                named |=
                    fs::read_to_string(&comm).is_ok_and(|name| name.trim_end() == "named-ready");
            }
            if !named {
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(named, "the readiness listener is running unnamed");
        drop(published);
        fs::remove_dir(&directory).unwrap();
    }

    /// The demo's answer is the empty one. Nothing about `socket::publish`
    /// makes that true — it is the demo's own call — and a non-empty answer
    /// there would leave every test here green while the demo started
    /// replying to a probe that reads nothing.
    #[test]
    fn the_demo_publishes_an_answer_of_no_bytes() {
        let client = include_str!("client.rs");
        assert!(
            client
                .contains(r#"socket::publish(&options.ready_socket, "ui-demo-ready", Vec::new())"#),
            "the demo's readiness call is not the empty answer"
        );
    }
}
