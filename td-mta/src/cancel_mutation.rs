//! Digest of a cancellation asked for by a client. The relay has its own.
use crate::{
    ids::{SubmissionCancelId, SubmissionId},
    mutation::Context,
};
use td_crypto::{Crypto, Digest, Provider};

pub(crate) fn digest(
    context: &Context<'_>,
    submission: SubmissionId,
    operation: SubmissionCancelId,
    expected: Option<u64>,
) -> Result<[u8; 32], td_crypto::Error> {
    let mut hash = Provider.sha256()?;
    for field in [
        b"td-mta frontend cancel v1".as_slice(),
        context.epoch.as_bytes().as_slice(),
        context.account.as_bytes().as_slice(),
        context.profile.as_bytes(),
        context.selected.version.as_bytes().as_slice(),
        &context.selected.generation.to_be_bytes(),
        context.device.as_bytes().as_slice(),
        submission.as_bytes().as_slice(),
        operation.as_bytes().as_slice(),
    ] {
        hash.update(&(field.len() as u64).to_be_bytes())?;
        hash.update(field)?;
    }
    if let Some(sequence) = expected {
        hash.update(&sequence.to_be_bytes())?;
    }
    hash.finish()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn cancellation_digests_never_change() {
        let context = Context::sample();
        let submission = SubmissionId::from_bytes([6; 16]);
        let operation = SubmissionCancelId::from_bytes([7; 16]);
        for (expected, hex) in [
            (
                None,
                "b8c1a8452a5d1089594d31ba9fc9c00afc3478ffba70cfe9fa97fa9a7ae60010",
            ),
            (
                Some(0),
                "1ad801afd142d240c00b14888137ae48381414e1c3d100b52f59497fde8ac6a3",
            ),
            (
                Some(12),
                "b2f9727cb68f8a1ccbbfe722ea0fafb96ae06fca98838980193d964416976819",
            ),
        ] {
            let bytes = digest(&context, submission, operation, expected).unwrap();
            let mut encoded = [0; 64];
            crate::wire::hex(&bytes, &mut encoded).unwrap();
            assert_eq!(encoded.as_slice(), hex.as_bytes());
        }
    }
}
