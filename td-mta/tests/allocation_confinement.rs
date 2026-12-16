#![cfg(test)]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::Path;
use td_crypto::Digest;

fn words(source: &str, word: &str) -> usize {
    source
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|token| *token == word)
        .count()
}

fn fingerprint(source: &str, expected: &str) {
    use std::fmt::Write;
    let mut digest = td_crypto::Sha256::try_new().unwrap();
    digest.update(source.as_bytes()).unwrap();
    let mut hex = String::new();
    for byte in digest.finish().unwrap() {
        write!(&mut hex, "{byte:02x}").unwrap();
    }
    assert_eq!(
        hex, expected,
        "review the full confined surface before repinning"
    );
}

fn readiness_users(relative: &str, source: &str) {
    let uses = match relative {
        "td-mta/src/lib.rs" => {
            assert!(source.contains("mod readiness_sys;"));
            1
        }
        "td-mta/src/transport.rs" => {
            let compact: String = source.split_whitespace().collect();
            assert!(compact.contains("readiness_sys::wait(Connected::Tcp(self.connected()?),Interest{read:true,write:false,},until,)"));
            2
        }
        "td-mta/src/network_wake.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "let(tx,socket)=UnixStream::pair()?;",
                "*sender=Some(tx);",
                "Ok(Receiver{owner:self,socket,})",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            0
        }
        "td-mta/src/https_gateway/tls.rs" => {
            let compact: String = source.split_whitespace().collect();
            assert!(compact.contains(
                "letsocket=self.tls.transport_ref().connected_socket().map_err(transport)?;"
            ));
            assert!(compact.contains("self.connected().map(Connected::Tcp)"));
            assert!(compact.contains("self.connected().map(Connected::Unix)"));
            assert!(compact.contains("readiness_sys::wait(socket,Interest{read:turn.read_blocked&&!turn.write_blocked,write:turn.write_blocked,}"));
            assert_eq!(words(source, "Connected"), 6);
            assert_eq!(words(source, "connected_socket"), 4);
            2
        }
        "td-mta/src/https_gateway.rs" => {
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
        "td-mta/src/https_gateway/listen.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "Self::Direct(s)=>set.add_tcp_listener(s)",
                "Self::Routed(s)=>set.add_unix_listener(s)",
                "Self::Direct(s)=>Connected::Tcp(s)",
                "Self::Routed(s)=>Connected::Unix(s)",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            for (token, count) in [
                ("PollSet", 2),
                ("Connected", 4),
                ("add_tcp_listener", 1),
                ("add_unix_listener", 1),
                ("add_connected", 0),
            ] {
                assert_eq!(words(source, token), count, "{relative}: {token}");
            }
            1
        }
        "td-mta/src/https_gateway/router.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "let(wake,_owner)=UnixStream::pair()?;",
                "PollSet::new(&wake)",
                "poll.add_tcp_listener(listener)",
                "poll.wait(Instant::now()+Duration::from_secs(1))",
                "wait_io(Connected::Tcp(source),true,",
                "wait_io(Connected::Tcp(client),true,",
                "wait_io(Connected::Unix(target),false,",
                "readiness_sys::wait(matchsocket{Connected::Tcp(s)=>Connected::Tcp(s),Connected::Unix(s)=>Connected::Unix(s),}",
            ] { assert!(compact.contains(expected),"{relative}: {expected}"); }
            for (token, count) in [
                ("PollSet", 2),
                ("Connected", 9),
                ("add_tcp_listener", 1),
                ("add_unix_listener", 0),
                ("add_connected", 0),
            ] {
                assert_eq!(words(source, token), count, "{relative}: {token}");
            }
            2
        }
        "td-mta/src/https_gateway/router/relay.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "let(wake,_owner)=UnixStream::pair()?;",
                "PollSet::new(&wake)",
                "poll.add_connected(Connected::Tcp(client),external)",
                "poll.add_connected(Connected::Unix(backend),internal)",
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
        "td-mta/src/acme/challenge.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "PollSet::new(&receiver.socket)",
                "listener.register(&mutpoll)",
                "poll.add_connected(slot.stream.connected(),",
                "slots:&[Option<Slot>;PEER_SLOTS]",
                "constPEER_SLOTS:usize=8;",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            for (token, count) in [
                ("PollSet", 2),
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
        "td-mta/src/smtp_receiving/wait.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "PollSet::new(&receiver.socket)",
                "Some(Connection::Plain(_,tcp))=>tcp.connected()?",
                "Some(Connection::Tls(_,tls))=>tls.socket()?",
                "poll.add_connected(Connected::Tcp(socket),",
                "poll.add_tcp_listener(&listener.socket)",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            for (token, count) in [
                ("PollSet", 2),
                ("Connected", 2),
                ("add_connected", 1),
                ("add_tcp_listener", 1),
                ("add_unix_listener", 0),
            ] {
                assert_eq!(words(source, token), count, "{relative}: {token}");
            }
            1
        }
        "td-mta/src/https/wait.rs" => {
            let compact: String = source.split_whitespace().collect();
            for expected in [
                "PollSet::new(&receiver.socket)",
                "(Some(Connection::Local(c)),None)=>Connected::Unix(c.connected()?)",
                "(Some(Connection::Tls(c)),None)=>Connected::Tcp(c.socket()?)",
                "(None,Some(socket))ifclient.phase==Phase::Hello=>Connected::Tcp(socket)",
                "poll.add_connected(socket,Interest{read,write})",
                "ListenerSocket::Tcp(l)=>poll.add_tcp_listener(l)",
                "ListenerSocket::Unix(l)=>poll.add_unix_listener(l.socket())",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            for (token, count) in [
                ("PollSet", 2),
                ("Connected", 4),
                ("add_connected", 1),
                ("add_tcp_listener", 1),
                ("add_unix_listener", 1),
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
        if relative == "td-mta/tests/allocation_confinement.rs" {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        readiness_users(relative, &source);
        if relative == "td-mta/src/readiness_sys.rs" {
            assert_eq!(words(&source, "unsafe"), 2);
            assert_eq!(source.matches("#[allow(unsafe_code)]").count(), 1);
            assert_eq!(source.matches("std::arch::asm!").count(), 2);
            fingerprint(
                &source,
                "84f65d033def19485eae2b4b51625639cd0387614b0c0a0834aaf7eed3846693",
            );
        } else if relative == "td-mta/src/signal_sys.rs" {
            assert_eq!(words(&source, "unsafe"), 2);
            assert_eq!(source.matches("#[allow(unsafe_code)]").count(), 1);
            assert_eq!(source.matches("std::arch::asm!").count(), 2);
            fingerprint(
                &source,
                "f7e46e8ad468ae532adc78bb332ddb5d71bc6b1daee69f2392ac39054c0562bc",
            );
        } else if relative == "td-mta/src/bin/td-mta-deploy/isolation_path_sys.rs" {
            assert_eq!(words(&source, "unsafe"), 3);
            assert_eq!(source.matches("#[allow(unsafe_code)]").count(), 1);
            assert_eq!(source.matches("fn openat(").count(), 1);
            assert_eq!(source.matches("File::from_raw_fd(fd)").count(), 1);
            fingerprint(
                &source,
                "4882f995efc4ed3f923ac204288b6e1f2c89ec24685e2422b343fce619cf846a",
            );
        } else if relative == "td-mta/src/listener_sys.rs" {
            assert_eq!(words(&source, "unsafe"), 3);
            assert_eq!(source.matches("#[allow(unsafe_code)]").count(), 2);
            assert_eq!(source.matches("std::arch::asm!").count(), 2);
            assert_eq!(
                source.matches("OwnedFd::from_raw_fd(descriptor)").count(),
                1
            );
            fingerprint(
                &source,
                "5dea72319cd76c44f9f891886f5590ac2ffb85b983c58fb58e78d444a3031c7f",
            );
        } else if relative == "td-mta/tests/support/termination_sender.rs" {
            assert_eq!(words(&source, "unsafe"), 2);
            assert_eq!(source.matches("#[allow(unsafe_code)]").count(), 1);
            assert_eq!(source.matches("std::arch::asm!").count(), 2);
            fingerprint(
                &source,
                "3ca35f2e97d5ad7d7238ba8f18dd09d27a93d2cd0be72d50130e18ecd8d851c7",
            );
        } else if relative == "td-mta/tests/support/allocation_shim.rs" {
            assert_eq!(words(&source, "unsafe"), 9);
            assert_eq!(source.matches("#[allow(unsafe_code)]").count(), 1);
            assert_eq!(source.matches("#[global_allocator]").count(), 1);
            fingerprint(
                &source,
                "5e32cd6f5f5c9e32c073ef5cbbed1afe01e939fdc92c9f8e97c8b3566a09bf6b",
            );
        } else {
            assert_eq!(words(&source, "unsafe"), 0, "{relative}");
            assert!(!source.contains("allow(unsafe_code"), "{relative}");
            assert!(!source.contains("global_allocator"), "{relative}");
        }
        if relative == "td-mta/src/bin/td-mta-deploy/isolation_helper.rs" {
            assert_eq!(source.matches("mod path_sys;").count(), 1);
            assert_eq!(
                source
                    .matches("path_sys::directory(&current, normal_name(component)?)")
                    .count(),
                1
            );
            assert_eq!(source.matches("path_sys::journal(&directory)").count(), 1);
            assert_eq!(words(&source, "path_sys"), 3);
        } else {
            assert_eq!(words(&source, "path_sys"), 0, "{relative}");
        }
        match relative {
            "td-mta/src/main.rs" => {
                assert_eq!(source.matches("mod signal_sys;").count(), 1);
                assert_eq!(words(&source, "signal_sys"), 1);
            }
            "td-mta/src/bin/td-mta-deploy/main.rs" => {
                assert!(source.contains("#![deny(unsafe_code)]"));
                assert!(source.contains(r#"#[path = "../../signal_sys.rs"]"#));
                assert_eq!(source.matches("mod signal_sys;").count(), 1);
                assert_eq!(words(&source, "signal_sys"), 2);
            }
            "td-mta/src/bin/td-mta-deploy/common.rs" => {
                assert_eq!(source.matches("crate::signal_sys::block()").count(), 1);
                assert_eq!(source.matches("crate::signal_sys::requested()").count(), 1);
                assert_eq!(words(&source, "signal_sys"), 2);
            }
            "td-mta/src/serve.rs" => {
                assert_eq!(source.matches("super::signal_sys::block()").count(), 1);
                assert_eq!(source.matches("super::signal_sys::requested()").count(), 2);
                assert_eq!(words(&source, "signal_sys"), 3);
                assert!(
                    source.find("signal_sys::block()").unwrap()
                        < source.find("Endpoint::bind(").unwrap()
                );
                // The first randomness draw precedes the database and signals.
                let entropy = source.find("SystemEntropy::try_new()").unwrap();
                assert!(entropy < source.find("Loaded::open(").unwrap());
                assert!(entropy < source.find("signal_sys::block()").unwrap());
            }
            "td-mta/src/acme_command.rs" => {
                assert_eq!(source.matches("super::signal_sys::block()").count(), 1);
                assert_eq!(source.matches("super::signal_sys::requested()").count(), 1);
                assert_eq!(words(&source, "signal_sys"), 2);
                let entropy = source.find("SystemEntropy::try_new()").unwrap();
                assert!(entropy < source.find("let mut first_claim").unwrap());
                assert!(entropy < source.find("signal_sys::block()").unwrap());
            }
            "td-mta/src/postgres/replica/follow.rs" => {
                assert_eq!(source.matches("crate::signal_sys::block()").count(), 1);
                assert_eq!(source.matches("crate::signal_sys::requested()").count(), 1);
                assert_eq!(words(&source, "signal_sys"), 2);
                assert!(
                    source.find("signal_sys::block()").unwrap()
                        < source.find("while !stopped()?").unwrap()
                );
                let entropy = source.find("SystemEntropy::try_new()").unwrap();
                assert!(entropy < source.find("FileState::open_follow(").unwrap());
                assert!(entropy < source.find("signal_sys::block()").unwrap());
            }
            "td-mta/src/control.rs" => {
                assert_eq!(source.matches("super::signal_sys::requested()").count(), 1);
                assert_eq!(words(&source, "signal_sys"), 1);
            }
            _ => assert_eq!(words(&source, "signal_sys"), 0, "{relative}"),
        }
        match relative {
            "td-mta/src/main.rs" => {
                assert_eq!(source.matches("mod listener_sys;").count(), 1);
                assert_eq!(words(&source, "listener_sys"), 1);
            }
            "td-mta/src/serve.rs" => {
                assert_eq!(
                    source
                        .split_whitespace()
                        .collect::<String>()
                        .matches("super::listener_sys::bind(row.bind.tcp().ok_or_else(||config_failure(\"listeners\",\"tcp-required\"))?,)")
                        .count(),
                    2
                );
                assert_eq!(words(&source, "listener_sys"), 2);
                assert!(!source.contains("TcpListener::bind"));
            }
            _ => assert_eq!(words(&source, "listener_sys"), 0, "{relative}"),
        }
        if relative == "td-mta/tests/postgres_probe.rs" {
            assert_eq!(
                source
                    .matches("#[path = \"support/termination_sender.rs\"]\nmod termination_sender;")
                    .count(),
                1
            );
            assert_eq!(source.matches("#![deny(unsafe_code)]").count(), 1);
        } else if relative == "td-mta/tests/postgres_probe/serving.rs" {
            assert_eq!(words(&source, "termination_sender"), 1);
        } else if relative == "td-mta/tests/postgres_probe/replica_operator.rs" {
            assert_eq!(words(&source, "termination_sender"), 4);
            assert_eq!(source.matches("termination_sender::send(").count(), 2);
            assert_eq!(
                source
                    .matches("termination_sender::Signal::Terminate")
                    .count(),
                1
            );
            assert_eq!(
                source
                    .matches("termination_sender::Signal::Interrupt")
                    .count(),
                1
            );
        } else {
            assert_eq!(words(&source, "termination_sender"), 0, "{relative}");
        }
        if relative == "td-mta/tests/support/allocation_registry.rs" {
            fingerprint(
                &source,
                "a3fb5de818f0d5240fc32a3a915337412a915a698bae54e34fd86665bc507caf",
            );
        }
        if relative == "td-mta/tests/support/allocation_counter.rs" {
            fingerprint(
                &source,
                "14e2ef08d8dea85709f5d86e2a60e0b2e965903f5c001e9a46fa9bdecfe9e7d1",
            );
        }
        // No libc allocator interposition remains anywhere in the crate.
        for forbidden in ["__wrap_", "__real_"] {
            assert!(!source.contains(forbidden), "{relative}: {forbidden}");
        }
        if relative.starts_with("td-mta/src/") || relative.starts_with("td-mime/src/") {
            assert!(!source.contains("allocation_registry"), "{relative}");
        }
        if !matches!(
            relative,
            "td-mta/tests/rust_alloc_probe.rs"
                | "td-mta/tests/support/allocation_shim.rs"
                | "td-mta/tests/support/allocation_counter.rs"
        ) {
            for forbidden in [
                "allocation_shim",
                "allocation_counter",
                "rust_alloc_probe",
                "TD_MTA_ALLOCATION_COUNTERS",
            ] {
                assert!(!source.contains(forbidden), "{relative}: {forbidden}");
            }
        }
    }
}

#[test]
fn allocation_surface_is_separate_and_exact() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let library = include_str!("../src/lib.rs");
    assert_eq!(library.matches("#![deny(unsafe_code)]").count(), 1);
    assert_eq!(library.matches("mod readiness_sys;").count(), 1);
    assert_eq!(
        include_str!("../src/main.rs")
            .matches("#![deny(unsafe_code)]")
            .count(),
        1
    );
    let probe = include_str!("rust_alloc_probe.rs");
    assert_eq!(probe.matches("#![cfg(test)]").count(), 1);
    assert_eq!(probe.matches("#![deny(unsafe_code)]").count(), 1);
    assert_eq!(probe.matches("mod allocation_shim;").count(), 1);
    assert!(include_str!("../Cargo.toml")
        .contains("[[test]]\nname = \"rust_alloc_probe\"\nharness = false\n"));
    let repository = root.parent().unwrap();
    scan(repository, &root.join("src"));
    scan(repository, &root.join("tests"));
    let shared = repository.join("td-mime");
    assert_eq!(
        shared.strip_prefix(repository).unwrap(),
        Path::new("td-mime")
    );
    for directory in ["src", "tests", "tools", "examples"] {
        scan(repository, &shared.join(directory));
    }
}

#[test]
fn shared_sources_cannot_inherit_mail_allocation_exemptions() {
    let fixture = std::env::temp_dir().join(format!("td-mime-confinement-{}", std::process::id()));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(fixture.clone());
    let shared = fixture.join("td-mime/tests/support");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(
        shared.join("allocation_shim.rs"),
        include_str!("support/allocation_shim.rs"),
    )
    .unwrap();
    assert!(std::panic::catch_unwind(|| scan(&fixture, &shared)).is_err());
    std::fs::remove_file(shared.join("allocation_shim.rs")).unwrap();
    let source = fixture.join("td-mime/src");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("fixture.rs"), b"// allocation_registry\n").unwrap();
    assert!(std::panic::catch_unwind(|| scan(&fixture, &source)).is_err());
}
