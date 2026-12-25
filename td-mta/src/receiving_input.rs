//! Trusted facts for one SMTP transaction and its private deliveries.
use crate::{
    format::row::{EmailOrigin, EmailRow, ReceiptRecipients, Row, SmtpReceipt},
    ids::{BlobId, ThreadId},
};

/// Supplied by the trusted SMTP connection/policy owner after DATA completes.
/// These facts are not credentials or a replacement for gateway admission.
pub struct Message<'a> {
    pub bytes: &'a [u8],
    pub receipt: SmtpReceipt<'a>,
    pub hostname: &'a str,
    pub extended: bool,
    pub header_bytes: usize,
    pub received_at: i64,
}

impl Message<'_> {
    pub(crate) fn for_recipients<'a>(&'a self, recipients: ReceiptRecipients<'a>) -> Message<'a> {
        Message {
            receipt: SmtpReceipt {
                recipients,
                ..self.receipt
            },
            ..*self
        }
    }
    pub(crate) fn validate_receipt(&self) -> Result<(), crate::format::Error> {
        // Only the fixed widths of the IDs enter the encoded length.
        Row::Email(EmailRow {
            blob: BlobId::from_bytes([0; 16]),
            thread: ThreadId::from_bytes([0; 16]),
            received_at: self.received_at,
            origin: EmailOrigin::Smtp(self.receipt),
        })
        .encoded_len()
        .map(|_| ())
    }
}

/// Repeated RCPT spellings are legal. Compare multisets, including repeats.
pub(crate) fn partition<'a>(
    envelope: ReceiptRecipients<'a>,
    groups: impl Iterator<Item = ReceiptRecipients<'a>>,
    original: &mut [&'a str],
    delivered: &mut [&'a str],
) -> Result<bool, crate::format::Error> {
    if original.len() != envelope.count() as usize || original.len() != delivered.len() {
        return Ok(false);
    }
    let mut source = envelope.iter()?;
    for slot in original.iter_mut() {
        *slot = source.next().ok_or(crate::format::Error::Truncated)??;
    }
    if source.next().is_some() {
        return Ok(false);
    }
    let mut slots = delivered.iter_mut();
    for group in groups {
        for address in group.iter()? {
            let Some(slot) = slots.next() else {
                return Ok(false);
            };
            *slot = address?;
        }
    }
    if slots.next().is_some() {
        return Ok(false);
    }
    original.sort_unstable();
    delivered.sort_unstable();
    Ok(original == delivered)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::format::row::ReceiptTls;

    #[test]
    fn per_account_message_keeps_only_private_envelope_recipients() {
        let mut all = [0; 128];
        let mut private = [0; 64];
        let addresses = ["a@example.test", "b@example.test"];
        let mut message = Message {
            bytes: b"To: group@example.test\r\n\r\nbody\r\n",
            receipt: SmtpReceipt {
                peer: "::1".parse().unwrap(),
                tls: ReceiptTls::Tls13,
                gateway: None,
                ehlo: "sender.test",
                reverse_path: "",
                recipients: ReceiptRecipients::encode(&addresses, &mut all).unwrap(),
            },
            hostname: "mx.example.test",
            extended: true,
            header_bytes: 26,
            received_at: 5,
        };
        let recipients = ReceiptRecipients::encode(&["b@example.test"], &mut private).unwrap();
        let delivery = message.for_recipients(recipients);
        assert_eq!(
            delivery.receipt,
            SmtpReceipt {
                recipients,
                ..message.receipt
            }
        );
        assert_eq!(delivery.bytes, message.bytes);
        assert_eq!(message.receipt.recipients.count(), 2);
        delivery.validate_receipt().unwrap();
        message.receipt.ehlo = "bad\r\nname";
        assert!(message
            .for_recipients(recipients)
            .validate_receipt()
            .is_err());
    }
    #[test]
    fn recipient_partition_includes_multiplicity_and_requires_exact_storage() {
        let mut all = [0; 128];
        let mut both = [0; 128];
        let mut one = [0; 64];
        let mut two = [0; 64];
        let a = "a@example.test";
        let b = "b@example.test";
        let envelope = ReceiptRecipients::encode(&[a, b, a], &mut all).unwrap();
        let pair = ReceiptRecipients::encode(&[b, a], &mut both).unwrap();
        let first = ReceiptRecipients::encode(&[a], &mut one).unwrap();
        let second = ReceiptRecipients::encode(&[b], &mut two).unwrap();
        let check = |groups: &[ReceiptRecipients<'_>]| {
            partition(envelope, groups.iter().copied(), &mut [""; 3], &mut [""; 3]).unwrap()
        };
        assert!(check(&[pair, first]));
        assert!(!check(&[pair, second]));
        assert!(!check(&[pair]));
        assert!(!check(&[pair, pair]));
        assert!(!partition(
            envelope,
            [pair, first].into_iter(),
            &mut [""; 2],
            &mut [""; 3]
        )
        .unwrap());
    }
}
