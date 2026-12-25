//! Digest of one submission, including its envelope in order.
use crate::{
    ids::{BlobId, EmailId, IdentityId, SubmissionId, SubmissionOperationId, ThreadId},
    mutation::Context,
};
use td_crypto::{Crypto, Digest, Provider};

pub(crate) struct Identity {
    pub identity: IdentityId,
    pub email: EmailId,
    pub source_blob: BlobId,
    pub thread: ThreadId,
    pub source_length: u64,
    pub source_digest: [u8; 32],
    pub source_sequence: u64,
    pub operation: SubmissionOperationId,
    pub submission: SubmissionId,
    pub blob: BlobId,
    pub length: u64,
    pub body_digest: [u8; 32],
    pub expected: Option<u64>,
}
#[derive(Clone, Copy)]
pub(crate) struct Envelope<'a> {
    pub destination: &'a [u8; 32],
    pub route: &'a str,
    pub reverse_path: &'a str,
}

impl Identity {
    pub(crate) fn digest<'a, E: Copy>(
        &self,
        context: &Context<'a>,
        envelope: Envelope<'a>,
        recipients: impl ExactSizeIterator<Item = &'a str>,
        mut charge: impl FnMut(usize) -> Result<(), E>,
        crypto: E,
        capacity: E,
    ) -> Result<[u8; 32], E> {
        let mut hash = Provider.sha256().map_err(|_| crypto)?;
        for bytes in [
            b"td-mta PostgreSQL submission v2".as_slice(),
            context.epoch.as_bytes().as_slice(),
            context.account.as_bytes().as_slice(),
            &context.selected.generation.to_be_bytes(),
            context.selected.version.as_bytes().as_slice(),
            context.device.as_bytes().as_slice(),
            self.identity.as_bytes().as_slice(),
            self.email.as_bytes().as_slice(),
            self.source_blob.as_bytes().as_slice(),
            self.thread.as_bytes().as_slice(),
            &self.source_length.to_be_bytes(),
            &self.source_digest,
            &self.source_sequence.to_be_bytes(),
            self.operation.as_bytes().as_slice(),
            self.submission.as_bytes().as_slice(),
            self.blob.as_bytes().as_slice(),
            &self.length.to_be_bytes(),
            &self.body_digest,
            envelope.destination,
            &[u8::from(self.expected.is_some())],
            &self.expected.unwrap_or(0).to_be_bytes(),
            &(recipients.len() as u64).to_be_bytes(),
        ] {
            charge(bytes.len())?;
            hash.update(bytes).map_err(|_| crypto)?;
        }
        for text in [context.profile, envelope.route, envelope.reverse_path]
            .into_iter()
            .chain(recipients)
        {
            charge(text.len().checked_add(8).ok_or(capacity)?)?;
            hash.update(&(text.len() as u64).to_be_bytes())
                .map_err(|_| crypto)?;
            hash.update(text.as_bytes()).map_err(|_| crypto)?;
        }
        hash.finish().map_err(|_| crypto)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn submission_digests_and_charges_never_change() {
        let context = Context::sample();
        let envelope = Envelope {
            destination: &[15; 32],
            route: "outbound",
            reverse_path: "sender@example.test",
        };
        let recipients = &["a@example.test", "b@example.test"];
        for (expected, count, hex) in [
            (
                None,
                0,
                "a729c4d67685472535deb3c0097e86fe4aee54912e520e8668f7f0e342f4b1fc",
            ),
            (
                Some(0),
                0,
                "9629dc425bd8826c57d73e009d56dc26be945ce1b0843c161328239ac45b6d33",
            ),
            (
                Some(17),
                2,
                "5d98362526a1a21c5b1a710ca4b4e1ab349971645a83c44c419c6decb8de96bb",
            ),
        ] {
            let identity = Identity {
                identity: IdentityId::from_bytes([6; 16]),
                email: EmailId::from_bytes([7; 16]),
                source_blob: BlobId::from_bytes([8; 16]),
                thread: ThreadId::from_bytes([9; 16]),
                source_length: 8193,
                source_digest: [10; 32],
                source_sequence: 123,
                operation: SubmissionOperationId::from_bytes([11; 16]),
                submission: SubmissionId::from_bytes([12; 16]),
                blob: BlobId::from_bytes([13; 16]),
                length: 8000,
                body_digest: [14; 32],
                expected,
            };
            let recipients = recipients.get(..count).unwrap();
            let mut bytes = 0;
            let mut calls = 0;
            let digest = identity
                .digest(
                    &context,
                    envelope,
                    recipients.iter().copied(),
                    |n| {
                        bytes += n;
                        calls += 1;
                        Ok(())
                    },
                    (),
                    (),
                )
                .unwrap();
            assert_eq!(calls, 25 + count);
            assert_eq!(bytes, 411 + 22 * count);
            let mut encoded = [0; 64];
            crate::wire::hex(&digest, &mut encoded).unwrap();
            assert_eq!(encoded.as_slice(), hex.as_bytes());
            if count == 2 {
                let reversed = identity
                    .digest(
                        &context,
                        envelope,
                        recipients.iter().rev().copied(),
                        |_| Ok(()),
                        (),
                        (),
                    )
                    .unwrap();
                crate::wire::hex(&reversed, &mut encoded).unwrap();
                assert_eq!(
                    encoded.as_slice(),
                    b"7fa7d2ac6f74b6a31049cae69c7f237c81dcdc791a90ba4f6ab5748c5a435e98"
                );
            }
            for stop in 0..25 + count {
                let mut calls = 0;
                let result = identity.digest(
                    &context,
                    envelope,
                    recipients.iter().copied(),
                    |_| {
                        calls += 1;
                        if calls > stop {
                            Err("stopped")
                        } else {
                            Ok(())
                        }
                    },
                    "crypto",
                    "capacity",
                );
                assert_eq!(result, Err("stopped"));
                assert_eq!(calls, stop + 1);
            }
        }
    }
}
