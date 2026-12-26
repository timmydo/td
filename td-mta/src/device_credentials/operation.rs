//! Creating and revoking a device: what is prepared, kept and proved, apart
//! from the store that records it.
use crate::{
    device_credentials::{
        self, Credential, DeviceError as Error, DevicePassword, DEVICE_LABEL_BYTES,
    },
    ids::{AccountId, DeviceId, DeviceOperationId, StoreEpoch},
};
use td_crypto::{Crypto, Digest, Entropy, Provider, SystemEntropy};

pub(crate) type Label = td_alloc::SmallText<DEVICE_LABEL_BYTES>;

/// Retain before publication, including after an uncertain response. The
/// password is intentionally neither Debug nor Clone and is never sent to the store.
pub struct Creation {
    pub(crate) epoch: StoreEpoch,
    pub(crate) credential: Credential,
    password: DevicePassword,
    pub(crate) label: Label,
    pub(crate) created: i64,
    pub(crate) digest: [u8; 32],
}
impl Creation {
    pub fn device_id(&self) -> DeviceId {
        self.credential.id
    }
    pub fn password(&self) -> &[u8] {
        self.password.expose()
    }
}

/// Prepare once: keeping this value keeps the creation's identity and digest
/// when its outcome is unknown. This does not contact the store.
pub fn prepare_creation(
    epoch: StoreEpoch,
    account: AccountId,
    label: &str,
    created_ms: u64,
) -> Result<Creation, Error> {
    device_credentials::valid_label(label).map_err(|_| Error::Invalid)?;
    let created = i64::try_from(created_ms).map_err(|_| Error::Invalid)?;
    let mut entropy = SystemEntropy::try_new().map_err(|_| Error::Unavailable)?;
    let (credential, password) =
        device_credentials::generate(account, &mut entropy).map_err(|_| Error::Unavailable)?;
    let digest = hash(&[
        b"td-mta device creation v1\0",
        epoch.as_bytes(),
        account.as_bytes(),
        credential.id.as_bytes(),
        &credential.salt,
        &credential.verifier,
        &created.to_be_bytes(),
        label.as_bytes(),
    ])?;
    Ok(Creation {
        epoch,
        credential,
        password,
        label: Label::copy(label).ok_or(Error::Invalid)?,
        created,
        digest,
    })
}

/// Contains only public operation metadata and its request digest.
#[derive(Clone, Copy)]
pub struct Revocation {
    pub(crate) epoch: StoreEpoch,
    pub(crate) id: DeviceOperationId,
    pub(crate) digest: [u8; 32],
}
pub fn prepare_revocation(
    epoch: StoreEpoch,
    account: AccountId,
    device: DeviceId,
    revoked_ms: u64,
) -> Result<Revocation, Error> {
    let revoked = i64::try_from(revoked_ms).map_err(|_| Error::Invalid)?;
    let mut id = [0; 16];
    SystemEntropy::try_new()
        .and_then(|mut entropy| entropy.fill(&mut id))
        .map_err(|_| Error::Unavailable)?;
    let id = DeviceOperationId::from_bytes(id);
    let digest = hash(&[
        b"td-mta device revocation v1\0",
        epoch.as_bytes(),
        account.as_bytes(),
        device.as_bytes(),
        id.as_bytes(),
        &revoked.to_be_bytes(),
    ])?;
    Ok(Revocation { epoch, id, digest })
}

fn hash(parts: &[&[u8]]) -> Result<[u8; 32], Error> {
    let mut hash = Provider.sha256().map_err(|_| Error::Unavailable)?;
    for part in parts {
        hash.update(part).map_err(|_| Error::Unavailable)?;
    }
    hash.finish().map_err(|_| Error::Unavailable)
}

/// Bind stream continuations to the exact credential first presented.
pub(crate) fn event_stamp(
    principal: crate::http_auth::Principal,
    credential: crate::http_auth::EventCredential<super::Presented>,
    row: ([u8; 32], [u8; 32], bool),
) -> Result<Option<[u8; 32]>, Error> {
    use crate::http_auth::EventCredential;
    let (salt, verifier, active) = row;
    let stamp = hash(&[
        b"td-mta event credential v1",
        principal.account.as_bytes(),
        principal.device.as_bytes(),
        &salt,
        &verifier,
    ])?;
    let matched = match credential {
        EventCredential::Password(presented) => {
            presented.id() == principal.device
                && presented.matches(principal.account, &salt, &verifier)?
        }
        EventCredential::Continued(expected) => Provider.equal_digest(&stamp, &expected),
    };
    Ok((active && matched).then_some(stamp))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used)]
    fn preparation_keeps_a_full_utf8_label_and_refuses_bad_inputs() {
        let epoch = StoreEpoch::from_bytes([1; 16]);
        let account = AccountId::from_bytes([2; 16]);
        let limit = "α".repeat(DEVICE_LABEL_BYTES / 2);
        let request = prepare_creation(epoch, account, &limit, i64::MAX as u64).unwrap();
        assert_eq!(request.label.as_str(), limit);
        assert_eq!(request.created, i64::MAX);
        let presented = device_credentials::Presented::parse(request.password()).unwrap();
        assert_eq!(presented.id(), request.device_id());
        assert!(presented
            .matches(
                account,
                &request.credential.salt,
                &request.credential.verifier
            )
            .unwrap());
        for (label, time) in [
            ("", 1),
            ("bad\nlabel", 1),
            (&format!("{limit}x"), 1),
            ("ok", i64::MAX as u64 + 1),
        ] {
            assert_eq!(
                prepare_creation(epoch, account, label, time).err(),
                Some(Error::Invalid)
            );
        }
        assert_eq!(
            prepare_revocation(epoch, account, request.device_id(), u64::MAX).err(),
            Some(Error::Invalid)
        );
    }
}
