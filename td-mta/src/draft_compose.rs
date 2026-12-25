//! Compose a draft, with what the store keeps beside its bytes.
use crate::{
    admission::work::{Charge, Meter, Stop},
    compose_text::{compose_attachments, Attachment, Message},
    ids::BlobId,
    ports::{Clock, Error},
    receiving_data::Content,
};
use td_alloc::Reservations;
use td_crypto::{Crypto, Digest, Entropy, Provider, SystemEntropy};

/// Bytes hashed for one charge.
const CHUNK: usize = 64 * 1024;
/// The most messages a draft names from each of the fields that link it.
const LINKS: usize = 32;

/// The message with `parts` attached, in at most `maximum` bytes, and the
/// digest of its bytes.
pub(crate) fn compose(
    admission: &dyn Reservations,
    message: &Message<'_>,
    parts: &[Attachment<'_>],
    maximum: u64,
    clock: &dyn Clock,
    meter: &mut Meter,
) -> Result<(Content, [u8; 32]), Error> {
    let mut random = [0; 16];
    SystemEntropy::try_new()?.fill(&mut random)?;
    let mut boundary = [0; 64];
    let boundary = td_alloc::format_into(
        &mut boundary,
        format_args!("=_td_mta_{}", BlobId::from_bytes(random)),
    )
    .map_err(|_| Error::Capacity)?;
    let mut bytes = Vec::new();
    let length = compose_attachments(message, parts, boundary, maximum, clock, meter, |part| {
        td_alloc::extend_from_slice_in(admission, &mut bytes, part).map_err(|_| Error::Capacity)
    })?;
    if length != bytes.len() as u64 {
        return Err(Error::Corrupt);
    }
    let mut hash = Provider.sha256()?;
    for chunk in bytes.chunks(CHUNK) {
        charge(clock, meter, chunk.len())?;
        hash.update(chunk)?;
    }
    let digest = hash.finish()?;
    let links = message.references.iter().rev().take(LINKS);
    let links = links.chain(message.in_reply_to.iter().rev().take(LINKS));
    let mut anchors = Vec::new();
    for id in links.copied().chain([message.message_id]) {
        charge(clock, meter, id.len())?;
        let id = td_alloc::string_in(admission, id).map_err(|_| Error::Capacity)?;
        td_alloc::push_in(admission, &mut anchors, id).map_err(|_| Error::Capacity)?;
    }
    let content = Content {
        bytes,
        anchors,
        message_id: td_alloc::string_in(admission, message.message_id)
            .map_err(|_| Error::Capacity)?,
    };
    Ok((content, digest))
}

fn charge(clock: &dyn Clock, meter: &mut Meter, bytes: usize) -> Result<(), Error> {
    let charge = Charge {
        io_bytes: bytes as u64,
        records: 1,
        ..Charge::default()
    };
    let now = clock.sample()?.monotonic;
    meter.charge(now, charge).map_err(|stop| match stop {
        Stop::Deadline => Error::Deadline,
        _ => Error::Capacity,
    })
}
