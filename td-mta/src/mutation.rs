//! What every JMAP change receipt binds: store, account, configuration, device.
//! Stored receipts hold these digests, so their domain strings and field order
//! never change.
use crate::{
    config::profile::Roles,
    ids::{AccountId, DeviceId, StoreEpoch},
    postgres_selection::Selection,
};
use td_crypto::Digest;
pub(crate) struct Context<'a> {
    pub epoch: StoreEpoch,
    pub account: AccountId,
    pub selected: Selection,
    pub roles: Roles,
    pub profile: &'a str,
    pub device: DeviceId,
}
impl Context<'_> {
    pub(crate) fn batch_header(
        &self,
        hash: &mut impl Digest,
        expected: Option<u64>,
        count: usize,
    ) -> Result<(), td_crypto::Error> {
        let selected = self.selected;
        for part in [
            self.epoch.as_bytes().as_slice(),
            self.account.as_bytes().as_slice(),
            &selected.generation.to_be_bytes(),
            selected.version.as_bytes().as_slice(),
            self.device.as_bytes().as_slice(),
            &[u8::from(expected.is_some()), self.roles.bits()],
            &expected.unwrap_or(0).to_be_bytes(),
            &(self.profile.len() as u64).to_be_bytes(),
            self.profile.as_bytes(),
            &(count as u64).to_be_bytes(),
        ] {
            hash.update(part)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
impl Context<'static> {
    /// The values behind the digests that the tests of each change pin.
    pub(crate) fn sample() -> Self {
        Self {
            epoch: StoreEpoch::from_bytes([1; 16]),
            account: AccountId::from_bytes([2; 16]),
            selected: Selection {
                generation: 3,
                version: crate::ids::ConfigurationVersion::from_bytes([4; 16]),
            },
            roles: Roles::from_bits(Roles::JMAP).unwrap(),
            profile: "frontend",
            device: DeviceId::from_bytes([5; 16]),
        }
    }
}
