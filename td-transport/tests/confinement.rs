#![cfg(test)]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

use std::path::Path;
#[path = "support/confinement.rs"]
mod confinement;
use confinement::{fingerprint, words};

fn readiness_users(relative: &str, source: &str) {
    let compact: String = source.split_whitespace().collect();
    let uses = match relative {
        "src/lib.rs" => {
            assert!(source.contains("pub mod readiness_sys;"));
            assert!(source.contains("#![deny(unsafe_code)]"));
            1
        }
        "src/transport.rs" => {
            assert!(compact.contains(".map(Connected::tcp)"));
            assert!(compact.contains(
                "readiness_sys::wait(self.connected()?,Interest{read:true,write:false,},until,)"
            ));
            3
        }
        "src/unix_transport.rs" => {
            assert!(compact.contains(".map(Connected::unix)"));
            1
        }
        "src/tls_io.rs" => {
            assert!(compact.contains("fnsocket(&self)->Result<crate::readiness_sys::Connected<'_>,Error>{self.transport.connected()}"));
            1
        }
        "src/network_wake.rs" => {
            for expected in [
                "let(tx,socket)=UnixStream::pair()?;",
                "*sender=Some(tx);",
                "Ok(Receiver{owner:self,socket,})",
                "crate::readiness_sys::PollSet::new(&self.socket)",
            ] {
                assert!(compact.contains(expected), "{relative}: {expected}");
            }
            assert!(!compact.contains("pubsocket:UnixStream"));
            2
        }
        "src/listen.rs" => {
            for expected in [
                "Self::Direct(s)=>set.add_tcp_listener(s)",
                "Self::Routed(s)=>set.add_unix_listener(s)",
                "Self::Direct(s)=>Connected::tcp(s)",
                "Self::Routed(s)=>Connected::unix(s)",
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
        if relative == "tests/confinement.rs" {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        readiness_users(relative, &source);
        if relative == "src/readiness_sys.rs" {
            assert_eq!(words(&source, "unsafe"), 2);
            assert_eq!(source.matches("#[allow(unsafe_code)]").count(), 1);
            assert_eq!(source.matches("std::arch::asm!").count(), 2);
            fingerprint(
                &source,
                "8860c74405f3047c589d1c13069bd76b278a486d38d4438afb2dfa5f2e698960",
            );
        } else {
            assert_eq!(words(&source, "unsafe"), 0, "{relative}");
            assert!(!source.contains("allow(unsafe_code"), "{relative}");
            assert!(!source.contains("global_allocator"), "{relative}");
        }
    }
}

#[test]
fn only_borrowed_socket_readiness_reaches_ppoll() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    scan(root, &root.join("src"));
    scan(root, &root.join("tests"));
}
