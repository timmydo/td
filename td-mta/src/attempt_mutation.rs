//! Immutable identity of a fresh or retry dispatch, including the lease.
use crate::ids::{AccountId, AttemptId, BootId, RouteClaimId, StoreEpoch, SubmissionId};
use td_crypto::{Crypto, Digest, Provider};

pub(crate) struct Identity {
    pub epoch: StoreEpoch,
    pub account: AccountId,
    pub operation: RouteClaimId,
    pub boot: BootId,
    pub generation: u64,
    pub submission: SubmissionId,
    pub attempt: AttemptId,
    pub retry: bool,
}
impl Identity {
    pub(crate) fn digest(&self) -> Option<[u8; 32]> {
        let mut hash = Provider.sha256().ok()?;
        for field in [
            if self.retry {
                b"td-mta retry dispatch v1".as_slice()
            } else {
                b"td-mta first dispatch v1".as_slice()
            },
            self.epoch.as_bytes().as_slice(),
            self.account.as_bytes(),
            self.operation.as_bytes(),
            self.boot.as_bytes(),
            &self.generation.to_be_bytes(),
            self.submission.as_bytes(),
            self.attempt.as_bytes(),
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
    fn dispatch_identity_preserves_lease_and_mode() {
        let mut id = Identity {
            epoch: StoreEpoch::from_bytes([1; 16]),
            account: AccountId::from_bytes([2; 16]),
            operation: RouteClaimId::from_bytes([3; 16]),
            boot: BootId::from_bytes([4; 16]),
            generation: 5,
            submission: SubmissionId::from_bytes([6; 16]),
            attempt: AttemptId::from_bytes([7; 16]),
            retry: false,
        };
        assert_eq!(
            id.digest(),
            Some([
                0x51, 0x3b, 0xbc, 0x08, 0x37, 0xc3, 0x0b, 0xd4, 0xd0, 0x73, 0x9e, 0x29, 0x87, 0xe8,
                0x49, 0x1a, 0x0c, 0x68, 0x1e, 0x07, 0xb9, 0x0e, 0xb0, 0xbf, 0x27, 0x9e, 0xd2, 0xac,
                0xa9, 0x53, 0xa6, 0x6d
            ])
        );
        id.retry = true;
        assert_eq!(
            id.digest(),
            Some([
                0x95, 0x78, 0x15, 0x1e, 0xda, 0x0d, 0xed, 0x4d, 0xf9, 0x60, 0x00, 0xd7, 0xb3, 0xb2,
                0x2e, 0x48, 0xad, 0xbc, 0xc7, 0x8b, 0x05, 0x67, 0x07, 0x3a, 0x46, 0x00, 0xa2, 0x93,
                0x15, 0x95, 0x4d, 0x40
            ])
        );
    }
}
