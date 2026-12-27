//! Whether a password is one of an account's devices', as the store knows
//! them now.
use super::{
    service::Service,
    view::{credential, identity},
    RoleSocket,
};
use crate::{
    clock::RuntimeClock,
    device_credentials::{operation, Presented},
    http_auth::{Authenticator, EventCredential, EventObservation, Principal},
    ids::AccountId,
    ports::{Deadline, Error},
};
use td_crypto::SystemEntropy;
use td_mta_schema::{
    snapshot,
    write::{Role, Writer},
};

/// The HTTPS server uses this same `clock`.
pub struct SignIn<'a> {
    pub service: Service<'a>,
    /// The accounts that are served, and the name each signs in with.
    pub accounts: &'a [(&'a str, AccountId)],
    pub clock: &'a RuntimeClock,
}

impl SignIn<'_> {
    fn read<V>(
        &self,
        deadline: Deadline,
        read: impl FnOnce(&mut Writer<'_, RoleSocket>) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        let end = self.clock.deadline_instant(deadline)?;
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = self.service.connect(Role::Frontend, end, &mut entropy)?;
        self.service
            .read(&mut db, read)
            .map_err(|error| match error {
                // Another configuration is selected. The password may be right.
                Error::Forbidden => Error::Busy,
                error => error,
            })
    }
}

impl Authenticator for SignIn<'_> {
    fn authenticate(
        &self,
        username: &str,
        password: &[u8],
        deadline: Deadline,
    ) -> Result<Option<Principal>, Error> {
        let account = self.accounts.iter().find(|(name, _)| *name == username);
        let (Some((_, account)), Some(device)) = (account, Presented::parse(password)) else {
            return Ok(None);
        };
        let account = *account;
        let known = self.read(deadline, |db| super::view::admitted(db, account, &device))?;
        Ok(known.then_some(Principal {
            account,
            device: device.id(),
        }))
    }

    fn observe_events(
        &self,
        principal: Principal,
        given: EventCredential<&[u8]>,
        deadline: Deadline,
    ) -> Result<EventObservation, Error> {
        let served = |(_, account): &(&str, AccountId)| *account == principal.account;
        if !self.accounts.iter().any(served) {
            return Err(Error::Forbidden);
        }
        let presented = match given {
            EventCredential::Password(bytes) => {
                EventCredential::Password(Presented::parse(bytes).ok_or(Error::Forbidden)?)
            }
            EventCredential::Continued(stamp) => EventCredential::Continued(stamp),
        };
        self.read(deadline, |db| {
            let row = credential(db, principal.account, principal.device)?;
            let stamp = operation::event_stamp(principal, presented, row)
                .map_err(|_| snapshot::Error::Integrity)?;
            let Some(credential_stamp) = stamp else {
                return Ok(None);
            };
            Ok(Some(EventObservation {
                identity: identity(db, self.service.epoch, principal.account)?,
                credential_stamp,
            }))
        })?
        .ok_or(Error::Forbidden)
    }
}
