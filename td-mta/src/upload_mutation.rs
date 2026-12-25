//! Digest of one upload. The caller pays for each field.
use crate::{ids::BlobId, mutation::Context};
use td_crypto::{Crypto, Digest, Provider};

pub(crate) fn digest<E: Copy>(
    context: &Context<'_>,
    blob: BlobId,
    length: u64,
    body: &[u8; 32],
    ttl_ms: i64,
    mut charge: impl FnMut(usize) -> Result<(), E>,
    crypto: E,
) -> Result<[u8; 32], E> {
    let mut hash = Provider.sha256().map_err(|_| crypto)?;
    for field in [
        b"td-mta PostgreSQL upload v1\0".as_slice(),
        context.epoch.as_bytes().as_slice(),
        context.account.as_bytes().as_slice(),
        &context.selected.generation.to_be_bytes(),
        context.selected.version.as_bytes().as_slice(),
        context.device.as_bytes().as_slice(),
        blob.as_bytes().as_slice(),
        &length.to_be_bytes(),
        body,
        &ttl_ms.to_be_bytes(),
        context.profile.as_bytes(),
    ] {
        charge(field.len())?;
        hash.update(field).map_err(|_| crypto)?;
    }
    hash.finish().map_err(|_| crypto)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn upload_digests_and_charges_never_change() {
        let context = Context::sample();

        for allowance in 0..=11 {
            let mut records = 0;
            let mut total = 0;
            let result = digest(
                &context,
                BlobId::from_bytes([6; 16]),
                7,
                &[8; 32],
                9000,
                |n| {
                    if records == allowance {
                        return Err("work");
                    }
                    records += 1;
                    total += n;
                    Ok(())
                },
                "crypto",
            );
            assert_eq!(records, allowance);
            if allowance < 11 {
                assert_eq!(result, Err("work"));
                continue;
            }
            assert_eq!(total, 172);
            let mut encoded = [0; 64];
            crate::wire::hex(&result.unwrap(), &mut encoded).unwrap();
            assert_eq!(
                encoded.as_slice(),
                b"78514796fec83b5b7eb353be297e358dad935f36a139972ef74e629ee3d95178"
            );
        }
    }
}
