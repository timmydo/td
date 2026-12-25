//! The persisted v1 digest binds the lease and each ordered SMTP reply.
use crate::ids::{AccountId, AttemptId, AttemptRecoveryId, BootId, RouteClaimId, StoreEpoch};
use td_crypto::{Crypto, Digest, Provider, Sha256};

pub(crate) struct Key {
    pub epoch: StoreEpoch,
    pub account: AccountId,
    pub operation: RouteClaimId,
    pub boot: BootId,
    pub generation: u64,
    pub attempt: AttemptId,
}
impl Key {
    pub(crate) fn prefix(&self, phase: i64) -> Option<Sha256> {
        let mut hash = Provider.sha256().ok()?;
        for field in [
            b"td-mta attempt phase v1".as_slice(),
            self.epoch.as_bytes().as_slice(),
            self.account.as_bytes(),
            self.operation.as_bytes(),
            self.boot.as_bytes(),
            &self.generation.to_be_bytes(),
            self.attempt.as_bytes(),
            &phase.to_be_bytes(),
        ] {
            framed(&mut hash, field)?;
        }
        Some(hash)
    }
    pub(crate) fn recovery(&self, operation: AttemptRecoveryId, current: bool) -> Option<[u8; 32]> {
        let mut hash = Provider.sha256().ok()?;
        for field in [
            if current {
                b"td-mta attempt interruption v1".as_slice()
            } else {
                b"td-mta attempt recovery v1".as_slice()
            },
            self.epoch.as_bytes().as_slice(),
            self.account.as_bytes().as_slice(),
            self.operation.as_bytes().as_slice(),
            self.boot.as_bytes().as_slice(),
            &self.generation.to_be_bytes(),
            self.attempt.as_bytes().as_slice(),
            operation.as_bytes().as_slice(),
        ] {
            framed(&mut hash, field)?;
        }
        hash.finish().ok()
    }
}
fn framed(hash: &mut Sha256, field: &[u8]) -> Option<()> {
    hash.update(&(field.len() as u64).to_be_bytes()).ok()?;
    hash.update(field).ok()
}
pub(crate) fn push(hash: &mut Sha256, ordinal: i64, reply: &str) -> Option<()> {
    hash.update(&ordinal.to_be_bytes()).ok()?;
    framed(hash, reply.as_bytes())
}
pub(crate) fn rcpt_prefix() -> Option<Sha256> {
    let mut hash = Provider.sha256().ok()?;
    hash.update(b"td-mta DATA-command RCPT evidence v1").ok()?;
    Some(hash)
}
pub(crate) fn bind<'a>(
    mut hash: Sha256,
    digest: &[u8; 32],
    replies: impl Iterator<Item = &'a str>,
) -> Option<[u8; 32]> {
    hash.update(digest).ok()?;
    for reply in replies {
        framed(&mut hash, reply.as_bytes())?;
    }
    hash.finish().ok()
}
pub(crate) fn valid_reply(reply: &str, negative: bool) -> bool {
    crate::format::row::smtp_reply_text(reply).is_ok()
        && if negative {
            matches!(
                crate::recipient_sweep::reply_class(Some(reply)),
                Some(4 | 5)
            )
        } else {
            crate::recipient_sweep::reply_class(Some(reply)) == Some(2)
        }
}

pub(crate) fn interrupted_rcpt(digest: &[u8; 32], accepted: &[(u32, &str)]) -> Option<[u8; 32]> {
    let mut hash = Provider.sha256().ok()?;
    hash.update(b"td-mta interrupted positive RCPT evidence v1")
        .ok()?;
    hash.update(digest).ok()?;
    hash.update(&(accepted.len() as u64).to_be_bytes()).ok()?;
    for &(id, reply) in accepted {
        push(&mut hash, i64::from(id), reply)?;
    }
    hash.finish().ok()
}
pub(crate) fn interrupted_body(digest: &[u8; 32]) -> Option<[u8; 32]> {
    let mut hash = Provider.sha256().ok()?;
    hash.update(b"td-mta interrupted Body RCPT evidence v1")
        .ok()?;
    hash.update(digest).ok()?;
    hash.finish().ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn ordered_phase_digests_preserve_v1() {
        let key = Key {
            epoch: StoreEpoch::from_bytes([1; 16]),
            account: AccountId::from_bytes([2; 16]),
            operation: RouteClaimId::from_bytes([3; 16]),
            boot: BootId::from_bytes([4; 16]),
            generation: 5,
            attempt: AttemptId::from_bytes([6; 16]),
        };
        let operation = AttemptRecoveryId::from_bytes([7; 16]);
        assert_eq!(
            key.recovery(operation, false),
            Some([
                54, 84, 254, 123, 67, 6, 118, 175, 153, 220, 53, 22, 25, 231, 7, 52, 251, 6, 142,
                164, 138, 247, 112, 79, 0, 126, 43, 228, 8, 148, 215, 244
            ])
        );
        let current = key.recovery(operation, true).unwrap();
        assert_eq!(
            current,
            [
                171, 48, 92, 227, 3, 134, 63, 63, 135, 146, 123, 112, 5, 133, 52, 116, 242, 21,
                168, 241, 175, 113, 175, 119, 108, 11, 55, 10, 23, 240, 126, 40
            ]
        );
        let replies = interrupted_rcpt(&current, &[(1, "250 OK"), (999, "251 forwarded")]).unwrap();
        assert_eq!(
            replies,
            [
                189, 137, 134, 152, 89, 207, 141, 208, 37, 56, 97, 10, 75, 30, 123, 251, 240, 235,
                149, 42, 238, 158, 69, 141, 112, 238, 127, 103, 77, 206, 122, 184
            ]
        );
        assert_eq!(
            interrupted_body(&replies),
            Some([
                200, 239, 91, 34, 132, 172, 5, 201, 109, 94, 88, 74, 103, 74, 101, 178, 17, 240,
                192, 242, 74, 48, 126, 31, 213, 1, 145, 5, 102, 192, 220, 138
            ])
        );
        for (phase, expected) in [
            (
                2,
                [
                    0x30, 0xa5, 0x8d, 0xbe, 0xc0, 0xce, 0xf4, 0x18, 0xba, 0x62, 0x20, 0xb8, 0xc0,
                    0xac, 0x87, 0xeb, 0x2d, 0x0e, 0x90, 0x4e, 0xf6, 0xab, 0x30, 0xcc, 0x44, 0xec,
                    0x6b, 0x1d, 0x79, 0x47, 0x96, 0x26,
                ],
            ),
            (
                3,
                [
                    0x5d, 0xeb, 0xb0, 0x73, 0xd9, 0x90, 0xfe, 0x3b, 0x0f, 0x80, 0xf2, 0xb0, 0xd3,
                    0xa7, 0x85, 0x33, 0x27, 0xfb, 0x9a, 0xfb, 0xd6, 0xa9, 0x02, 0xd5, 0xea, 0x5b,
                    0x4e, 0x10, 0xd7, 0xce, 0x7b, 0xc9,
                ],
            ),
            (
                4,
                [
                    0x07, 0x5a, 0x0a, 0x3c, 0xa6, 0x45, 0x8b, 0x32, 0x41, 0x99, 0x79, 0x8c, 0x03,
                    0xac, 0xf4, 0x9c, 0x7c, 0xcd, 0xd6, 0x99, 0x92, 0xd7, 0x45, 0x37, 0x22, 0xda,
                    0xfc, 0xdc, 0x00, 0x92, 0x6e, 0xe8,
                ],
            ),
            (
                5,
                [
                    0xeb, 0x0c, 0x41, 0x05, 0xc3, 0xa0, 0xc8, 0xc0, 0xba, 0x7d, 0x62, 0x9f, 0xe8,
                    0xb8, 0x5d, 0x57, 0xf2, 0x0d, 0x41, 0x2b, 0xd6, 0x2a, 0xe2, 0x8f, 0xd9, 0x6a,
                    0xfd, 0x65, 0xb7, 0x44, 0xef, 0x5f,
                ],
            ),
            (
                6,
                [
                    0x22, 0x75, 0xef, 0xe6, 0xc9, 0xf0, 0x7c, 0x75, 0x05, 0x1a, 0x75, 0x22, 0xb6,
                    0x6d, 0xdf, 0x00, 0x0a, 0xcf, 0x53, 0xf7, 0x7f, 0x80, 0x04, 0x2a, 0x38, 0x3c,
                    0x7d, 0xce, 0xde, 0xcd, 0x3f, 0xb6,
                ],
            ),
            (
                7,
                [
                    0x4c, 0x99, 0xa0, 0x42, 0x71, 0x53, 0xfc, 0x3c, 0x73, 0x1e, 0x37, 0xa3, 0xa1,
                    0x12, 0xf5, 0xef, 0x29, 0x36, 0x75, 0x5d, 0x0d, 0x25, 0x2f, 0xf6, 0x5c, 0xa5,
                    0x14, 0x35, 0xb3, 0x35, 0x81, 0xb9,
                ],
            ),
            (
                8,
                [
                    0xfa, 0xdf, 0x00, 0xb1, 0x1b, 0xe2, 0x61, 0x3a, 0x16, 0x01, 0x31, 0xfb, 0x0d,
                    0x30, 0x60, 0xa4, 0xf1, 0x0c, 0x29, 0xbe, 0xd4, 0xcd, 0xc4, 0x20, 0x9a, 0x4d,
                    0x12, 0x45, 0xe1, 0x5e, 0xc5, 0xd2,
                ],
            ),
        ] {
            let mut hash = key.prefix(phase).unwrap();
            let reply = match phase {
                3 => "",
                2 | 4 => "250 first",
                _ => "550 denied",
            };
            for ordinal in [0, 999] {
                push(&mut hash, ordinal, reply).unwrap();
            }
            let mut digest = hash.finish().unwrap();
            if phase == 8 {
                digest = bind(
                    rcpt_prefix().unwrap(),
                    &digest,
                    ["250 first", "251 second"].into_iter(),
                )
                .unwrap();
            }
            assert_eq!(digest, expected);
        }
    }
}
