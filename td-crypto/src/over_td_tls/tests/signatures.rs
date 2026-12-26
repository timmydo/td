//! Handshakes signed by `independent_signers`, each scheme td-tls admits and
//! what must not pass as one. Only the signature is independent: the peer's
//! other arithmetic, and that of the certificates, is td-primitives'.
use super::*;
use crate::{
    independent_signers::{Corrupt, Hash, Key, Method},
    scripted_peer::{Peer, Presented, Suite},
};
use Corrupt::{First, No, Second};
use Hash::{Sha256 as H256, Sha384 as H384, Sha512 as H512};
use Key::{Ed25519, Rsa, P256, P384, P521};
use Method::{Ecdsa, Pkcs1, Pss, PssSalt};

// SignatureScheme's numbers (RFC 8446 4.2.3).
const PKCS1_SHA1: u16 = 0x0201;
const ECDSA_SHA1: u16 = 0x0203;
const PKCS1_SHA256: u16 = 0x0401;
const PKCS1_SHA384: u16 = 0x0501;
const PKCS1_SHA512: u16 = 0x0601;
const ECDSA_P256: u16 = 0x0403;
const ECDSA_P384: u16 = 0x0503;
const ECDSA_P521: u16 = 0x0603;
const PSS_SHA256: u16 = 0x0804;
const PSS_SHA384: u16 = 0x0805;
const PSS_SHA512: u16 = 0x0806;
const ED25519: u16 = 0x0807;
const ED448: u16 = 0x0808;

/// A key, the scheme its signature is said to be of, and how it is made.
type Plan = (Key, u16, Method);

const EC: &[Plan] = &[
    (P256, ECDSA_P256, Ecdsa(H256)),
    (P384, ECDSA_P384, Ecdsa(H384)),
    (P521, ECDSA_P521, Ecdsa(H512)),
    (Ed25519, ED25519, Method::Ed25519),
];
const RSA_PSS: &[Plan] = &[
    (Rsa, PSS_SHA256, Pss(H256)),
    (Rsa, PSS_SHA384, Pss(H384)),
    (Rsa, PSS_SHA512, Pss(H512)),
];
const RSA_PKCS1: &[Plan] = &[
    (Rsa, PKCS1_SHA256, Pkcs1(H256)),
    (Rsa, PKCS1_SHA384, Pkcs1(H384)),
    (Rsa, PKCS1_SHA512, Pkcs1(H512)),
];
const TLS13: &[u16] = &[0x1301, 0x1302, 0x1303];
const TLS12_ECDSA: &[u16] = &[0xc02b, 0xc02c, 0xcca9];
const TLS12_RSA: &[u16] = &[0xc02f, 0xc030, 0xcca8];

const BAD: TlsError = TlsError::Verification(V::Signature);
/// A scheme that was not offered, or not one of this key or suite.
const ILLEGAL: TlsError = TlsError::Protocol;

/// `plan`'s certificate for localhost, and its signatures, spoiled as said.
fn presented(authority: &Authority, plan: Plan, corrupt: Corrupt, usage: u8) -> Presented {
    let (key, scheme, method) = plan;
    let mut parameters = f::Parameters::new(false);
    parameters.extensions[3] = f::extension(
        0x25,
        false,
        f::seq(&[f::oid(&[0x2b, 6, 1, 5, 5, 7, 3, usage])]),
    );
    let sign = |body: &[u8]| authority.key.sign(body);
    let leaf = f::build(key.spki(), f::signature_algorithm(), &parameters, sign);
    Presented {
        chain: vec![leaf.unwrap()],
        scheme,
        sign: Box::new(move |message| key.sign(method, corrupt, message)),
    }
}

/// td's client with a server that signs by `plan`, and whether it offered the
/// scheme.
fn to_server(suite: u16, plan: Plan, corrupt: Corrupt) -> (Result<TlsVersion, TlsError>, bool) {
    let authority = Authority::new();
    let presented = presented(&authority, plan, corrupt, 1);
    let mut server = Peer::server(Suite::of(suite), presented);
    let config = authority.client(&Clock::new(), TlsProtocol::Smtp);
    let mut client = TlsSession::client(config, "localhost").unwrap();
    let result = connect(&mut client, &mut server);
    match result {
        Ok(_) => assert_eq!(
            client.status().handshake.unwrap().peer,
            PeerEvidence::VerifiedServerName
        ),
        Err(error) => assert_failed(&mut client, error),
    }
    (result, server.offered.contains(&plan.1))
}

/// td's server, which wants a certificate, with a client that proves its key
/// by `plan`, and whether it was asked for the scheme.
fn to_client(suite: u16, plan: Plan, corrupt: Corrupt) -> (Result<TlsVersion, TlsError>, bool) {
    let authority = Authority::new();
    let presented = presented(&authority, plan, corrupt, 2);
    let expected = H256.digest(&[&presented.chain[0]]).try_into().unwrap();
    let mut client = Peer::client(Suite::of(suite), "localhost", Some(presented));
    let config = ServerConfig::new(
        &[authority.localhost().identity()],
        TlsProtocol::Smtp,
        IdentitySelection::MatchPresentName,
        Some(&authority.trust()),
        Clock::new().handle,
    );
    let mut server = TlsSession::server(Arc::new(config.unwrap())).unwrap();
    let result = connect(&mut client, &mut server);
    match result {
        Ok(_) => assert_eq!(
            server.status().handshake.unwrap().peer,
            PeerEvidence::VerifiedClientLeaf(expected)
        ),
        Err(error) => assert_failed(&mut server, error),
    }
    (result, client.offered.contains(&plan.1))
}

#[test]
fn each_scheme_is_verified_of_a_server() {
    for (index, plan) in EC.iter().chain(RSA_PSS).enumerate() {
        let suite = TLS13[index % 3];
        let result = to_server(suite, *plan, No);
        assert_eq!(result, (Ok(TlsVersion::V13), true), "{plan:?}");
    }
    for (index, plan) in EC.iter().enumerate() {
        let result = to_server(TLS12_ECDSA[index % 3], *plan, No);
        assert_eq!(result, (Ok(TlsVersion::V12), true), "{plan:?}");
    }
    for plan in RSA_PKCS1.iter().chain(RSA_PSS) {
        for suite in TLS12_RSA {
            let result = to_server(*suite, *plan, No);
            assert_eq!(result, (Ok(TlsVersion::V12), true), "{plan:?}");
        }
    }
}

#[test]
fn each_scheme_is_verified_of_a_client() {
    for (index, plan) in EC.iter().chain(RSA_PSS).enumerate() {
        let suite = TLS13[index % 3];
        let result = to_client(suite, *plan, No);
        assert_eq!(result, (Ok(TlsVersion::V13), true), "{plan:?}");
    }
    // It asks for no certificate that would pass in the clear.
    let result = to_client(TLS12_ECDSA[0], EC[0], No);
    assert_eq!(result, (Err(TlsError::Protocol), false));
}

#[test]
fn a_spoiled_signature_is_refused() {
    for corrupt in [First, Second] {
        for (index, plan) in EC.iter().chain(RSA_PSS).enumerate() {
            let suite = TLS13[index % 3];
            assert_eq!(to_server(suite, *plan, corrupt).0, Err(BAD), "{plan:?}");
            assert_eq!(to_client(suite, *plan, corrupt).0, Err(BAD), "{plan:?}");
        }
        for (index, plan) in EC.iter().enumerate() {
            let suite = TLS12_ECDSA[index % 3];
            assert_eq!(to_server(suite, *plan, corrupt).0, Err(BAD), "{plan:?}");
        }
        for (index, plan) in RSA_PKCS1.iter().chain(RSA_PSS).enumerate() {
            let suite = TLS12_RSA[index % 3];
            assert_eq!(to_server(suite, *plan, corrupt).0, Err(BAD), "{plan:?}");
        }
    }
}

#[test]
fn tls13_binds_curve_hash_and_scheme() {
    for (plan, error) in [
        // A key on one curve said to be of another's scheme.
        ((P384, ECDSA_P256, Ecdsa(H256)), ILLEGAL),
        ((P256, ECDSA_P384, Ecdsa(H384)), ILLEGAL),
        ((P521, ECDSA_P256, Ecdsa(H256)), ILLEGAL),
        ((P521, ECDSA_P384, Ecdsa(H384)), ILLEGAL),
        ((P256, ECDSA_P521, Ecdsa(H512)), ILLEGAL),
        // The right curve and scheme over another hash.
        ((P256, ECDSA_P256, Ecdsa(H384)), BAD),
        ((Rsa, PSS_SHA256, Pss(H384)), BAD),
        // PKCS #1 v1.5's padding as PSS.
        ((Rsa, PSS_SHA256, Pkcs1(H256)), BAD),
        // A salt that is not as long as the hash.
        ((Rsa, PSS_SHA256, PssSalt(H256, 0)), BAD),
        ((Rsa, PSS_SHA384, PssSalt(H384, 49)), BAD),
        ((Rsa, PSS_SHA512, PssSalt(H512, 65)), BAD),
        // PKCS #1 v1.5, with which TLS 1.3 signs no handshake.
        (RSA_PKCS1[0], ILLEGAL),
        // The scheme of another kind of key.
        ((Ed25519, ECDSA_P256, Method::Ed25519), ILLEGAL),
        ((P256, ED25519, Ecdsa(H512)), ILLEGAL),
        ((P256, PSS_SHA256, Ecdsa(H256)), ILLEGAL),
        // Schemes that nobody offered.
        ((P256, ECDSA_SHA1, Ecdsa(H256)), ILLEGAL),
        ((Rsa, PKCS1_SHA1, Pkcs1(H256)), ILLEGAL),
        ((P256, ED448, Ecdsa(H256)), ILLEGAL),
    ] {
        assert_eq!(to_server(TLS13[0], plan, No).0, Err(error), "{plan:?}");
        assert_eq!(to_client(TLS13[0], plan, No).0, Err(error), "{plan:?}");
    }
}

/// TLS 1.2's ECDSA schemes name a hash and no curve.
#[test]
fn tls12_binds_the_hash_and_not_the_curve() {
    for plan in [
        (P384, ECDSA_P256, Ecdsa(H256)),
        (P256, ECDSA_P384, Ecdsa(H384)),
        (P521, ECDSA_P256, Ecdsa(H256)),
        (P384, ECDSA_P521, Ecdsa(H512)),
    ] {
        let result = to_server(TLS12_ECDSA[0], plan, No);
        assert_eq!(result, (Ok(TlsVersion::V12), true), "{plan:?}");
    }
    let (ecdsa, rsa) = (TLS12_ECDSA[0], TLS12_RSA[0]);
    for (suite, plan, error) in [
        (ecdsa, (P256, ECDSA_P256, Ecdsa(H384)), BAD),
        // RSA's hash and padding bind, and PSS's salt.
        (rsa, (Rsa, PKCS1_SHA256, Pkcs1(H384)), BAD),
        (rsa, (Rsa, PSS_SHA256, Pkcs1(H256)), BAD),
        (rsa, (Rsa, PKCS1_SHA256, Pss(H256)), BAD),
        (rsa, (Rsa, PSS_SHA512, PssSalt(H512, 0)), BAD),
        (rsa, (Rsa, PSS_SHA256, PssSalt(H256, 33)), BAD),
        // An RSA signature in a suite of ECDSA, and the reverse.
        (ecdsa, RSA_PKCS1[0], ILLEGAL),
        (rsa, EC[0], ILLEGAL),
        // A scheme of the suite's kind and not of the key's.
        (ecdsa, (P256, ED25519, Ecdsa(H512)), ILLEGAL),
        // Schemes that nobody offered.
        (ecdsa, (P256, ECDSA_SHA1, Ecdsa(H256)), ILLEGAL),
        (rsa, (Rsa, PKCS1_SHA1, Pkcs1(H256)), ILLEGAL),
    ] {
        assert_eq!(to_server(suite, plan, No).0, Err(error), "{plan:?}");
    }
}
