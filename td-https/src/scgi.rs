//! Validate a local application response before forwarding its status.
#[derive(Debug, Eq, PartialEq)]
pub struct Invalid;

/// `previous` bytes of the same prefix have already been scanned.
/// Body bytes in the final read are opaque.
pub fn response(bytes: &[u8], previous: usize) -> Result<bool, Invalid> {
    if previous > bytes.len() {
        return Err(Invalid);
    }
    let start = previous.saturating_sub(3);
    if let Some(end) = bytes
        .get(start..)
        .ok_or(Invalid)?
        .windows(4)
        .position(|p| p == b"\r\n\r\n")
    {
        let head =
            core::str::from_utf8(bytes.get(..start + end).ok_or(Invalid)?).map_err(|_| Invalid)?;
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|s| s.strip_prefix("Status: "))
            .ok_or(Invalid)?;
        if !matches!(
            status.as_bytes(),
            [b'2'..=b'5', b'0'..=b'9', b'0'..=b'9', b' ', ..]
        ) || status.bytes().any(|b| !(32..=126).contains(&b))
        {
            return Err(Invalid);
        }
        let mut length = false;
        for field in lines {
            let (name, value) = field.split_once(':').ok_or(Invalid)?;
            if name.eq_ignore_ascii_case("content-length") {
                let size = value.trim_matches([' ', '\t']);
                if length
                    || !size.bytes().all(|b| b.is_ascii_digit())
                    || size.parse::<u64>().is_err()
                {
                    return Err(Invalid);
                }
                length = true;
            }
            if name.is_empty()
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                || field.bytes().any(|b| !(32..=126).contains(&b))
                || [
                    "status",
                    "transfer-encoding",
                    "connection",
                    "upgrade",
                    "trailer",
                ]
                .iter()
                .any(|h| name.eq_ignore_ascii_case(h))
            {
                return Err(Invalid);
            }
        }
        return Ok(true);
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_delimiters_leave_binary_body_unparsed() {
        let head = b"Status: 200 OK\r\nContent-Length: 1\r\n\r\n";
        let bytes = [head.as_slice(), b"\xff"].concat();
        for i in 0..head.len() {
            assert_eq!(response(head.get(..i).unwrap_or_default(), 0), Ok(false));
            assert_eq!(response(&bytes, i), Ok(true));
        }
        assert_eq!(response(&bytes, usize::MAX), Err(Invalid));
    }
    #[test]
    fn reject_ambiguous_application_responses() {
        for header in [
            "Connection: close",
            "cOnTeNt-LeNgTh: 2",
            "Trailer: field",
            "Status: 200 OK",
        ] {
            let bytes = format!("Status: 200 OK\r\nContent-Length: 1\r\n{header}\r\n\r\n");
            assert_eq!(response(bytes.as_bytes(), 0), Err(Invalid));
        }
    }
}
