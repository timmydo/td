//! Validate before connecting, then emit one request head in caller storage.
use crate::endpoint::HttpsUri;
use core::fmt::{self, Display};
pub const MAX_BODY: usize = 64 * 1024 * 1024;
/// The longest value that a request signs in with.
pub const MAX_AUTHORIZATION: usize = 4096;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Capacity,
    Crypto,
    Protocol,
    Transport,
    Deadline,
    Sink,
    Status(u16),
}

pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub body: &'a [u8],
    pub content_type: &'a str,
    pub accept: &'a str,
    pub authorization: Option<&'a str>,
    pub body_limit: usize,
}

fn header(value: &str, maximum: usize) -> bool {
    !value.is_empty() && value.len() <= maximum && value.bytes().all(|b| (32..127).contains(&b))
}

pub struct Validated<'a> {
    uri: HttpsUri<'a>,
    request: Request<'a>,
}
pub fn validate<'a>(origin: &str, request: Request<'a>) -> Result<Validated<'a>, Error> {
    if !matches!(request.method, "GET" | "HEAD" | "POST")
        || request.body.len() > 1024 * 1024
        || (request.method != "POST" && !request.body.is_empty())
        || request.body_limit > MAX_BODY
        || !header(request.content_type, 128)
        || !header(request.accept, 256)
        || request
            .authorization
            .is_some_and(|value| !header(value, MAX_AUTHORIZATION))
    {
        return Err(Error::Invalid);
    }
    let origin = HttpsUri::parse(origin).map_err(|_| Error::Invalid)?;
    let uri = HttpsUri::parse(request.url).map_err(|_| Error::Invalid)?;
    if !origin.same_origin(uri) {
        return Err(Error::Invalid);
    }
    Ok(Validated { uri, request })
}

impl<'a> Validated<'a> {
    pub fn uri(&self) -> HttpsUri<'a> {
        self.uri
    }
    pub fn request(&self) -> &Request<'a> {
        &self.request
    }
    pub fn write_head<'b>(
        &self,
        keep_alive: bool,
        storage: &'b mut [u8],
    ) -> Result<&'b str, Error> {
        td_alloc::format_into(storage, format_args!("{}", Head(self, keep_alive)))
            .map_err(|_| Error::Capacity)
    }
}

struct Head<'a, 'b>(&'a Validated<'b>, bool);
impl Display for Head<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let uri = self.0.uri;
        let request = &self.0.request;
        let slash = if uri.target().starts_with('/') {
            ""
        } else {
            "/"
        };
        write!(
            f,
            "{} {slash}{} HTTP/1.1\r\nHost: {}",
            request.method,
            uri.target(),
            uri.host()
        )?;
        if uri.port() != 443 {
            write!(f, ":{}", uri.port())?;
        }
        let connection = if self.1 { "keep-alive" } else { "close" };
        write!(f,"\r\nUser-Agent: td-http\r\nAccept: {}\r\nAccept-Encoding: identity\r\nConnection: {connection}\r\n",request.accept)?;
        if let Some(auth) = request.authorization {
            write!(f, "Authorization: {auth}\r\n")?;
        }
        if request.method == "POST" {
            write!(
                f,
                "Content-Type: {}\r\nContent-Length: {}\r\n",
                request.content_type,
                request.body.len()
            )?;
        }
        f.write_str("\r\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used)]
    fn validated_post_preserves_spelling_and_fits_exact_storage() {
        let req = || Request {
            method: "POST",
            url: "https://A:444?q=%2F",
            body: b"abc",
            content_type: "text/plain",
            accept: "*/*",
            authorization: Some("example"),
            body_limit: 10,
        };
        let checked = validate("https://a:444", req()).unwrap();
        let expected="POST /?q=%2F HTTP/1.1\r\nHost: A:444\r\nUser-Agent: td-http\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\nAuthorization: example\r\nContent-Type: text/plain\r\nContent-Length: 3\r\n\r\n";
        assert_eq!(
            checked.write_head(true, &mut vec![0; expected.len()]),
            Ok(expected)
        );
        assert_eq!(
            checked.write_head(true, &mut vec![0; expected.len() - 1]),
            Err(Error::Capacity)
        );
        assert!(validate("https://a", req()).is_err());
        assert!(validate(
            "https://a:444",
            Request {
                accept: "x\ny",
                ..req()
            }
        )
        .is_err());
    }
}
