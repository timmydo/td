//! What becomes of a pair, or a peer, that TLS refuses.
use super::*;
use crate::tls::{Installed, Keys};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, TcpStream},
    os::unix::fs::PermissionsExt,
};
use td_crypto::{Crypto, Provider};

#[path = "../../../td-transport/tests/support/tls_certificate_fixture.rs"]
mod certificate;

const NAME: &str = "localhost";

fn issue(state: &order::State) -> Vec<u8> {
    let key = Provider
        .load_p256_pem(state.certificate_key.as_bytes())
        .unwrap();
    let mut raw = [0; td_crypto::P256_PKCS8_CAPACITY];
    let length = Provider.generate_p256(&mut raw).unwrap();
    let root = Provider.load_p256(&raw[..length]).unwrap();
    let leaf = certificate::certificate_names(&key, &root, false, 2, &[NAME], false);
    certificate::pem("CERTIFICATE", &leaf)
}

/// One that was there at the start is replaced at once, and one that an order
/// brought a day later, over a restart too.
#[test]
fn another_pair_is_ordered_for_one_that_is_refused() {
    let dir = td_fs::TempDir::new("td-https-pair").unwrap();
    let private = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(dir.path(), private).unwrap();
    let path = dir.path().join("state");
    let settings = Settings {
        directory: "https://localhost/directory".into(),
        contact: "operator@example.test".into(),
        names: vec![NAME.into()],
    };
    let current = RwLock::new(Current {
        names: settings.names.clone(),
        token: String::new(),
        authorization: String::new(),
        expires: Instant::now(),
    });
    let alloc = td_alloc::Alloc::UNLIMITED;
    let other = order::State::initial().unwrap();
    let time = now().unwrap();
    for (issued, next) in [(false, time), (true, time + ANOTHER_MS)] {
        let mut state = order::State::initial().unwrap();
        let chain = issue(&state);
        state.expires_ms = time + 90 * ANOTHER_MS;
        state.next_ms = state.expires_ms;
        let mut account = Account::open(&path, &settings, &current, &alloc).unwrap();
        let pair = (&chain[..], other.certificate_key.as_bytes());
        account.save(&state, Some(pair)).unwrap();
        account.published = issued;
        let keys = Keys::new();
        assert!(!load(&keys, NAME, &mut account, &mut state, time).unwrap());
        assert_eq!((state.failures, state.next_ms), (1, next));
        drop(account);
        let mut account = Account::open(&path, &settings, &current, &alloc).unwrap();
        let mut state = account.resume().unwrap();
        assert_eq!((state.failures, state.next_ms), (1, next));
        // Found again after that restart, it moves nothing.
        assert!(!load(&keys, NAME, &mut account, &mut state, time + 1).unwrap());
        assert_eq!((state.failures, state.next_ms), (1, next));
    }
}

/// A peer that is refused is named, one that only leaves is not.
#[test]
fn a_refused_peer_is_named_and_one_that_leaves_is_not() {
    let state = order::State::initial().unwrap();
    let chain = issue(&state);
    let control = Control::default();
    let visit = |said: &[u8]| {
        let keys = Keys::new();
        let pair = (&chain[..], state.certificate_key.as_bytes());
        let installed = keys.install(NAME, pair, now().unwrap()).unwrap();
        assert!(matches!(installed, Installed::Yes));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (served, from) = listener.accept().unwrap();
        peer.write_all(said).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let io = TcpTransport::from_stream(served).unwrap();
        let application = Application::public(Path::new("/missing/socket"));
        let served = keys.serve((io, from.ip()), 443, NAME, application, &control);
        assert!(served.is_err());
        let _ = peer.read_to_end(&mut Vec::new());
        // None if it has been named already.
        keys.refused(from.ip())
    };
    // A whole record that opens no handshake.
    assert_eq!(visit(&[23, 3, 3, 0, 1, 0]), None);
    for left in [&b""[..], &[22, 3, 1], &[22, 3, 1, 0, 9, 1]] {
        assert_eq!(visit(left), Some(0));
    }
}
