//! Digests and stored result tags of Mailbox/set, in request order.
use crate::{ids::MailboxId, mutation::Context};
use td_crypto::{Crypto, Digest, Provider};

impl Context<'_> {
    pub(crate) fn mailbox_creation<'a>(
        &self,
        expected: Option<u64>,
        entries: impl ExactSizeIterator<Item = (&'a str, MailboxId)>,
    ) -> Result<[u8; 32], td_crypto::Error> {
        let mut hash = Provider.sha256()?;
        hash.update(b"td-mta PostgreSQL mailbox creation v1\0")?;
        self.batch_header(&mut hash, expected, entries.len())?;
        for (name, id) in entries {
            hash.update(&(name.len() as u64).to_be_bytes())?;
            hash.update(name.as_bytes())?;
            hash.update(id.as_bytes())?;
        }
        hash.finish()
    }
}

pub(crate) fn deletion(
    empty: &[u8; 32],
    mailbox: Option<MailboxId>,
) -> Result<[u8; 32], td_crypto::Error> {
    let mut hash = Provider.sha256()?;
    hash.update(b"td-mta PostgreSQL mailbox deletion v1\0")?;
    hash.update(empty)?;
    hash.update(&[u8::from(mailbox.is_some())])?;
    if let Some(id) = mailbox {
        hash.update(id.as_bytes())?;
    }
    hash.finish()
}

pub const MAX_CREATES: usize = 256;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResultEntry {
    Created(MailboxId),
    InvalidName,
    AlreadyExists,
    /// The whole creation batch was refused. No receipt is written.
    OverQuota,
    Destroyed(MailboxId),
    NotFound,
    Forbidden,
    HasChild,
    HasEmail,
}

impl ResultEntry {
    /// Quota refusals have no receipt.
    pub(crate) fn encode(self) -> Option<(u8, [u8; 16])> {
        use ResultEntry::*;
        Some(match self {
            Created(id) => (1, *id.as_bytes()),
            InvalidName => (2, [0; 16]),
            AlreadyExists => (3, [0; 16]),
            OverQuota => return None,
            Destroyed(id) => (4, *id.as_bytes()),
            NotFound => (5, [0; 16]),
            Forbidden => (6, [0; 16]),
            HasChild => (7, [0; 16]),
            HasEmail => (8, [0; 16]),
        })
    }
    pub(crate) fn creation(bytes: &[u8], expected: MailboxId, valid: bool) -> Option<Self> {
        use ResultEntry::*;
        let (tag, id) = bytes.split_first()?;
        match tag {
            1 if valid && id == expected.as_bytes() => Some(Created(expected)),
            2 if !valid && id == [0; 16] => Some(InvalidName),
            3 if valid && id == [0; 16] => Some(AlreadyExists),
            _ => None,
        }
    }
    pub(crate) fn removal(bytes: &[u8], target: Option<MailboxId>) -> Option<Self> {
        use ResultEntry::*;
        let (tag, id) = bytes.split_first()?;
        match tag {
            4 => target.filter(|t| id == t.as_bytes()).map(Destroyed),
            5 if id == [0; 16] => Some(NotFound),
            6 if id == [0; 16] && target.is_some() => Some(Forbidden),
            7 if id == [0; 16] && target.is_some() => Some(HasChild),
            8 if id == [0; 16] && target.is_some() => Some(HasEmail),
            _ => None,
        }
    }
    pub(crate) fn changed(&self) -> bool {
        matches!(self, Self::Created(_) | Self::Destroyed(_))
    }
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn pin(digest: [u8; 32], expected: &str) {
        let mut encoded = [0; 64];
        crate::wire::hex(&digest, &mut encoded).unwrap();
        assert_eq!(encoded.as_slice(), expected.as_bytes());
    }

    #[test]
    fn mailbox_digests_never_change() {
        let context = Context::sample();
        let id = MailboxId::from_bytes([7; 16]);
        let names = [("Fête", MailboxId::from_bytes([9; 16])), ("", id)];
        pin(
            context
                .mailbox_creation(Some(17), names.into_iter())
                .unwrap(),
            "cac665639fdb7f2d89e3ef91408574e22edd4a7a4b93b498eedcdab548126fae",
        );
        let empty = context.mailbox_creation(None, std::iter::empty()).unwrap();
        pin(
            empty,
            "0c73cfdc0f0a9aab22b9235ec2a06f7202eb190590ee4cbf6f3a11f88a1e41d2",
        );
        pin(
            deletion(&empty, None).unwrap(),
            "0190305f42976cbe7d8be5a76c9f7a7d25200d142b0776f2c0ea2f2755070688",
        );
        pin(
            deletion(&empty, Some(id)).unwrap(),
            "9eb46d44c175bf5b8b3d7bec48d19e1ed03433eff3c7d03ce3fa7c86bf91d45c",
        );
    }

    #[test]
    fn mailbox_tags_reject_other_operations_and_noncanonical_padding() {
        use ResultEntry::*;
        let id = MailboxId::from_bytes([3; 16]);
        let other = MailboxId::from_bytes([4; 16]);
        for (tag, entry) in [
            (1, Created(id)),
            (2, InvalidName),
            (3, AlreadyExists),
            (4, Destroyed(id)),
            (5, NotFound),
            (6, Forbidden),
            (7, HasChild),
            (8, HasEmail),
        ] {
            let (code, payload) = entry.encode().unwrap();
            assert_eq!(tag, code);
            let mut bytes = [0; 17];
            bytes[0] = code;
            bytes[1..].copy_from_slice(&payload);
            assert_eq!(
                ResultEntry::creation(&bytes, id, tag != 2),
                (tag <= 3).then_some(entry)
            );
            assert_eq!(
                ResultEntry::removal(&bytes, Some(id)),
                (tag >= 4).then_some(entry)
            );
            assert_eq!(
                ResultEntry::removal(&bytes, None),
                (tag == 5).then_some(entry)
            );
            assert_eq!(ResultEntry::creation(&bytes, id, tag == 2), None);
            assert_eq!(entry.changed(), matches!(tag, 1 | 4));
            bytes[1..].copy_from_slice(other.as_bytes());
            assert_eq!(ResultEntry::creation(&bytes, id, tag != 2), None);
            assert_eq!(ResultEntry::removal(&bytes, Some(id)), None);
        }
        assert_eq!(OverQuota.encode(), None);
    }
}
