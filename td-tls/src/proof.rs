//! The two proofs a connection rests on. Each type is made only here, by the
//! check it stands for, and is spent by the step after it, so a handshake that
//! leaves one out does not compile.
//!
//! A server that asks its client for nothing says so by `unasked`, once.
use super::message::{certificate_verify, Certificates};
use super::message_tls12::ServerKeyExchange;
use super::prf::MasterSecret;
use super::record::Opener;
use super::schedule::Digest;
use super::signature::{self, Side};
use super::suite::{Signer, Version};
use super::Error;
use td_primitives::ct;
use td_x509::{Anchor, Chain, ServerName, VerifiedLeaf};

/// What a peer's certificates are judged by.
#[derive(Clone, Copy)]
pub struct Trust<'a> {
    pub anchors: &'a [Anchor<'a>],
    /// Seconds since 1970.
    pub now: u64,
}

/// The peer holds the key of a certificate valid for it: a server's for the
/// name asked for, a client's from an authority the server names.
pub(crate) struct Authenticated(());

impl Authenticated {
    /// From the Certificate message's body, the CertificateVerify's, and the
    /// transcript through the first.
    pub(crate) fn server(
        trust: &Trust<'_>,
        name: &ServerName<'_>,
        certificate: &[u8],
        verify: &[u8],
        transcript: &Digest,
    ) -> Result<Self, Error> {
        let chain = Chain::parse(Certificates::parse(certificate, Version::Tls13)?)?;
        let leaf = chain.verify_server(trust.anchors, name, trust.now)?;
        Self::signed(leaf, Side::Server, verify, transcript)
    }

    /// Whose certificate it is stays the caller's question.
    pub(crate) fn client(
        trust: &Trust<'_>,
        certificate: &[u8],
        verify: &[u8],
        transcript: &Digest,
    ) -> Result<Self, Error> {
        let chain = Chain::parse(Certificates::parse(certificate, Version::Tls13)?)?;
        let leaf = chain.verify_client(trust.anchors, trust.now)?;
        Self::signed(leaf, Side::Client, verify, transcript)
    }

    /// A client that nobody asked who it is.
    pub(crate) fn unasked() -> Self {
        Self(())
    }

    /// A TLS 1.2 server, which signs its share of the key exchange and both
    /// randoms rather than a transcript. `signer` is its suite's.
    pub(crate) fn exchanged(
        trust: &Trust<'_>,
        name: &ServerName<'_>,
        certificate: &[u8],
        signer: Signer,
        randoms: [&[u8; 32]; 2],
        exchange: &ServerKeyExchange<'_>,
    ) -> Result<Self, Error> {
        let chain = Chain::parse(Certificates::parse(certificate, Version::Tls12)?)?;
        let leaf = chain.verify_server(trust.anchors, name, trust.now)?;
        signature::verify_exchange(leaf.public_key(), signer, randoms, exchange)?;
        Ok(Self(()))
    }

    fn signed(
        leaf: VerifiedLeaf<'_>,
        side: Side,
        verify: &[u8],
        transcript: &Digest,
    ) -> Result<Self, Error> {
        let (scheme, signature) = certificate_verify(verify)?;
        let key = leaf.public_key();
        signature::verify(key, side, scheme, transcript.as_bytes(), signature)?;
        Ok(Self(()))
    }
}

/// An authenticated peer saw the same handshake this side did.
pub(crate) struct Confirmed(());

impl Confirmed {
    /// From the keys the peer's records open under, the transcript before its
    /// Finished, and that message's body.
    pub(crate) fn new(
        _peer: Authenticated,
        opener: &Opener,
        transcript: &Digest,
        body: &[u8],
    ) -> Result<Self, Error> {
        Self::equal(opener.finished(transcript)?.as_bytes(), body)
    }

    /// The same in TLS 1.2, where `side` is the peer's.
    pub(crate) fn tls12(
        _peer: Authenticated,
        master: &MasterSecret,
        side: Side,
        transcript: &Digest,
        body: &[u8],
    ) -> Result<Self, Error> {
        Self::equal(&master.finished(side, transcript), body)
    }

    fn equal(expected: &[u8], body: &[u8]) -> Result<Self, Error> {
        if body.len() != expected.len() {
            Err(Error::Decode)
        } else if ct::eq(expected, body) {
            Ok(Self(()))
        } else {
            Err(Error::Finished)
        }
    }
}
