//! Trusted receiving facts and bounded DATA preparation before publication.
use super::*;
use crate::{
    admission::work::Meter, format::row::ReceiptTls, ports::Clock, receiving_headers as headers,
};
use std::net::IpAddr;

pub use crate::receiving_input::Message;

#[derive(Clone)]
pub(super) struct Provenance {
    pub peer: IpAddr,
    pub tls: i64,
    pub gateway: Option<String>,
    pub ehlo: String,
    pub reverse: String,
    pub recipients: Vec<String>,
    pub received_at: i64,
}

pub(super) fn prepare(
    admission: &td_alloc::Alloc,
    binding: &Binding,
    message: &Message<'_>,
    email: EmailId,
    clock: &impl Clock,
    meter: &mut Meter,
    results: Option<&crate::sender_authentication::Results>,
) -> Result<(Vec<u8>, Vec<String>, String, Provenance), Error> {
    let maximum = binding.upload_maximum().min(32 * 1024 * 1024);
    let allowance = headers::allowance(message.hostname, results).map_err(Error::Input)?;
    if message.header_bytes == 0
        || message.header_bytes > 1024 * 1024
        || message.header_bytes > maximum
        || message.bytes.len() > maximum.checked_sub(allowance).ok_or(Error::Capacity)?
    {
        return Err(Error::Capacity);
    }
    // Prepay bounded metadata validation, encoding, copies and trace scratch.
    charge(
        clock,
        meter,
        4 * crate::format::MAX_VALUE_BYTES,
        2 * crate::format::MAX_VALUE_BYTES + allowance,
    )?;
    let provenance = provenance(admission, message)?;
    let trace = headers::trace(
        admission,
        &message.receipt,
        message.hostname,
        message.extended,
        email,
        message.received_at,
        results,
    )
    .map_err(Error::Input)?;
    let mut last = clock.sample().map_err(Error::Input)?.monotonic;
    let cap = crate::ports::Deadline::after(crate::ports::Tick(0), meter.deadline().tick().0)
        .map_err(Error::Input)?;
    let mut work = headers::Work {
        clock,
        deadline: cap,
        meter,
        last: &mut last,
    };
    let output_limit = message
        .bytes
        .len()
        .checked_add(allowance)
        .filter(|size| *size <= maximum)
        .ok_or(Error::Capacity)?;
    // Filtering only removes input; allowance includes trace and separator.
    let mut bytes =
        td_alloc::with_capacity_in(admission, output_limit).map_err(|_| Error::Capacity)?;
    let append = |part: &[u8]| {
        if bytes
            .len()
            .checked_add(part.len())
            .is_none_or(|size| size > output_limit)
        {
            return Err(crate::ports::Error::Capacity);
        }
        bytes.extend_from_slice(part);
        Ok(())
    };
    let header = crate::receiving_data::filter(message, trace.as_bytes(), append, &mut work)
        .map_err(|error| match error {
            crate::receiving_data::Error::Input(e) => Error::Input(e),
            crate::receiving_data::Error::HeaderLimit => Error::HeaderLimit,
            crate::receiving_data::Error::Integrity => Error::Integrity,
        })?;
    let (anchors, own) = header
        .thread_identifiers(admission, &mut work)
        .map_err(Error::Input)?;
    charge(clock, work.meter, 0, 0)?;
    Ok((bytes, anchors, own, provenance))
}
pub(super) fn validate_receipt(message: &Message<'_>) -> Result<(), Error> {
    message.validate_receipt().map_err(|_| Error::Integrity)
}

pub(super) fn provenance(
    admission: &td_alloc::Alloc,
    message: &Message<'_>,
) -> Result<Provenance, Error> {
    validate_receipt(message)?;
    let mut recipients = td_alloc::with_capacity_in(
        admission,
        usize::try_from(message.receipt.recipients.count()).map_err(|_| Error::Capacity)?,
    )
    .map_err(|_| Error::Capacity)?;
    for address in message
        .receipt
        .recipients
        .iter()
        .map_err(|_| Error::Integrity)?
    {
        td_alloc::push_in(
            admission,
            &mut recipients,
            copy(admission, address.map_err(|_| Error::Integrity)?)?,
        )
        .map_err(|_| Error::Capacity)?;
    }
    Ok(Provenance {
        peer: message.receipt.peer,
        tls: match message.receipt.tls {
            ReceiptTls::Plain => 0,
            ReceiptTls::Tls12 => 1,
            ReceiptTls::Tls13 => 2,
        },
        gateway: message
            .receipt
            .gateway
            .map(|g| copy(admission, g))
            .transpose()?,
        ehlo: copy(admission, message.receipt.ehlo)?,
        reverse: copy(admission, message.receipt.reverse_path)?,
        recipients,
        received_at: message.received_at,
    })
}
