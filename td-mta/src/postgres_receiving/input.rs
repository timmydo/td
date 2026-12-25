//! Trusted receiving facts and bounded DATA preparation before publication.
use super::*;
use crate::{admission::work::Meter, format::row::ReceiptTls, ports::Clock, receiving_data};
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
) -> Result<(receiving_data::Content, Provenance), Error> {
    let maximum = binding.upload_maximum();
    let content =
        receiving_data::content(admission, maximum, message, email, clock, meter, results)
            .map_err(|error| match error {
                receiving_data::Error::Input(e) => Error::Input(e),
                receiving_data::Error::Capacity => Error::Capacity,
                receiving_data::Error::HeaderLimit => Error::HeaderLimit,
                receiving_data::Error::Integrity => Error::Integrity,
            })?;
    Ok((content, provenance(admission, message)?))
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
