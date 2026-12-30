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

/// The longest link the desktop portal's `OpenURI` takes.
pub const MAX_WEB_LINK: usize = 8192;

/// Why `web_link` refuses a text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotWeb {
    /// It has another scheme than `http` and `https`, or none.
    Scheme,
    Long,
    /// No host after `//`, or whitespace or a control character.
    Form,
}

/// The scheme of the one `http` or `https` link that `uri` is, in any case,
/// by the portal's rule. td-portal holds what it is asked to open to it, and
/// td-term the links in a person's own launcher entries.
pub fn web_link(uri: &str) -> Result<&'static str, NotWeb> {
    let (scheme, rest) = uri.split_once(':').ok_or(NotWeb::Scheme)?;
    let scheme = ["https", "http"]
        .into_iter()
        .find(|known| scheme.eq_ignore_ascii_case(known))
        .ok_or(NotWeb::Scheme)?;
    if uri.len() > MAX_WEB_LINK {
        return Err(NotWeb::Long);
    }
    let host = rest
        .strip_prefix("//")
        .and_then(|rest| rest.split(['/', '?', '#']).next());
    if host.is_none_or(str::is_empty) || uri.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(NotWeb::Form);
    }
    Ok(scheme)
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

const PLACEHOLDER: &str = "{url}";
const FALLBACK: &str = "xdg-open";

/// The first nonblank command wins. Keep its words borrowed and never
/// interpret target bytes as command syntax.
pub struct Browser<'a> {
    command: &'a str,
    program: &'a str,
}

impl<'a> Browser<'a> {
    /// Return the offending command if its program holds a placeholder.
    pub fn select(
        configured: Option<&'a str>,
        environment: Option<&'a str>,
    ) -> Result<Self, &'a str> {
        let command = configured
            .filter(|s| !s.trim().is_empty())
            .or_else(|| environment.filter(|s| !s.trim().is_empty()))
            .unwrap_or(FALLBACK);
        let program = command.split_whitespace().next().unwrap_or(FALLBACK);
        if program.contains(PLACEHOLDER) {
            return Err(command);
        }
        Ok(Self { command, program })
    }

    pub fn program(&self) -> &'a str {
        self.program
    }

    /// Reserve for the widest compound word before emitting any argument.
    /// Plain words and bare placeholders never need scratch.
    pub fn arguments_in(
        &self,
        admission: &dyn td_alloc::Reservations,
        scratch: &mut String,
        target: &str,
        mut emit: impl FnMut(&str),
    ) -> Result<(), td_alloc::Error> {
        let words = || {
            self.command
                .split_whitespace()
                .skip(1)
                .map(|word| match word {
                    "\"{url}\"" | "'{url}'" => PLACEHOLDER,
                    other => other,
                })
        };
        let mut width = 0;
        for word in words() {
            if word == PLACEHOLDER {
                continue;
            }
            let count = word.matches(PLACEHOLDER).count();
            if count != 0 {
                let literal = word.len() - count * PLACEHOLDER.len();
                width = width.max(
                    target
                        .len()
                        .checked_mul(count)
                        .and_then(|bytes| bytes.checked_add(literal))
                        .ok_or(td_alloc::Error)?,
                );
            }
        }
        td_alloc::reserve_string_in(admission, scratch, width.saturating_sub(scratch.len()))?;
        let mut placed = false;
        for word in words() {
            if word == PLACEHOLDER {
                emit(target);
            } else if !word.contains(PLACEHOLDER) {
                emit(word);
                continue;
            } else {
                scratch.clear();
                for (index, part) in word.split(PLACEHOLDER).enumerate() {
                    if index != 0 {
                        td_alloc::push_str_in(admission, scratch, target)?;
                    }
                    td_alloc::push_str_in(admission, scratch, part)?;
                }
                emit(scratch);
            }
            placed = true;
        }
        if !placed {
            emit(target);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn one_web_link_has_a_host_and_no_blank_and_fits_the_portal() {
        for (uri, scheme) in [
            ("https://example.org/a?b=c#d", "https"),
            ("HTTP://example.org", "http"),
            ("https://e.example/a=b&c='d'$x;*|y", "https"),
        ] {
            assert_eq!(web_link(uri), Ok(scheme), "{uri}");
        }
        for (uri, why) in [
            ("", NotWeb::Scheme),
            ("example.org", NotWeb::Scheme),
            ("file:///etc/passwd", NotWeb::Scheme),
            ("javascript:alert(1)", NotWeb::Scheme),
            ("td-mux://box2/codex", NotWeb::Scheme),
            ("-https://a", NotWeb::Scheme),
            ("https:example.org", NotWeb::Form),
            ("https://", NotWeb::Form),
            ("https:///a", NotWeb::Form),
            ("https://?a", NotWeb::Form),
            ("https://a b", NotWeb::Form),
            ("https://a\n", NotWeb::Form),
            ("https://a/\u{85}", NotWeb::Form),
        ] {
            assert_eq!(web_link(uri), Err(why), "{uri:?}");
        }
        let mut long = String::from("https://e.example/");
        long.extend(core::iter::repeat_n('a', MAX_WEB_LINK - long.len()));
        assert_eq!(web_link(&long), Ok("https"));
        long.push('a');
        assert_eq!(web_link(&long), Err(NotWeb::Long));
    }

    #[test]
    fn arguments_borrow_words_and_reuse_one_compound_buffer() -> Result<(), td_alloc::Error> {
        let none = Alloc::new(0);
        let mut scratch = String::new();
        let target = "https://e/{url}";
        for (command, expected) in [
            ("b arg", ["arg", target]),
            ("b arg '{url}'", ["arg", target]),
        ] {
            let Ok(browser) = Browser::select(Some(command), None) else {
                return Err(td_alloc::Error);
            };
            let mut words = Vec::new();
            browser.arguments_in(&none, &mut scratch, target, |s| words.push(s.to_owned()))?;
            assert_eq!(words, expected);
            assert_eq!(scratch.capacity(), 0);
        }
        let Ok(browser) = Browser::select(Some("b first --x={url} {url}:{url}"), None) else {
            return Err(td_alloc::Error);
        };
        let mut words = Vec::new();
        scratch.push_str("old");
        assert!(browser
            .arguments_in(&none, &mut scratch, target, |s| words.push(s.to_owned()))
            .is_err());
        assert!(words.is_empty());
        assert_eq!(scratch, "old");
        let one = Alloc::new(1);
        for storage in [&one, &none] {
            words.clear();
            browser.arguments_in(storage, &mut scratch, target, |s| words.push(s.to_owned()))?;
            assert_eq!(
                words,
                [
                    "first",
                    "--x=https://e/{url}",
                    "https://e/{url}:https://e/{url}"
                ]
            );
        }
        Ok(())
    }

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
