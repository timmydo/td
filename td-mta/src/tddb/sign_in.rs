//! Signing in to a smart host before the relay is told to use it.
use super::{
    owner::{complete, Failure},
    relay::{attempt::Smarthost, Failed, Host},
    service::Store,
    settings::{parse, prepare, Kind, Secret},
};
use crate::{
    clock::RuntimeClock, config::profile::Roles, machine::Machine, ports::Error,
    smtp_relay_connect::Stage, tls_admission::HandshakePool,
};
use std::sync::Arc;

/// Why the relay could not use a smart host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refused {
    /// Nobody would accept such a configuration, or such certificates.
    Configuration,
    /// The attempt could not be made here.
    Here(Error),
    At(Failed),
}
impl Refused {
    /// One word for what to look at.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Configuration => "configuration",
            Self::Here(_) => "local",
            Self::At(failed) => match failed.stage {
                Stage::Admission => "local",
                Stage::Resolve => "name",
                Stage::Dial => "unreachable",
                Stage::StartTls => "no-starttls",
                Stage::Handshake => "certificate",
                Stage::Ehlo => "protocol",
                Stage::Auth => "password",
            },
        }
    }
}

impl Store<'_> {
    /// Connect to the smart host of `text` and sign in as the relay will,
    /// with secrets that are not stored yet, and hang up. The store is not
    /// asked for anything: this can take minutes.
    pub fn sign_in(
        &self,
        text: &[u8],
        machine: &Machine,
        password: &[u8],
        authority: Option<&[u8]>,
    ) -> Result<(), Refused> {
        let budget = self.budget;
        let here = |error: Error| Refused::Here(error);
        let whole = complete(budget, text).map_err(|error| match error {
            Failure::Store(error) => here(error),
            _ => Refused::Configuration,
        })?;
        let loaded = parse(budget, &whole, machine).map_err(|_| Refused::Configuration)?;
        let roles = Roles::from_bits(Roles::RELAY).ok_or(here(Error::Invalid))?;
        let (resolved, policies) = prepare(budget, loaded, roles, None, &mut |_, kind| {
            let bytes = match kind {
                Kind::Password => Some(password),
                Kind::Authority => authority,
            };
            Secret::copy(budget, bytes.ok_or(Error::NotFound)?)
        })
        .map_err(|_| Refused::Configuration)?;
        let handshakes = HandshakePool::new(1).map_err(here)?;
        let clock = Arc::new(RuntimeClock::new());
        let mut host = Host::new(&resolved, &policies, &handshakes, clock, budget).map_err(here)?;
        if host.connect(&mut || Ok(())).is_ok() {
            return Ok(());
        }
        Err(host.failed().map_or(here(Error::Corrupt), Refused::At))
    }
}
