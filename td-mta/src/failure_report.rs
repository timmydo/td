//! Terminal delivery reports, including the compact quota fallback.
use crate::ids::{EmailId, SubmissionId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Error {
    Capacity,
    Integrity,
}
pub(crate) const MAX_TEXT: usize = 10 * 1024 * 1024;
/// Where a store collects a report, under its own memory limit.
pub(crate) trait Text {
    fn len(&self) -> usize;
    fn put(&mut self, value: &str) -> Result<(), Error>;
}

pub(crate) fn heading(
    out: &mut [u8; 512],
    submission: SubmissionId,
    original: EmailId,
) -> Result<&str, Error> {
    use std::io::Write;
    let mut rest = out.as_mut_slice();
    write!(
        rest,
        "Local delivery report\nSubmission: {submission}\nOriginal Email: {original}\n\nNo further attempts are scheduled for this submission.\nAn unknown outcome is not proof of failure; resending may deliver a duplicate.\n"
    )
    .map_err(|_| Error::Capacity)?;
    let n = 512 - rest.len();
    std::str::from_utf8(out.get(..n).ok_or(Error::Integrity)?).map_err(|_| Error::Integrity)
}

pub(crate) fn append(text: &mut impl Text, value: &str) -> Result<(), Error> {
    if text
        .len()
        .checked_add(value.len())
        .is_none_or(|n| n > MAX_TEXT)
    {
        return Err(Error::Capacity);
    }
    text.put(value)
}
pub(crate) fn detail(
    text: &mut impl Text,
    label: &str,
    value: &str,
    maximum: usize,
) -> Result<(), Error> {
    if value.len() > maximum {
        return Err(Error::Integrity);
    }
    append(text, label)?;
    // Peer text is body data, never a header or terminal control sequence.
    for c in value.chars() {
        let mut bytes = [0; 4];
        append(
            text,
            if c.is_control() {
                "?"
            } else {
                c.encode_utf8(&mut bytes)
            },
        )?;
    }
    append(text, "\n")
}
pub(crate) struct Recipient<'a> {
    pub(crate) address: &'a str,
    pub(crate) state: i64,
    pub(crate) uncertain: i64,
    pub(crate) rcpt: Option<&'a str>,
    pub(crate) data: Option<&'a str>,
    pub(crate) reason: i64,
    pub(crate) diagnostic: &'a str,
}
pub(crate) fn reason_text(reason: i64) -> Result<&'static str, Error> {
    Ok(match reason {
        0 => "None",
        1 => "Temporary SMTP refusal",
        2 => "Permanent SMTP refusal",
        3 => "Network failure",
        4 => "TLS failure",
        5 => "Authentication failure",
        6 => "Delivery deadline expired",
        7 => "Canceled",
        8 => "Protocol failure",
        9 => "Uncertain delivery",
        10 => "Restored backup; delivery uncertain; resend disabled",
        _ => return Err(Error::Integrity),
    })
}

pub(crate) fn render_recipient(text: &mut impl Text, row: Recipient<'_>) -> Result<(), Error> {
    let status = match (row.state, row.uncertain) {
        (4, 0 | 1) => "Accepted by the relay; final mailbox delivery is not confirmed.\n",
        (5, 0) => "Failed; no further delivery attempts are scheduled.\n",
        (6, 0) => "Canceled.\n",
        (7, 1) => "Delivery outcome unknown; the recipient may have received this message.\n",
        _ => return Err(Error::Integrity),
    };
    detail(text, "\nRecipient: ", row.address, 254)?;
    append(text, status)?;
    detail(text, "Reason: ", reason_text(row.reason)?, 64)?;
    for (reply, label) in [(row.rcpt, "RCPT reply: "), (row.data, "Message reply: ")] {
        if let Some(reply) = reply {
            detail(text, label, reply, 4096)?;
        }
    }
    detail(text, "Diagnostic: ", row.diagnostic, 512)
}

pub(crate) fn decimal(mut value: u64, buffer: &mut [u8; 20]) -> &str {
    let mut start = buffer.len();
    loop {
        start -= 1;
        if let Some(digit) = buffer.get_mut(start) {
            *digit = b'0' + (value % 10) as u8;
        }
        value /= 10;
        if value == 0 || start == 0 {
            break;
        }
    }
    buffer
        .get(start..)
        .and_then(|digits| std::str::from_utf8(digits).ok())
        .unwrap_or("0")
}

pub(crate) fn outcome(state: i64, uncertain: i64) -> Result<&'static str, Error> {
    Ok(match (state, uncertain) {
        (4, 0) => "Accepted by the relay: ",
        (4, 1) => "Accepted by the relay, outcome uncertain: ",
        (5, 0) => "Failed: ",
        (6, 0) => "Canceled: ",
        (7, 1) => "Delivery outcome unknown: ",
        _ => return Err(Error::Integrity),
    })
}

pub(crate) const COMPACT_INTRO: &str = "\nThis compact report omits per-recipient replies. The submission's\ndelivery status keeps them until the submission is retired, which may\nalready have happened.\n\n";

pub(crate) fn count_line(
    text: &mut impl Text,
    state: i64,
    uncertain: i64,
    number: i64,
) -> Result<(), Error> {
    append(text, outcome(state, uncertain)?)?;
    let mut buffer = [0; 20];
    let number = u64::try_from(number).map_err(|_| Error::Integrity)?;
    append(text, decimal(number, &mut buffer))?;
    append(text, "\n")
}
