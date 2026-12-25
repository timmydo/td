//! Digests and stored result tags of Email/set.
use crate::{
    ids::{EmailId, MailboxId},
    mutation::Context,
};
use td_crypto::{Crypto, Digest, Provider};

pub const MAX_UPDATES: usize = 256;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Outcome {
    pub old_sequence: u64,
    pub new_sequence: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Update {
    /// Replace all memberships with one existing account mailbox.
    pub mailbox: Option<MailboxId>,
    pub email: EmailId,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateResult {
    Updated,
    NotFound,
    InvalidMailbox,
    Destroyed,
}

fn flag(value: Option<bool>) -> u8 {
    match value {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}
impl Context<'_> {
    pub(crate) fn single(
        &self,
        email: EmailId,
        expected: Option<u64>,
        seen: Option<bool>,
        flagged: Option<bool>,
    ) -> Result<[u8; 32], td_crypto::Error> {
        let mut hash = Provider.sha256()?;
        let selected = self.selected;
        let options = [
            u8::from(expected.is_some()),
            flag(seen),
            flag(flagged),
            self.roles.bits(),
        ];
        for part in [
            b"td-mta PostgreSQL flags v1\0".as_slice(),
            self.epoch.as_bytes().as_slice(),
            self.account.as_bytes().as_slice(),
            &selected.generation.to_be_bytes(),
            selected.version.as_bytes().as_slice(),
            self.device.as_bytes().as_slice(),
            email.as_bytes().as_slice(),
            &expected.unwrap_or(0).to_be_bytes(),
            &options,
            self.profile.as_bytes(),
        ] {
            hash.update(part)?;
        }
        hash.finish()
    }
    pub(crate) fn batch(
        &self,
        updates: &[Update],
        expected: Option<u64>,
        destroy: bool,
    ) -> Result<[u8; 32], td_crypto::Error> {
        let mut hash = Provider.sha256()?;
        hash.update(if destroy {
            b"td-mta PostgreSQL Email destroy batch v1\0"
        } else {
            b"td-mta PostgreSQL Email update batch v2\0"
        })?;
        self.batch_header(&mut hash, expected, updates.len())?;
        for update in updates {
            hash.update(update.email.as_bytes())?;
            hash.update(&[
                flag(update.seen),
                flag(update.flagged),
                u8::from(update.mailbox.is_some()),
            ])?;
            if let Some(mailbox) = update.mailbox {
                hash.update(mailbox.as_bytes())?;
            }
        }
        hash.finish()
    }
}
pub(crate) fn filing(
    batch: &[u8; 32],
    movement: Option<(MailboxId, MailboxId)>,
) -> Result<[u8; 32], td_crypto::Error> {
    let mut hash = Provider.sha256()?;
    hash.update(b"td-mta PostgreSQL success filing v1\0")?;
    hash.update(batch)?;
    hash.update(&[u8::from(movement.is_some())])?;
    if let Some((source, _)) = movement {
        hash.update(source.as_bytes())?;
    }
    hash.finish()
}
impl UpdateResult {
    pub(crate) fn decode(byte: u8, update: &Update, single: bool, destroy: bool) -> Option<Self> {
        Some(match byte {
            1 if !destroy => UpdateResult::Updated,
            2 if !single => UpdateResult::NotFound,
            3 if !single && !destroy && update.mailbox.is_some() => UpdateResult::InvalidMailbox,
            4 if destroy => UpdateResult::Destroyed,
            _ => return None,
        })
    }
    pub(crate) fn encode(self) -> u8 {
        match self {
            UpdateResult::Updated => 1u8,
            UpdateResult::NotFound => 2,
            UpdateResult::InvalidMailbox => 3,
            UpdateResult::Destroyed => 4,
        }
    }
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn pin(bytes: [u8; 32], expected: &str) {
        let mut encoded = [0; 64];
        crate::wire::hex(&bytes, &mut encoded).unwrap();
        assert_eq!(encoded.as_slice(), expected.as_bytes());
    }

    fn empty(id: u8) -> Update {
        Update {
            email: EmailId::from_bytes([id; 16]),
            seen: None,
            flagged: None,
            mailbox: None,
        }
    }

    #[test]
    fn email_digests_never_change() {
        let context = Context::sample();
        let target = MailboxId::from_bytes([7; 16]);
        let update = Update {
            seen: Some(true),
            flagged: Some(false),
            mailbox: Some(target),
            ..empty(6)
        };
        pin(
            context
                .single(update.email, Some(17), update.seen, update.flagged)
                .unwrap(),
            "164147c861cca796ad1e1908e6374c3de4b60325d8f349b5d825b37a64054166",
        );
        pin(
            context.batch(&[update, empty(8)], Some(17), false).unwrap(),
            "9288d649ee4315e37cbd2cbda3829b4abfdabe02338d44f1b3134a23d4108d3f",
        );
        pin(
            context.batch(&[empty(6)], None, true).unwrap(),
            "ac7e498bf4f1adea372f836d81a573916505ff7a0d06aff8df63bfb4f3d67a1a",
        );
        pin(
            context.batch(&[], None, false).unwrap(),
            "7085921a6fea3261efcf7d4b90fdcef5d4ec667c199ca414760fe06b553e7df5",
        );
        let batch = context
            .batch(
                &[Update {
                    mailbox: Some(target),
                    ..empty(6)
                }],
                None,
                false,
            )
            .unwrap();
        pin(
            filing(&batch, Some((MailboxId::from_bytes([9; 16]), target))).unwrap(),
            "c6c688dfe858161543b034350c52dd6651b348b2e1f7f02eb713570051cac3cb",
        );
    }

    #[test]
    fn result_tags_are_specific_to_requested_effects() {
        use UpdateResult::*;
        let update = Update {
            mailbox: Some(MailboxId::from_bytes([2; 16])),
            ..empty(1)
        };
        for (byte, result) in [
            (1, Updated),
            (2, NotFound),
            (3, InvalidMailbox),
            (4, Destroyed),
        ] {
            assert_eq!(result.encode(), byte);
        }
        let plain = empty(1);
        for byte in 0..=u8::MAX {
            let decode = |row, single, destroy| UpdateResult::decode(byte, row, single, destroy);
            assert_eq!(decode(&plain, true, false), (byte == 1).then_some(Updated));
            assert_eq!(
                decode(&plain, false, true),
                match byte {
                    2 => Some(NotFound),
                    4 => Some(Destroyed),
                    _ => None,
                }
            );
            let expected = match byte {
                1 => Some(Updated),
                2 => Some(NotFound),
                _ => None,
            };
            assert_eq!(decode(&plain, false, false), expected);
            assert_eq!(
                decode(&update, false, false),
                if byte == 3 {
                    Some(InvalidMailbox)
                } else {
                    expected
                }
            );
        }
    }
}
