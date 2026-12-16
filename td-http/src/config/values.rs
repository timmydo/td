//! DNS syntax for configured endpoints and generated certificate names.
pub const MAX_DOMAIN_BYTES: usize = 243;
pub const MAX_CERTIFICATE_NAME_BYTES: usize = 253;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidName;

/// Validate a configured endpoint/routing name without DNS lookup or folding.
pub fn dns_name(input: &str) -> Result<(), InvalidName> {
    if dns_valid(input, MAX_DOMAIN_BYTES) {
        Ok(())
    } else {
        Err(InvalidName)
    }
}
/// Validate a derived certificate name using its separate 253-byte ceiling.
pub fn certificate_name(input: &str) -> Result<(), InvalidName> {
    if dns_valid(input, MAX_CERTIFICATE_NAME_BYTES) {
        Ok(())
    } else {
        Err(InvalidName)
    }
}
fn dns_valid(input: &str, maximum: usize) -> bool {
    !input.is_empty()
        && input.len() <= maximum
        && input.is_ascii()
        && input
            .rsplit('.')
            .next()
            .is_some_and(|label| !label.bytes().all(|b| b.is_ascii_digit()))
        && input.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}
