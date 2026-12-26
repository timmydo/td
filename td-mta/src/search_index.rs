//! Complete search interpretation, rebuilt only from a verified immutable body.
use crate::{
    admission::work::{Charge, Meter},
    clock::RuntimeClock,
    jmap_request::dispatch::{collect_search_start, SearchFields},
    limits::Limits,
    ports::Error,
    store_fs::PinnedBlob,
};
use std::time::Instant;
use td_crypto::{BulkSha256, Digest};

pub(crate) const MAX_BYTES: usize = SearchFields::MAX_ENCODED;
pub(crate) struct Prepared {
    pub(crate) fields: Vec<u8>,
    pub(crate) candidate_text: String,
    /// The message may hold more than the fields say.
    pub(crate) incomplete: bool,
    pub(crate) digest: [u8; 32],
}

pub(crate) fn compatible(limits: &Limits) -> bool {
    limits.header_bytes == 256 * 1024 && limits.mime_parts == 1024 && limits.mime_depth == 32
}

pub(crate) fn digest(
    body_digest: &[u8; 32],
    body_length: u64,
    fields: &[u8],
    deadline: Instant,
) -> Result<[u8; 32], Error> {
    if fields.len() > MAX_BYTES {
        return Err(Error::Invalid);
    }
    check_deadline(deadline)?;
    let mut hash = BulkSha256::try_new()?;
    hash.update(b"td-mta-search-fields-v1\0")?;
    hash.update(body_digest)?;
    hash.update(&body_length.to_be_bytes())?;
    hash.update(&(fields.len() as u64).to_be_bytes())?;
    for chunk in fields.chunks(65536) {
        check_deadline(deadline)?;
        hash.update(chunk)?;
    }
    let result = hash.finish()?;
    check_deadline(deadline)?;
    Ok(result)
}

fn check_deadline(deadline: Instant) -> Result<(), Error> {
    if Instant::now() >= deadline {
        Err(Error::Deadline)
    } else {
        Ok(())
    }
}

fn operation(error: crate::jmap_request::dispatch::Error) -> Error {
    use crate::jmap_request::dispatch::Error as Search;
    match error {
        Search::Storage(error) => error,
        Search::ExecutionDeadline => Error::Deadline,
        Search::StorageCapacity | Search::MessageCost | Search::ResponseCapacity => Error::Capacity,
        _ => Error::Invalid,
    }
}

/// What reading one message for its text may cost.
pub(crate) const MESSAGE: Charge = Charge {
    io_bytes: 512 * 1024 * 1024,
    records: 64 * 1024 * 1024,
    output_bytes: 128 * 1024 * 1024,
    unlinks: 0,
};

/// What can be said of any message, whatever is in it: if it cannot be read
/// to its end, what comes before that, marked as incomplete.
pub(crate) fn prepare(
    pin: &mut PinnedBlob<'_, '_>,
    most: Charge,
    deadline: Instant,
) -> Result<Prepared, Error> {
    use crate::ports::BlobReader;
    check_deadline(deadline)?;
    let clock = RuntimeClock::new();
    let mut work = Meter::new(clock.deadline_before(deadline)?, most);
    let limits = Limits {
        header_bytes: 256 * 1024,
        mime_parts: 1024,
        mime_depth: 32,
        ..Limits::default()
    };
    let collected = collect_search_start(pin, &limits, &clock, &mut work);
    pin.check_deadline()?;
    check_deadline(deadline)?;
    let fields = collected.map_err(operation)?;
    let incomplete = fields.incomplete();
    let fields = fields.encode().map_err(operation)?;
    pin.check_deadline()?;
    let digest = digest(pin.digest(), pin.len(), &fields, deadline)?;
    let candidate_text = candidate_text(&fields, deadline)?;
    Ok(Prepared {
        fields,
        candidate_text,
        incomplete,
        digest,
    })
}

// Keep field boundaries and replace NUL, which text columns refuse. Operands
// containing NUL are never used as index filters; the matcher sees original fields.
fn candidate_text(encoded: &[u8], deadline: Instant) -> Result<String, Error> {
    if encoded.len() > MAX_BYTES {
        return Err(Error::Invalid);
    }
    check_deadline(deadline)?;
    let mut text = Vec::new();
    text.try_reserve_exact(encoded.len())
        .map_err(|_| Error::Capacity)?;
    let mut rest = encoded;
    let mut count = 0usize;
    while !rest.is_empty() {
        count = count.checked_add(1).ok_or(Error::Invalid)?;
        check_deadline(deadline)?;
        if count > SearchFields::MAX_FIELDS {
            return Err(Error::Invalid);
        }
        let size = u32::from_be_bytes(
            rest.get(..4)
                .ok_or(Error::Invalid)?
                .try_into()
                .map_err(|_| Error::Invalid)?,
        );
        rest = rest.get(4..).ok_or(Error::Invalid)?;
        if size == SearchFields::INCOMPLETE && rest.is_empty() {
            break;
        }
        let (field, after) = rest.split_at_checked(size as usize).ok_or(Error::Invalid)?;
        rest = after;
        std::str::from_utf8(field).map_err(|_| Error::Invalid)?;
        for chunk in field.chunks(65536) {
            check_deadline(deadline)?;
            text.extend(
                chunk
                    .iter()
                    .map(|byte| if *byte == 0 { b'\n' } else { *byte }),
            );
        }
        text.push(b'\n');
    }
    check_deadline(deadline)?;
    if text.len() > SearchFields::MAX_BYTES + SearchFields::MAX_FIELDS {
        return Err(Error::Invalid);
    }
    String::from_utf8(text).map_err(|_| Error::Invalid)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    fn encoded(fields: &[&str]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for field in fields {
            bytes.extend_from_slice(&(field.len() as u32).to_be_bytes());
            bytes.extend_from_slice(field.as_bytes());
        }
        bytes
    }
    #[test]
    fn candidate_text_preserves_unicode_and_separates_fields_and_nul() {
        let deadline = Instant::now() + std::time::Duration::from_secs(3600);
        assert_eq!(
            candidate_text(&encoded(&["αβγ straße", "100%_\\", "nul\0value"]), deadline),
            Ok("αβγ straße\n100%_\\\nnul\nvalue\n".into())
        );
        assert_eq!(candidate_text(&[], deadline), Ok(String::new()));
    }
    #[test]
    fn candidate_text_refuses_bad_framing_utf8_and_expiry() {
        let deadline = Instant::now() + std::time::Duration::from_secs(3600);
        for bytes in [
            &[0, 0, 0][..],
            &[0, 0, 0, 2, b'a'][..],
            &[0, 0, 0, 1, 255][..],
        ] {
            assert_eq!(candidate_text(bytes, deadline), Err(Error::Invalid));
        }
        assert_eq!(
            candidate_text(&encoded(&["x"]), Instant::now()),
            Err(Error::Deadline)
        );
    }

    #[test]
    fn digest_preserves_expiry_as_an_operational_error() {
        assert_eq!(
            digest(&[0; 32], 0, &[], Instant::now()),
            Err(Error::Deadline)
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(3600);
        assert!(digest(&[0; 32], 0, &[], deadline).is_ok());
    }

    #[test]
    fn preparation_marks_what_it_cannot_read_but_refuses_expired_work() {
        use crate::ports::{Clock, Tick, Time};
        struct Fixed;
        impl Clock for Fixed {
            fn sample(&self) -> Result<Time, Error> {
                Ok(Time {
                    utc_ms: 0,
                    monotonic: Tick(1),
                })
            }
        }
        crate::store_fs::with_pinned_fixture(
            b"Content-Type: message/global\r\n\r\nbody",
            &Fixed,
            |mut pin| {
                assert!(matches!(
                    prepare(&mut pin, MESSAGE, Instant::now()),
                    Err(Error::Deadline)
                ));
                let later = Instant::now() + std::time::Duration::from_secs(3600);
                let prepared = prepare(&mut pin, MESSAGE, later).unwrap();
                assert!(prepared.incomplete);
            },
        );
    }
}
