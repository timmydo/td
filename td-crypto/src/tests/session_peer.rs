//! Sessions over td-tls with a peer that is written apart from it
//! (`scripted_peer`): TLS 1.2, client certificates, and what no td-tls sends.
use super::*;
use crate::scripted_peer::{Peer, Presented, Speaks, Suite};

impl End for Peer {
    fn drain(&mut self, output: &mut [u8]) -> Result<usize, TlsError> {
        Ok(Peer::drain(self, output))
    }

    fn give(&mut self, record: &[u8], _: bool) -> Result<bool, TlsError> {
        Peer::give(self, record);
        Ok(true)
    }

    fn open(&self) -> Option<TlsVersion> {
        Some(match Peer::open(self)? {
            Speaks::Tls12 => TlsVersion::V12,
            Speaks::Tls13 => TlsVersion::V13,
        })
    }

    fn write(&mut self, data: &[u8]) -> bool {
        Peer::write(self, data);
        true
    }

    fn read(&mut self, output: &mut [u8]) -> Option<usize> {
        Peer::read(self, output)
    }

    fn close(&mut self) {
        Peer::close(self);
    }
}

/// Those whose server signs with ECDSA.
pub(super) const SUITES: &[u16] = &[0x1301, 0x1302, 0x1303, 0xc02b, 0xc02c, 0xcca9];

pub(super) fn version(suite: Suite) -> TlsVersion {
    match suite.speaks() {
        Speaks::Tls12 => TlsVersion::V12,
        Speaks::Tls13 => TlsVersion::V13,
    }
}

/// A leaf for localhost under `authority`, and the root after it.
pub(super) fn presented(authority: &Authority) -> Presented {
    let (_, signing) = key();
    let leaf = f::make(&signing, &authority.key, &f::Parameters::new(false)).unwrap();
    Presented::new(vec![leaf, authority.root.clone()], signing.signer())
}

fn td_client(authority: &Authority) -> TlsSession {
    let config = authority.client(&Clock::new(), TlsProtocol::Smtp);
    TlsSession::client(config, "localhost").unwrap()
}

fn td_server(authority: &Authority) -> TlsSession {
    TlsSession::server(smtp(authority.localhost().identity(), &Clock::new())).unwrap()
}

/// td's client open with a server of the peer's.
fn open(suite: Suite) -> (TlsSession, Peer) {
    let authority = Authority::new();
    let mut client = td_client(&authority);
    let mut server = Peer::server(suite, presented(&authority));
    assert_eq!(connect(&mut client, &mut server), Ok(version(suite)));
    (client, server)
}

#[test]
fn each_suite_is_spoken_in_either_role() {
    let authority = Authority::new();
    for suite in SUITES.iter().map(|code| Suite::of(*code)) {
        println!("{suite:?}"); // Shown if it fails.
        let mut server = Peer::server(suite, presented(&authority));
        let mut client = td_client(&authority);
        assert_eq!(exchange(&mut client, &mut server), version(suite));
        println!("as the client");
        let mut client = Peer::client(suite, "localhost", None);
        let mut server = td_server(&authority);
        assert_eq!(exchange(&mut client, &mut server), version(suite));
        let info = server.status().handshake.unwrap();
        assert_eq!(info.peer, PeerEvidence::Unauthenticated);
    }
}

/// Four certificates of nearly 16 KiB, the last its own issuer.
#[test]
fn a_chain_of_nearly_64_kib_is_read() {
    let names: [&[u8]; 4] = [b"leaf", b"first", b"second", b"root"];
    for suite in [Suite::TLS12, Suite::TLS13] {
        let mut keys: Vec<_> = (0..4).map(|_| key().1).collect();
        let chain: Vec<_> = (0..4)
            .map(|index| {
                let issuer = (index + 1).min(3);
                let mut parameters = f::Parameters::new(index != 0);
                parameters.subject = names[index].to_vec();
                parameters.issuer = names[issuer].to_vec();
                let padding = f::extension(120, false, vec![0; 15_800]);
                parameters.extensions.push(padding);
                f::make(&keys[index], &keys[issuer], &parameters).unwrap()
            })
            .collect();
        let total: usize = chain.iter().map(Vec::len).sum();
        assert!((64_000..=65_000).contains(&total), "{total}");
        let authority = Authority {
            key: key().1,
            root: chain[3].clone(),
        };
        let presented = Presented::new(chain, keys.remove(0).signer());
        let mut server = Peer::server(suite, presented);
        let mut client = td_client(&authority);
        assert_eq!(exchange(&mut client, &mut server), version(suite));
    }
}

#[test]
fn a_ticket_that_nobody_asked_for_is_read_past() {
    let authority = Authority::new();
    for tickets in [&[16_000, 16_000][..], &[65_000]] {
        let server = Peer::server(Suite::TLS13, presented(&authority));
        exchange(
            &mut td_client(&authority),
            &mut server.with_tickets(tickets),
        );
    }
}

#[test]
fn a_client_follows_a_retry() {
    let authority = Authority::new();
    for code in [0x1301, 0x1302] {
        let server = Peer::server(Suite::of(code), presented(&authority));
        // Only the second share is of the group that a retry asks for.
        exchange(&mut td_client(&authority), &mut server.retrying());
    }
}

#[test]
fn a_key_update_is_answered_with_the_next_data() {
    let (mut client, mut server) = open(Suite::TLS13);
    server.renew();
    server.write(b"new keys");
    for record in records(&mut server) {
        assert!(client.give(&record, false).unwrap());
    }
    assert_eq!(client.status().ciphertext_pending, 0);
    let mut bytes = [0; 8];
    assert_eq!(client.read(&mut bytes), Some(8));
    assert_eq!(&bytes, b"new keys");
    for (text, sent) in [(b"first", 2), (b"again", 1)] {
        assert!(client.write(text));
        let wire = records(&mut client);
        assert_eq!(wire.len(), sent);
        wire.iter().for_each(|record| server.give(record));
        assert_eq!(server.updates, 1);
        let mut bytes = [0; 5];
        assert_eq!(server.read(&mut bytes), Some(5));
        assert_eq!(&bytes, text);
    }
}

#[test]
fn another_handshake_is_refused_once_and_the_session_goes_on() {
    let (mut client, mut server) = open(Suite::TLS12);
    // Behind what is not yet sent.
    assert!(client.write(b"pending"));
    server.ask_again();
    assert!(client.give(&records(&mut server).concat(), false).unwrap());
    for record in records(&mut client) {
        server.give(&record);
    }
    assert_eq!(server.refusals, 1);
    let mut bytes = [0; 7];
    assert_eq!(server.read(&mut bytes), Some(7));
    assert_eq!(&bytes, b"pending");
    server.write(b"go on");
    assert!(client.give(&records(&mut server).concat(), false).unwrap());
    let mut bytes = [0; 5];
    assert_eq!(client.read(&mut bytes), Some(5));
    assert_eq!(&bytes, b"go on");
    server.ask_again();
    let again = client.give(&records(&mut server).concat(), false);
    assert_eq!(again, Err(TlsError::Protocol));
    assert_failed(&mut client, TlsError::Protocol);
    // One that has said its last word says no more.
    let (mut client, mut server) = open(Suite::TLS12);
    client.close().unwrap();
    assert_eq!(records(&mut client).len(), 1);
    server.ask_again();
    assert!(client.give(&records(&mut server).concat(), false).unwrap());
    assert_eq!(client.status().ciphertext_pending, 0);
}

/// The refusal may be what wears the key out, and then the close follows it.
#[test]
fn a_refusal_that_wears_the_key_out_closes() {
    let (mut client, mut server) = open(Suite::TLS12);
    server.ask_again();
    let asked = records(&mut server).concat();
    let answered = client.run(|live, _| {
        live.input.clear();
        live.input.extend_from_slice(&asked);
        match live.state.take() {
            Some(State::Open(connection)) => live.open_step(connection, |_| true),
            _ => panic!("no open connection"),
        }
    });
    assert_eq!(answered, Ok(()));
    let status = client.status();
    assert!(status.write_closed && !status.write_ready && !status.read_closed);
    let [refusal, close] = records(&mut client).try_into().unwrap();
    server.give(&refusal);
    assert_eq!(server.refusals, 1);
    server.give(&close);
    assert_eq!(server.read(&mut [0; 9]), None);
}

#[test]
fn tls12_answers_a_close_at_once_or_fails() {
    let (mut client, mut server) = open(Suite::TLS12);
    server.close();
    let close = records(&mut server).concat();
    assert!(client.give(&close, false).unwrap());
    let status = client.status();
    assert!(status.read_closed && status.write_closed && status.ciphertext_pending > 0);
    assert_eq!(client.transport_eof(), Ok(()));
    for record in records(&mut client) {
        server.give(&record);
    }
    assert_eq!(server.read(&mut [0; 1]), None);
    assert_eq!(client.status().phase, TlsPhase::Closed);
    // The answer would come after what is not yet sent.
    for tail in [false, true] {
        let (mut client, mut server) = open(Suite::TLS12);
        assert!(client.write(b"pending"));
        if tail {
            records(&mut client);
        }
        server.close();
        let close = records(&mut server).concat();
        assert_eq!(client.give(&close, tail), Err(TlsError::Protocol));
        assert_failed(&mut client, TlsError::Protocol);
    }
    // A close of its own before, and only one is sent.
    let (mut client, mut server) = open(Suite::TLS12);
    client.close().unwrap();
    assert_eq!(records(&mut client).len(), 1);
    server.close();
    let close = records(&mut server).concat();
    assert!(client.give(&close, false).unwrap());
    assert_eq!(client.status().ciphertext_pending, 0);
    assert_eq!(client.status().phase, TlsPhase::Closed);
}

#[test]
fn a_client_certificate_is_judged_and_its_leaf_reported() {
    let authority = Authority::new();
    let certified = authority.localhost();
    for kind in [
        "valid",
        "missing",
        "foreign",
        "expired",
        "wrong-usage",
        "bad-signature",
        "another-key",
        "too-many",
        "oversized",
        "tls12",
    ] {
        let (_, mut signing) = key();
        let mut parameters = f::Parameters::new(false);
        if kind != "wrong-usage" {
            parameters.extensions[3] =
                f::extension(0x25, false, f::seq(&[f::oid(&[0x2b, 6, 1, 5, 5, 7, 3, 2])]));
        }
        if kind == "expired" {
            parameters.not_after = b"250201000000Z".to_vec();
        }
        if kind == "foreign" {
            parameters.issuer = b"foreign-root".to_vec();
        }
        if kind == "oversized" {
            let value = vec![0; td_x509::MAX_CERTIFICATE];
            parameters.extensions.push(f::extension(120, false, value));
        }
        let mut leaf = f::make(&signing, &authority.key, &parameters).unwrap();
        if kind == "bad-signature" {
            *leaf.last_mut().unwrap() ^= 1;
        }
        if kind == "another-key" {
            signing = key().1;
        }
        let mut expected = Sha256::try_new().unwrap();
        expected.update(&leaf).unwrap();
        let expected = expected.finish().unwrap();
        let mut chain = vec![leaf, authority.root.clone()];
        if kind == "too-many" {
            chain.extend((0..7).map(|_| authority.root.clone()));
        }
        let presented = (kind != "missing").then(|| Presented::new(chain, signing.signer()));
        let suite = match kind {
            "tls12" => Suite::TLS12,
            _ => Suite::TLS13,
        };
        let mut client = Peer::client(suite, "localhost", presented);
        let config = ServerConfig::new(
            &[certified.identity()],
            TlsProtocol::Smtp,
            IdentitySelection::MatchPresentName,
            Some(&authority.trust()),
            Clock::new().handle,
        );
        let mut server = TlsSession::server(Arc::new(config.unwrap())).unwrap();
        let result = connect(&mut client, &mut server);
        let error = match kind {
            // td-tls reads eight, and what follows is of no path.
            "valid" | "too-many" => {
                assert_eq!(result, Ok(TlsVersion::V13), "{kind}");
                let peer = server.status().handshake.unwrap().peer;
                assert_eq!(peer, PeerEvidence::VerifiedClientLeaf(expected));
                assert!(server.write(b"accepted"));
                continue;
            }
            "missing" => TlsError::Verification(V::Missing),
            "foreign" => TlsError::Verification(V::Untrusted),
            "expired" => TlsError::Verification(V::Expired),
            "wrong-usage" => TlsError::Verification(V::Usage),
            "bad-signature" | "another-key" => TlsError::Verification(V::Signature),
            "oversized" => TlsError::Capacity,
            _ => TlsError::Version,
        };
        assert_eq!(result, Err(error), "{kind}");
        assert_failed(&mut server, error);
    }
}
