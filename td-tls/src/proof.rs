//! The two proofs a connection rests on. Each type is made only here, by the
//! check it stands for, and is spent by the step after it, so a handshake that
//! leaves one out does not compile.
use super::message::{certificate_verify, Certificates};
use super::record::Opener;
use super::schedule::Digest;
use super::signature::verify_server;
use super::Error;
use td_primitives::ct;
use td_x509::{Anchor, Chain, ServerName};

/// What a client judges a server's certificates by.
#[derive(Clone, Copy)]
pub struct Trust<'a> {
    pub anchors: &'a [Anchor<'a>],
    /// Seconds since 1970.
    pub now: u64,
}

/// The server holds the key of a certificate valid for the name asked for.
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
        let chain = Chain::parse(Certificates::parse(certificate)?)?;
        let leaf = chain.verify_server(trust.anchors, name, trust.now)?;
        let (scheme, signature) = certificate_verify(verify)?;
        verify_server(leaf.public_key(), scheme, transcript.as_bytes(), signature)?;
        Ok(Self(()))
    }
}

/// An authenticated server saw the same handshake this side did.
pub(crate) struct Confirmed(());

impl Confirmed {
    /// From the keys the peer's records open under, the transcript before its
    /// Finished, and that message's body.
    pub(crate) fn new(
        _server: Authenticated,
        opener: &Opener,
        transcript: &Digest,
        body: &[u8],
    ) -> Result<Self, Error> {
        if ct::eq(opener.finished(transcript)?.as_bytes(), body) {
            Ok(Self(()))
        } else {
            Err(Error::Finished)
        }
    }
}
