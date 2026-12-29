//! Browser URL parsing. Reserve for all scratch and output while
//! reading an address. Owners account for the parts they retain.
use td_alloc::{Budget, Scratch};
use td_js::Termination;
use td_url::{AddressError, Buffers, Reference, Url, BROWSER};

pub const MAX_URL: usize = BROWSER.max_bytes();

/// The window only gets a count. For a string rejected before conversion
/// the count is the length already known to the script engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Length {
    Bytes(usize),
    Utf16(usize),
}

pub(super) fn attempted<T>(
    host: &mut dyn crate::PageHost,
    result: Result<T, AddressError>,
) -> Result<Option<T>, Termination> {
    if let Err(AddressError::Length { bytes, max }) = &result {
        // The socket parser alone uses an extended internal spelling.
        host.long_address(Length::Bytes(
            bytes.saturating_sub(max.saturating_sub(MAX_URL)),
        ));
    }
    optional(result)
}

// Only the private HTTPS spelling of a wss: URL has a longer scheme.
pub(super) const SOCKET: td_url::Addresses =
    td_url::Addresses::new(MAX_URL + "https:".len() - "wss:".len());

fn read<T>(
    memory: &Budget,
    parse: impl FnOnce(&mut Buffers<'_>) -> Result<T, AddressError>,
) -> Result<T, AddressError> {
    let mut scratch = Scratch::new(memory).map_err(|_| AddressError::Storage)?;
    parse(&mut |bytes| scratch.buffer(bytes, td_alloc::string_with_capacity_in))
}

pub fn parse(memory: &Budget, text: &str) -> Result<Url, AddressError> {
    read(memory, |supply| BROWSER.parse(text, supply))
}

/// A malformed or oversized address can be declined. Exhausting storage
/// terminates the task before it can use or remember a fallback.
pub(crate) fn optional<T>(result: Result<T, AddressError>) -> Result<Option<T>, Termination> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(AddressError::Storage) => Err(Termination::OutOfMemory),
        Err(_) => Ok(None),
    }
}

pub(crate) fn canonical(memory: &Budget, text: &str) -> Result<Option<Url>, Termination> {
    canonical_within(memory, text, BROWSER)
}

pub(super) fn canonical_within(
    memory: &Budget,
    text: &str,
    limit: td_url::Addresses,
) -> Result<Option<Url>, Termination> {
    Ok(optional(read(memory, |supply| limit.parse(text, supply)))?
        .filter(|url| text.strip_prefix(url.origin()) == Some(url.path_and_query())))
}

pub fn resolve(memory: &Budget, base: &Url, href: &str) -> Result<Reference, AddressError> {
    resolve_within(memory, base, href, BROWSER)
}

pub(super) fn resolve_within(
    memory: &Budget,
    base: &Url,
    href: &str,
    limit: td_url::Addresses,
) -> Result<Reference, AddressError> {
    read(memory, |supply| limit.resolve(base, href, supply))
}

pub fn join(memory: &Budget, base: &Url, location: &str) -> Result<Url, AddressError> {
    read(memory, |supply| {
        td_url::Addresses::join(BROWSER, base, location, supply)
    })
}

pub fn address(memory: &Budget, text: &str) -> Result<Reference, AddressError> {
    read(memory, |supply| BROWSER.address(text, supply))
}

pub fn base(memory: &Budget, page: &Url, href: &str) -> Result<Url, AddressError> {
    read(memory, |supply| BROWSER.base(page, href, supply))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn long_browser_address_exact_buffers_include_one_byte_paths() {
        let b = Budget::new(4096).unwrap();
        let before = b.used();
        let capacity = read(&b, |supply| {
            Ok(supply(1).ok_or(AddressError::Storage)?.capacity())
        });
        assert_eq!(capacity, Ok(1));
        assert_eq!(b.used(), before);
    }

    #[test]
    #[allow(clippy::panic)]
    fn long_browser_address_refuses_and_returns_scratch() {
        let text = format!("https://app.test/{}", "a".repeat(6000));
        let small = Budget::new(4096).unwrap();
        let used = small.used();
        assert_eq!(address(&small, &text), Err(AddressError::Storage));
        assert_eq!(small.used(), used);
        for attempts in 0..32 {
            let b = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
            let before = b.used();
            let parsed = address(&b, &text);
            assert_eq!(b.used(), before);
            if let Ok(Reference::Fetch { url, .. }) = parsed {
                assert!(url.retained_bytes() >= text.len());
                return;
            }
            assert_eq!(parsed, Err(AddressError::Storage));
        }
        panic!("no reservation count succeeded");
    }
}
