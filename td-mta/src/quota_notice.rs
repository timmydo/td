//! Compact reports for local accounts refused during a partial delivery.
use crate::{
    admission::work::Meter,
    compose_text::{self, Address, Message},
    ports::{Clock, Error},
};
use std::io::Write;

/// A compact notice's text and message stay this small, so storing one past
/// the account's quota overshoots it by a fixed amount.
pub(crate) const COMPACT_TEXT: usize = 4 * 1024;
pub(crate) const COMPACT_MESSAGE: usize = 16 * 1024;
/// Recipient addresses a refused-delivery notice names.
pub(crate) const REFUSED_ADDRESSES: usize = 8;
const REFUSED_HEADING: &str = "Local delivery report\n\nA message to this account was not stored: the account's mail storage\nquota is full. Other local recipients of the same delivery received it,\nso the sending server was told it was delivered and will normally not\nsend it again. Delete mail to make room for new messages.\n\n";

pub(crate) fn margin(bytes: u64, blobs: u64, notices: u64) -> (u64, u64) {
    (
        bytes.saturating_add(notices.saturating_mul(COMPACT_MESSAGE as u64)),
        blobs.saturating_add(notices),
    )
}

pub(crate) fn message_id(email: crate::ids::EmailId, out: &mut [u8]) -> Result<&str, Error> {
    td_alloc::format_into(out, format_args!("notice-{email}@localhost.invalid"))
        .map_err(|_| Error::Capacity)
}

pub(crate) fn render(
    text: &str,
    message_id: &str,
    now: i64,
    maximum: usize,
    clock: &dyn Clock,
    meter: &mut Meter,
    sink: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<u64, Error> {
    compose_text::compose(
        &Message {
            from: Address {
                name: "Mail Delivery System",
                email: "postmaster@localhost.invalid",
            },
            to: &[],
            cc: &[],
            bcc: &[],
            reply_to: &[],
            subject: "Delivery status report",
            message_id,
            in_reply_to: &[],
            references: &[],
            sent_at_ms: now,
            text,
        },
        maximum as u64,
        clock,
        meter,
        sink,
    )
}

fn detail(output: &mut &mut [u8], label: &str, value: &str) -> Result<(), Error> {
    if value.len() > 254 {
        return Err(Error::Corrupt);
    }
    let capacity = |_| Error::Capacity;
    output.write_all(label.as_bytes()).map_err(capacity)?;
    for c in value.chars() {
        let mut bytes = [0; 4];
        let safe = if c.is_control() {
            "?"
        } else {
            c.encode_utf8(&mut bytes)
        };
        output.write_all(safe.as_bytes()).map_err(capacity)?;
    }
    output.write_all(b"\n").map_err(capacity)
}

pub(crate) fn refused_text<'a, 'b>(
    storage: &'a mut [u8; COMPACT_TEXT],
    reverse_path: &str,
    recipients: impl Iterator<Item = Result<&'b str, Error>>,
    length: u64,
) -> Result<&'a str, Error> {
    let mut output = storage.as_mut_slice();
    let capacity = |_| Error::Capacity;
    output
        .write_all(REFUSED_HEADING.as_bytes())
        .map_err(capacity)?;
    let sender = if reverse_path.is_empty() {
        "(none)"
    } else {
        reverse_path
    };
    detail(&mut output, "Sender (unverified): ", sender)?;
    writeln!(output, "Size: {length} bytes").map_err(capacity)?;
    let mut more = 0usize;
    for (index, address) in recipients.enumerate() {
        let address = address?;
        if index < REFUSED_ADDRESSES {
            detail(&mut output, "Recipient: ", address)?;
        } else {
            more = more.checked_add(1).ok_or(Error::Capacity)?;
        }
    }
    if more > 0 {
        writeln!(output, "Further recipients: {more}").map_err(capacity)?;
    }
    let used = COMPACT_TEXT - output.len();
    std::str::from_utf8(storage.get(..used).ok_or(Error::Corrupt)?).map_err(|_| Error::Corrupt)
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn compact_report_keeps_envelope_order_and_checks_the_tail() {
    let mut storage = [0; COMPACT_TEXT];
    let text = refused_text(
        &mut storage,
        "x\r\ny",
        [Ok("b"), Ok("a"), Ok("b")].into_iter(),
        42,
    )
    .unwrap();
    assert!(text.ends_with(
        "Sender (unverified): x??y\nSize: 42 bytes\nRecipient: b\nRecipient: a\nRecipient: b\n"
    ));
    let list = std::iter::repeat_n(Ok("a"), REFUSED_ADDRESSES).chain([Err(Error::Corrupt)]);
    assert_eq!(refused_text(&mut storage, "", list, 1), Err(Error::Corrupt));
}
