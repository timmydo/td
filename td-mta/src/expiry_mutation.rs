//! The expiry operation binds one submission to its original relay lease.
use crate::ids::{AccountId, BootId, RouteClaimId, StoreEpoch, SubmissionExpiryId, SubmissionId};
use td_crypto::{Crypto, Digest, Provider};

pub(crate) struct Identity {
    pub epoch: StoreEpoch,
    pub account: AccountId,
    pub claim: RouteClaimId,
    pub boot: BootId,
    pub generation: u64,
    pub submission: SubmissionId,
    pub operation: SubmissionExpiryId,
}
impl Identity {
    pub(crate) fn digest(&self) -> Option<[u8; 32]> {
        let mut hash = Provider.sha256().ok()?;
        for field in [
            b"td-mta queue expiry v1".as_slice(),
            self.epoch.as_bytes().as_slice(),
            self.account.as_bytes(),
            self.claim.as_bytes(),
            self.boot.as_bytes(),
            &self.generation.to_be_bytes(),
            self.submission.as_bytes(),
            self.operation.as_bytes(),
        ] {
            hash.update(&(field.len() as u64).to_be_bytes()).ok()?;
            hash.update(field).ok()?;
        }
        hash.finish().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expiry_identity_preserves_the_operation_and_original_lease() {
        let identity = Identity {
            epoch: StoreEpoch::from_bytes([1; 16]),
            account: AccountId::from_bytes([2; 16]),
            claim: RouteClaimId::from_bytes([3; 16]),
            boot: BootId::from_bytes([4; 16]),
            generation: 5,
            submission: SubmissionId::from_bytes([6; 16]),
            operation: SubmissionExpiryId::from_bytes([7; 16]),
        };
        assert_eq!(
            identity.digest(),
            Some([
                191, 37, 57, 241, 78, 236, 115, 83, 88, 218, 220, 77, 43, 206, 99, 134, 170, 200,
                212, 9, 250, 208, 253, 70, 208, 116, 254, 246, 29, 88, 225, 20
            ])
        );
    }
}
