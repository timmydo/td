//! Digest of one draft, including its attachments in order.
use crate::{
    ids::{BlobId, EmailId, MailboxId, ThreadId},
    mutation::Context,
};
use td_crypto::{Crypto, Digest, Provider};

#[derive(Clone, Copy)]
pub struct AttachmentSource {
    pub blob: BlobId,
    pub length: u64,
    pub digest: [u8; 32],
}

pub(crate) struct Identity {
    pub mailbox: MailboxId,
    pub email: EmailId,
    pub blob: BlobId,
    pub new_thread: ThreadId,
    pub length: u64,
    pub body_digest: [u8; 32],
    pub expected: Option<u64>,
}

impl Identity {
    pub(crate) fn digest<E: Copy>(
        &self,
        context: &Context<'_>,
        sources: &[AttachmentSource],
        mut charge: impl FnMut(usize) -> Result<(), E>,
        crypto: E,
    ) -> Result<[u8; 32], E> {
        let mut hash = Provider.sha256().map_err(|_| crypto)?;
        for part in [
            b"td-mta PostgreSQL draft v1\0".as_slice(),
            context.epoch.as_bytes().as_slice(),
            context.account.as_bytes().as_slice(),
            &context.selected.generation.to_be_bytes(),
            context.selected.version.as_bytes().as_slice(),
            context.device.as_bytes().as_slice(),
            self.mailbox.as_bytes().as_slice(),
            self.email.as_bytes().as_slice(),
            self.blob.as_bytes().as_slice(),
            self.new_thread.as_bytes().as_slice(),
            &self.length.to_be_bytes(),
            &self.body_digest,
            &[u8::from(self.expected.is_some())],
            &self.expected.unwrap_or(0).to_be_bytes(),
            context.profile.as_bytes(),
        ] {
            charge(part.len())?;
            hash.update(part).map_err(|_| crypto)?;
        }
        for source in sources {
            charge(56)?;
            hash.update(source.blob.as_bytes()).map_err(|_| crypto)?;
            hash.update(&source.length.to_be_bytes())
                .map_err(|_| crypto)?;
            hash.update(&source.digest).map_err(|_| crypto)?;
        }
        hash.finish().map_err(|_| crypto)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn draft_digests_and_charges_never_change() {
        let context = Context::sample();
        let sources = [
            AttachmentSource {
                blob: BlobId::from_bytes([11; 16]),
                length: 123,
                digest: [12; 32],
            },
            AttachmentSource {
                blob: BlobId::from_bytes([13; 16]),
                length: 456,
                digest: [14; 32],
            },
        ];
        for (expected, count, hex) in [
            (
                None,
                0,
                "c32a3cd10419773e3b5a89364425293464af6c50d624a1a512b3064d0368cbd3",
            ),
            (
                Some(0),
                0,
                "08706bae1cc9fb88ab547fb62daf23e5015824cb68a6dc9445d8113a19a42408",
            ),
            (
                Some(17),
                2,
                "e50e56232be26d399958c1303319652d2af2c93c66c2a69eaf62aa9ce0894b0c",
            ),
        ] {
            let identity = Identity {
                mailbox: MailboxId::from_bytes([6; 16]),
                email: EmailId::from_bytes([7; 16]),
                blob: BlobId::from_bytes([8; 16]),
                new_thread: ThreadId::from_bytes([9; 16]),
                length: 8193,
                body_digest: [10; 32],
                expected,
            };
            let sources = sources.get(..count).unwrap();
            let mut bytes = 0;
            let digest = identity
                .digest(
                    &context,
                    sources,
                    |n| {
                        bytes += n;
                        Ok(())
                    },
                    (),
                )
                .unwrap();
            assert_eq!(bytes, 220 + 56 * count);
            let mut encoded = [0; 64];
            crate::wire::hex(&digest, &mut encoded).unwrap();
            assert_eq!(encoded.as_slice(), hex.as_bytes());
            for stop in 0..15 + count {
                let mut calls = 0;
                let result = identity.digest(
                    &context,
                    sources,
                    |_| {
                        calls += 1;
                        if calls > stop {
                            Err("stopped")
                        } else {
                            Ok(())
                        }
                    },
                    "crypto",
                );
                assert_eq!(result, Err("stopped"));
                assert_eq!(calls, stop + 1);
            }
        }
    }
}
