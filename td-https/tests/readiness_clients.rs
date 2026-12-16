//! Pin the socket types and wait sets used by HTTP consumers.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]
use std::path::Path;

#[path = "../../td-transport/tests/support/confinement.rs"]
mod confinement;
use confinement::words;

fn readiness_users(relative: &str, source: &str) {
    let uses = match relative {
        "td-https/src/tls.rs" => {
            let compact: String = source.split_whitespace().collect();
            assert!(compact.contains("letsocket=self.tls.socket().map_err(transport)?;"));
            assert!(compact.contains("readiness_sys::wait(socket,Interest{read:turn.read_blocked&&!turn.write_blocked,write:turn.write_blocked,}"));
            assert_eq!(words(source, "Connected"), 0);
            assert_eq!(words(source, "connected"), 0);
            2
        }
        "td-https/src/lib.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "let(wake,_owner)=UnixStream::pair()?;",
                "PollSet::new(&wake)",
                "listener.register(&mutpoll)",
                "poll.wait(Instant::now()+Duration::from_secs(1))",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            for (token, count) in [
                ("PollSet", 2),
                ("register", 1),
                ("add_tcp_listener", 0),
                ("add_unix_listener", 0),
                ("add_connected", 0),
            ] {
                assert_eq!(words(source, token), count, "{relative}: {token}");
            }
            1
        }
        "td-https/src/router.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "let(wake,_owner)=UnixStream::pair()?;",
                "PollSet::new(&wake)",
                "poll.add_tcp_listener(listener)",
                "poll.wait(Instant::now()+Duration::from_secs(1))",
                "wait_io(Connected::tcp(source),true,",
                "wait_io(Connected::tcp(client),true,",
                "wait_io(Connected::unix(target),false,",
                "readiness_sys::wait(socket,Interest{read,write:!read},",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            for (token, count) in [
                ("PollSet", 2),
                ("Connected", 5),
                ("add_tcp_listener", 1),
                ("add_unix_listener", 0),
                ("add_connected", 0),
            ] {
                assert_eq!(words(source, token), count, "{relative}: {token}");
            }
            2
        }
        "td-https/src/router/relay.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "let(wake,_owner)=UnixStream::pair()?;",
                "PollSet::new(&wake)",
                "poll.add_connected(Connected::tcp(client),external)",
                "poll.add_connected(Connected::unix(backend),internal)",
                "poll.wait(idle.min(Instant::now()+Duration::from_millis(250)))",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            for (token, count) in [
                ("PollSet", 2),
                ("Connected", 3),
                ("add_tcp_listener", 0),
                ("add_unix_listener", 0),
                ("add_connected", 2),
            ] {
                assert_eq!(words(source, token), count, "{relative}: {token}");
            }
            1
        }
        "td-acme/src/challenge.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "receiver.poll_set()",
                "listener.register(&mutpoll)",
                "poll.add_connected(slot.stream.connected(),",
                "slots:&[Option<Slot>;PEER_SLOTS]",
                "constPEER_SLOTS:usize=8;",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            for (token, count) in [
                ("PollSet", 0),
                ("Connected", 0),
                ("register", 1),
                ("add_connected", 1),
                ("add_tcp_listener", 0),
                ("add_unix_listener", 0),
            ] {
                assert_eq!(words(source, token), count, "{relative}: {token}");
            }
            1
        }
        _ => 0,
    };
    assert_eq!(words(source, "readiness_sys"), uses, "{relative}");
}

fn scan(root: &Path, path: &Path) {
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        assert!(!entry.file_type().unwrap().is_symlink());
        if path.is_dir() {
            scan(root, &path);
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap().to_str().unwrap();

        readiness_users(relative, &std::fs::read_to_string(&path).unwrap());
    }
}
#[test]
fn only_reviewed_http_consumers_use_readiness() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for name in ["td-http", "td-acme", "td-https"] {
        scan(repository, &repository.join(name).join("src"));
    }
}
