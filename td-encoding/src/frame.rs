//! Nonempty messages with a four-byte big-endian payload length.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Limit,
}

fn validate(size: usize, limit: usize) -> Result<usize, Error> {
    if size == 0 {
        Err(Error::Invalid)
    } else if size > limit {
        Err(Error::Limit)
    } else {
        Ok(size)
    }
}

pub fn length(header: [u8; 4], limit: usize) -> Result<usize, Error> {
    let size = usize::try_from(u32::from_be_bytes(header)).map_err(|_| Error::Limit)?;
    validate(size, limit)
}

pub fn header(size: usize, limit: usize) -> Result<[u8; 4], Error> {
    let length = u32::try_from(validate(size, limit)?).map_err(|_| Error::Limit)?;
    Ok(length.to_be_bytes())
}

/// Leave the output unchanged on refusal and return only the written prefix.
pub fn encode_into<'a>(payload: &[u8], out: &'a mut [u8], limit: usize) -> Result<&'a [u8], Error> {
    let prefix = header(payload.len(), limit)?;
    let size = prefix
        .len()
        .checked_add(payload.len())
        .ok_or(Error::Limit)?;
    let frame = out.get_mut(..size).ok_or(Error::Limit)?;
    let (head, body) = frame
        .split_at_mut_checked(prefix.len())
        .ok_or(Error::Limit)?;
    head.copy_from_slice(&prefix);
    body.copy_from_slice(payload);
    Ok(frame)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn length_is_nonzero_bounded_and_representable_on_the_wire() {
        assert_eq!(header(0, 3), Err(Error::Invalid));
        assert_eq!(length([0; 4], 3), Err(Error::Invalid));
        assert_eq!(header(4, 3), Err(Error::Limit));
        assert_eq!(length([0, 0, 0, 4], 3), Err(Error::Limit));
        assert_eq!(length([0, 0, 1, 2], 258), Ok(258));
        if let Ok(too_large) = usize::try_from(u64::from(u32::MAX) + 1) {
            assert_eq!(header(too_large, usize::MAX), Err(Error::Limit));
        }
    }

    #[test]
    fn output_is_atomic_and_does_not_touch_spare_space() {
        let mut out = [0xff; 8];
        assert_eq!(encode_into(b"abc", &mut out, 2), Err(Error::Limit));
        assert_eq!(
            encode_into(b"abc", out.get_mut(..6).unwrap(), 3),
            Err(Error::Limit)
        );
        assert_eq!(out, [0xff; 8]);
        assert_eq!(encode_into(b"abc", &mut out, 3).unwrap(), b"\0\0\0\x03abc");
        assert_eq!(out.last(), Some(&0xff));
    }
}
