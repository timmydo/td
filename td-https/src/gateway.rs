//! Admit an HTTP request for one configured SCGI profile.
use crate::request::{BodyReader, Framing, GatewayFields, Head, HeadReader};
use crate::scgi::Invalid;

#[derive(Clone, Copy)]
pub enum Profile<'a> {
    Public,
    Session { cookie: &'a str },
}

/// A text of 64 KiB, each byte of which a browser may send as six, and the
/// names beside it.
pub(crate) const LONG_FORM: u64 = (6 * 64 + 1) << 10;

/// The longest form a session request may carry to `path`.
fn form_limit(path: &str, method: &str) -> Option<u64> {
    match (path, method) {
        ("/", _) => Some(1024),
        ("/issue", "POST") => Some(LONG_FORM),
        _ => None,
    }
}

fn cookie_name(cookie: &str) -> Option<()> {
    let suffix = cookie.strip_prefix("__Host-")?;
    if cookie.len() > 64
        || suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }

    Some(())
}

pub struct Forward<'a> {
    head: Head<'a>,
    extra: GatewayFields<'a>,
    profile: Profile<'a>,
    token: Option<&'a str>,
    host: &'a str,
    path: &'a str,
    query: &'a str,
}

/// Requires `HeadReader::gateway` to retain profile fields. The host
/// supplies the configured name and profile.
pub fn admit<'a, B: AsRef<[u8]> + AsMut<[u8]>>(
    reader: &'a HeadReader<B>,
    host: &'a str,
    port: u16,
    profile: Profile<'a>,
) -> Result<(Forward<'a>, BodyReader), Invalid> {
    if !reader.is_gateway() {
        return Err(Invalid);
    }
    let (head, extra) = reader.fields().map_err(|_| Invalid)?;
    let mut suffix = [0; 8];
    let suffix =
        td_alloc::format_into(&mut suffix, format_args!(":{port}")).map_err(|_| Invalid)?;
    let authority = head
        .host
        .strip_suffix(":443")
        .or_else(|| head.host.strip_suffix(suffix))
        .unwrap_or(head.host);
    if !authority.eq_ignore_ascii_case(host)
        || head.target_origin.is_some()
        || !matches!(head.method, "GET" | "POST")
    {
        return Err(Invalid);
    }
    let (path, query) = head.target.split_once('?').unwrap_or((head.target, ""));
    let mut token = None;
    let decoder = match profile {
        Profile::Public => BodyReader::new(head.framing, 16 << 20, 17 << 20),
        Profile::Session { cookie } => {
            cookie_name(cookie).ok_or(Invalid)?;
            let limit = form_limit(path, head.method).ok_or(Invalid)?;
            if !matches!(head.framing, Framing::Length(n) if n <= limit)
                || (head.method == "GET" && !matches!(head.framing, Framing::Length(0)))
                || head.host.strip_suffix(":443").unwrap_or(head.host) != host
                || extra.encoding.is_some()
                || extra.protocol.is_some()
                || extra.site == Some("")
                || head.origin == Some("")
            {
                return Err(Invalid);
            }
            for pair in extra.cookies.unwrap_or("").split(';').map(str::trim) {
                let field = pair.split_once('=');
                let name = field.map_or(pair, |(key, _)| key);
                if name.trim() == cookie {
                    if token.is_some() || field.is_none() || name != cookie {
                        return Err(Invalid);
                    }
                    token = Some(pair);
                }
            }
            BodyReader::new(head.framing, limit, limit)
        }
    }
    .map_err(|_| Invalid)?;

    Ok((
        Forward {
            head,
            extra,
            profile,
            token,
            host,
            path,
            query,
        },
        decoder,
    ))
}

impl Forward<'_> {
    pub fn expect_continue(&self) -> bool {
        self.head.expect_continue
    }
    pub fn header(self, n: usize, buf: &mut [u8]) -> Result<&str, core::fmt::Error> {
        let Self {
            head,
            extra,
            profile,
            token,
            host,
            path,
            query,
        } = self;
        let content = head.content_type.unwrap_or("");
        let method = head.method;
        match profile {
            Profile::Public => td_alloc::format_into(buf, format_args!(
                "CONTENT_LENGTH\0{n}\0SCGI\x001\0REQUEST_METHOD\0{method}\0PATH_INFO\0{path}\0QUERY_STRING\0{query}\0CONTENT_TYPE\0{content}\0HTTP_CONTENT_ENCODING\0{}\0",
                extra.encoding.unwrap_or("")
            )),
            Profile::Session { .. } => {
                let (name, site, end) = match extra.site {
                    Some(site) => ("HTTP_SEC_FETCH_SITE\0", site, "\0"),
                    None => ("", "", ""),
                };
                td_alloc::format_into(buf, format_args!(
                "CONTENT_LENGTH\0{n}\0SCGI\x001\0REQUEST_METHOD\0{method}\0PATH_INFO\0{path}\0QUERY_STRING\0{query}\0CONTENT_TYPE\0{content}\0HTTPS\0on\0HTTP_HOST\0{host}\0HTTP_COOKIE\0{}\0HTTP_ORIGIN\0{}\0{name}{site}{end}",
                token.unwrap_or(""), head.origin.unwrap_or("")
            ))
            }
        }
    }
}

pub fn session(cookie: &str) -> Option<Profile<'_>> {
    cookie_name(cookie)?;
    Some(Profile::Session { cookie })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn default_reader_cannot_authorize_gateway_fields() {
        let mut reader = HeadReader::new([0; 1024]);
        reader
            .feed(b"GET / HTTP/1.1\r\nHost: a.test\r\n\r\n")
            .unwrap();
        assert!(admit(&reader, "a.test", 443, Profile::Public).is_err());
    }
    #[test]
    fn only_posts_to_the_issue_path_carry_long_forms() {
        for (line, length, good) in [
            ("POST /", 1024, true),
            ("POST /", 1025, false),
            ("POST /issue", 1025, true),
            ("POST /issue", LONG_FORM, true),
            ("POST /issue", LONG_FORM + 1, false),
            ("GET /issue", 0, false),
            ("GET /", 1, false),
            ("POST /issue/", 1, false),
            ("POST /Issue", 1, false),
            ("POST /%69ssue", 1, false),
        ] {
            let head =
                format!("{line} HTTP/1.1\r\nHost: a.test\r\nContent-Length: {length}\r\n\r\n");
            let mut reader = HeadReader::gateway([0; 1024]);
            reader.feed(head.as_bytes()).unwrap();
            let profile = session("__Host-id").unwrap();
            let result = admit(&reader, "a.test", 443, profile);
            assert_eq!(result.is_ok(), good, "{line} {length}");
        }
        let mut reader = HeadReader::gateway([0; 1024]);
        reader
            .feed(b"POST /issue HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        let profile = session("__Host-id").unwrap();
        assert!(admit(&reader, "a.test", 443, profile).is_err());
    }
    #[test]
    fn only_the_selected_cookie_reaches_session_headers() {
        let mut reader = HeadReader::gateway([0; 1024]);
        reader
            .feed(b"GET / HTTP/1.1\r\nHost: a.test\r\nCookie: other=private; __Host-id=ok\r\n\r\n")
            .unwrap();
        let profile = session("__Host-id").unwrap();
        let (request, _) = admit(&reader, "a.test", 443, profile).unwrap();
        let mut buf = [0; 512];
        let header = request.header(0, &mut buf).unwrap();
        assert!(header.contains("HTTP_COOKIE\0__Host-id=ok\0"));
        assert!(!header.contains("private"));
        assert!(admit(&reader, "b.test", 443, profile).is_err());
        assert!(session("id").is_none());
    }
}
