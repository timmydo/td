//! Creating and revoking a device: what is prepared, kept and proved, apart
//! from the store that records it.
use crate::{
    device_credentials::{
        self, Credential, DeviceError as Error, DevicePassword, DEVICE_LABEL_BYTES,
    },
    ids::{AccountId, DeviceId, DeviceOperationId, StoreEpoch},
};
use std::time::{Duration, Instant, SystemTime};
use td_crypto::{Crypto, Digest, Entropy, Provider, SystemEntropy};

pub(crate) type Label = td_alloc::SmallText<DEVICE_LABEL_BYTES>;

/// A Creation without a stored receipt is refused once this old. A retired row
/// was revoked after it was inserted, so its Creation is over 30 days old and
/// can never be published again.
pub const CREATION_LIFETIME: Duration = Duration::from_secs(24 * 3600);

/// When a Creation was prepared, on two clocks: the monotonic one misses
/// suspend and snapshot-restore, which the wall clock counts.
#[derive(Clone, Copy)]
struct Clocks {
    monotonic: Instant,
    wall: SystemTime,
}
impl Clocks {
    fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
        }
    }
}

/// Past `CREATION_LIFETIME` on either clock. A wall clock set backwards
/// leaves the monotonic bound.
fn stale(prepared: Clocks, now: Clocks) -> bool {
    now.monotonic.saturating_duration_since(prepared.monotonic) > CREATION_LIFETIME
        || now
            .wall
            .duration_since(prepared.wall)
            .is_ok_and(|age| age > CREATION_LIFETIME)
}

/// Retain before publication, including after an uncertain response. The
/// password is intentionally neither Debug nor Clone and is never sent to the store.
pub struct Creation {
    pub(crate) epoch: StoreEpoch,
    pub(crate) account: AccountId,
    pub(crate) credential: Credential,
    password: DevicePassword,
    pub(crate) label: Label,
    pub(crate) created: i64,
    pub(crate) digest: [u8; 32],
    prepared: Clocks,
}
impl Creation {
    pub(crate) fn stale(&self) -> bool {
        stale(self.prepared, Clocks::now())
    }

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
        b"td-mta PostgreSQL device creation v1\0",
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
        account,
        credential,
        password,
        label: Label::copy(label).ok_or(Error::Invalid)?,
        created,
        digest,
        prepared: Clocks::now(),
    })
}

/// Contains only public operation metadata and its request digest.
#[derive(Clone, Copy)]
pub struct Revocation {
    pub(crate) epoch: StoreEpoch,
    pub(crate) account: AccountId,
    pub(crate) device: DeviceId,
    pub(crate) id: DeviceOperationId,
    pub(crate) digest: [u8; 32],
}
impl Revocation {
    pub fn operation_id(&self) -> DeviceOperationId {
        self.id
    }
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
        b"td-mta PostgreSQL device revocation v1\0",
        epoch.as_bytes(),
        account.as_bytes(),
        device.as_bytes(),
        id.as_bytes(),
        &revoked.to_be_bytes(),
    ])?;
    Ok(Revocation {
        epoch,
        account,
        device,
        id,
        digest,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevocationOutcome {
    /// This exact retained operation has a durable receipt.
    Recorded,
    /// Another operation already revoked this device. This call wrote nothing.
    AlreadyRevoked,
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

    #[test]
    fn creations_go_stale_after_their_lifetime_on_either_clock() {
        let prepared = Clocks::now();
        let after = |monotonic: Duration, wall: Duration| Clocks {
            monotonic: prepared.monotonic + monotonic,
            wall: prepared.wall + wall,
        };
        let over = CREATION_LIFETIME + Duration::from_millis(1);
        let zero = Duration::ZERO;
        assert!(!stale(prepared, prepared));
        assert!(!stale(
            prepared,
            after(CREATION_LIFETIME, CREATION_LIFETIME)
        ));
        assert!(stale(prepared, after(over, zero)));
        // Suspend or snapshot-restore: only the wall clock moved on.
        assert!(stale(prepared, after(zero, over)));
        // A wall clock set backwards, or an earlier sample, stays fresh.
        let earlier = Clocks {
            monotonic: prepared.monotonic,
            wall: prepared.wall - Duration::from_secs(3600),
        };
        assert!(!stale(prepared, earlier));
        assert!(!stale(after(Duration::from_secs(1), zero), prepared));
    }
}
