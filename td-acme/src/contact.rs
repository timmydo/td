//! Bounded ASCII mailbox validation shared with the mail server.
pub const MAX_ADDRESS: usize = 254;
pub const MAX_LOCAL_BYTES: usize = 64;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidContact;
pub fn atext(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'/'
                | b'='
                | b'?'
                | b'^'
                | b'_'
                | b'`'
                | b'{'
                | b'|'
                | b'}'
                | b'~'
        )
}
fn put(output: &mut [u8], length: &mut usize, byte: u8) -> Result<(), InvalidContact> {
    *output.get_mut(*length).ok_or(InvalidContact)? = byte;
    *length = length.checked_add(1).ok_or(InvalidContact)?;
    Ok(())
}
/// Internal canonical key: decoded local part, NUL separator, folded domain.
/// This is not a message-header or complete SMTP path parser. Local case is
/// preserved for sender identity checks. Inbound alias keys fold it separately.
/// Only the returned prefix is valid. Error may leave partial source bytes in
/// output; neither error nor success scrubs caller storage. No allocation.
pub fn mailbox_key<'a>(
    input: &str,
    output: &'a mut [u8; MAX_ADDRESS],
) -> Result<&'a [u8], InvalidContact> {
    if input.len() > MAX_ADDRESS || !input.is_ascii() {
        return Err(InvalidContact);
    }
    let (local, domain) = input.rsplit_once('@').ok_or(InvalidContact)?;
    if td_http::config::values::dns_name(domain).is_err()
        || local.is_empty()
        || local.len() > MAX_LOCAL_BYTES
    {
        return Err(InvalidContact);
    }
    let mut length = 0;
    if let Some(body) = local.strip_prefix('"') {
        let body = body.strip_suffix('"').ok_or(InvalidContact)?;
        let mut bytes = body.bytes();
        while let Some(byte) = bytes.next() {
            let byte = if byte == b'\\' {
                let escaped = bytes.next().ok_or(InvalidContact)?;
                if !(32..=126).contains(&escaped) {
                    return Err(InvalidContact);
                }
                escaped
            } else {
                if !(32..=126).contains(&byte) || byte == b'"' {
                    return Err(InvalidContact);
                }
                byte
            };
            put(output, &mut length, byte)?;
        }
        if length == 0 {
            return Err(InvalidContact);
        }
    } else {
        if !local
            .split('.')
            .all(|atom| !atom.is_empty() && atom.bytes().all(atext))
        {
            return Err(InvalidContact);
        }
        for byte in local.bytes() {
            put(output, &mut length, byte)?;
        }
    }
    put(output, &mut length, 0)?;
    for byte in domain.bytes() {
        put(output, &mut length, byte.to_ascii_lowercase())?;
    }
    output.get(..length).ok_or(InvalidContact)
}
