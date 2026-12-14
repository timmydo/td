//! Targets handed to the configured browser. The host owns process creation.
use td_std::string::String;

/// Whether `url` is one `url` opens: an `http://` or `https://` scheme in
/// any case, at least one byte after it and that not a further `/`, and
/// no whitespace, control character or backslash. A browser reads `\`
/// as `/` and skips slashes after the scheme, so a URL holding either
/// opens a host other than the one its text appears to name.
pub fn is_url(url: &str) -> bool {
    let rest = ["https://", "http://"].into_iter().find_map(|scheme| {
        url.get(..scheme.len())
            .filter(|head| head.eq_ignore_ascii_case(scheme))
            .and_then(|_| url.get(scheme.len()..))
    });
    !rest.is_none_or(|rest| rest.is_empty() || rest.starts_with('/'))
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
}

#[derive(Debug, PartialEq, Eq)]
pub enum FileError {
    Path,
    Storage,
}

impl From<td_alloc::Error> for FileError {
    fn from(_: td_alloc::Error) -> Self {
        Self::Storage
    }
}

/// Encode an absolute Unix path as one UTF-8 file URL. Measure the
/// escaped bytes before admitting storage so expansion cannot grow it.
pub fn file_url_in(
    admission: &dyn td_alloc::Reservations,
    path: &[u8],
) -> Result<String, FileError> {
    const PREFIX: &str = "file://";
    let text = core::str::from_utf8(path).map_err(|_| FileError::Path)?;
    if !text.starts_with('/') {
        return Err(FileError::Path);
    }
    let literal = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte);
    let len = text
        .bytes()
        .try_fold(PREFIX.len(), |n, byte| {
            n.checked_add(if literal(byte) { 1 } else { 3 })
        })
        .ok_or(FileError::Storage)?;
    let mut url = String::new();
    td_alloc::reserve_string_in(admission, &mut url, len)?;
    td_alloc::push_str_in(admission, &mut url, PREFIX)?;
    for byte in text.bytes() {
        if literal(byte) {
            td_alloc::push_str_in(
                admission,
                &mut url,
                char::from(byte).encode_utf8(&mut [0; 4]),
            )?;
        } else {
            td_alloc::write_fmt_in(admission, &mut url, format_args!("%{byte:02X}"))
                .map_err(|_| FileError::Storage)?;
        }
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn encoding_validates_before_reserving_and_uses_one_attempt() -> Result<(), FileError> {
        let none = Alloc::new(0);
        for path in [b"rel".as_slice(), b"/\xff"] {
            assert_eq!(file_url_in(&none, path), Err(FileError::Path));
        }
        let path = "/é?a#% b".as_bytes();
        assert_eq!(file_url_in(&none, path), Err(FileError::Storage));
        assert_eq!(
            file_url_in(&Alloc::new(1), path)?,
            "file:///%C3%A9%3Fa%23%25%20b"
        );
        Ok(())
    }
}
