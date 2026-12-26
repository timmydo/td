//! Trusted facts for one SMTP transaction and its private deliveries.
use crate::{
    format::row::{EmailOrigin, EmailRow, Row, SmtpReceipt},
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::format::row::{ReceiptRecipients, ReceiptTls};

    #[test]
    fn a_receipt_that_cannot_be_stored_is_refused() {
        let mut all = [0; 128];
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
        message.validate_receipt().unwrap();
        message.receipt.ehlo = "bad\r\nname";
        assert!(message.validate_receipt().is_err());
    }
}
