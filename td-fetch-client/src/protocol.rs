//! Scope and syntax for the client half of the local fetch protocol.
use core::{fmt, time::Duration};
pub const PROTOCOL: &str = "td-fetch 1";
/// The longest `deadline` the service takes, its own whole-exchange
/// budget with the origin, in milliseconds.
pub const MAX_DEADLINE_MS: u128 = 300_000;

pub const MAX_TLS_CA: usize = 64 * 1024;

pub struct Scope<'a> {
    pub unix_socket: Option<&'a str>,
    pub tls_ca: Option<&'a [u8]>,
    pub redirects: Option<u32>,
    pub public: bool,
    pub stream: bool,
    pub deadline: Option<Duration>,
}
pub fn script_https(url: &str) -> bool {
    url.get(.."https://".len())
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
}

impl Scope<'_> {
    pub fn validate(&self, method: &str, url: &str, body: &[u8]) -> Result<(), &'static str> {
        let Self {
            unix_socket,
            tls_ca,
            redirects,
            public,
            stream,
            deadline,
        } = *self;
        let valid = match method {
            "GET" => body.is_empty(),
            "POST" => true,
            "TRANSCRIBE" => stream,
            "HEAD" | "PUT" | "DELETE" | "PATCH" | "OPTIONS" => {
                public
                    && !stream
                    && deadline.is_some_and(|t| !t.is_zero())
                    && redirects == Some(0)
                    && script_https(url)
                    && (method != "HEAD" || body.is_empty())
            }
            _ => false,
        };
        if !valid {
            return Err("invalid method or request scope");
        }

        if let Some(path) = unix_socket {
            if !path.starts_with('/')
                || path.len() > 107
                || path.bytes().any(|b| b.is_ascii_control())
                || !url.starts_with("http://localhost/")
                || tls_ca.is_some()
                || stream
                || public
                || redirects != Some(0)
            {
                return Err("invalid private Unix request");
            }
        }
        if tls_ca.is_some_and(|ca| ca.is_empty() || ca.len() > MAX_TLS_CA) {
            return Err("TLS CA bundle must contain 1..65536 bytes");
        }

        Ok(())
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Invalid<'a> {
    Url,
    Name(&'a str),
    Value(&'a str),
}
pub fn check_head<'a>(url: &str, headers: &[(&'a str, &str)]) -> Result<(), Invalid<'a>> {
    if url.bytes().any(|b| b.is_ascii_control()) {
        return Err(Invalid::Url);
    }
    for &(name, value) in headers {
        if name
            .bytes()
            .any(|b| b.is_ascii_control() || b == b':' || b == b' ')
        {
            return Err(Invalid::Name(name));
        }
        if value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return Err(Invalid::Value(name));
        }
    }
    Ok(())
}

/// Emit a checked head to a caller sink. Call validate and check_head
/// before connecting. The transmitted deadline may shrink while connecting.
pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub limit: u64,
    pub body_len: usize,
}

impl Scope<'_> {
    pub fn write_head(&self, request: Request<'_>, out: &mut impl fmt::Write) -> fmt::Result {
        let Request {
            method,
            url,
            headers,
            limit,
            body_len,
        } = request;
        writeln!(out, "{PROTOCOL}\nmethod {method}\nurl {url}")?;
        if let Some(path) = self.unix_socket {
            writeln!(out, "unix-socket {path}")?;
        }
        for (name, value) in headers {
            writeln!(out, "header {name}: {value}")?;
        }
        writeln!(out, "limit {limit}")?;
        if let Some(redirects) = self.redirects {
            writeln!(out, "redirects {redirects}")?;
        }
        if self.stream {
            out.write_str("stream\n")?;
        }
        if self.public {
            out.write_str("public\n")?;
        }
        if let Some(deadline) = self.deadline {
            writeln!(
                out,
                "deadline {}",
                deadline.as_millis().clamp(1, MAX_DEADLINE_MS)
            )?;
        }
        if let Some(ca) = self.tls_ca {
            writeln!(out, "tls-ca {}", ca.len())?;
        }
        writeln!(out, "body {body_len}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alternate_connection_and_deadline_fields_keep_wire_order() {
        let mut s = Scope {
            unix_socket: Some("/a"),
            tls_ca: None,
            redirects: Some(0),
            public: false,
            stream: false,
            deadline: Some(Duration::from_nanos(1)),
        };
        let req = || Request {
            method: "GET",
            url: "http://localhost/",
            headers: &[("accept", "text/plain")],
            limit: 8,
            body_len: 0,
        };
        let mut text = String::new();
        assert!(s.write_head(req(), &mut text).is_ok());
        assert_eq!(text,"td-fetch 1\nmethod GET\nurl http://localhost/\nunix-socket /a\nheader accept: text/plain\nlimit 8\nredirects 0\ndeadline 1\nbody 0\n\n");
        s.unix_socket = None;
        s.deadline = Some(Duration::MAX);
        s.tls_ca = Some(b"abc");
        text.clear();
        assert!(s
            .write_head(
                Request {
                    url: "https://a/",
                    ..req()
                },
                &mut text
            )
            .is_ok());
        assert!(text.ends_with("deadline 300000\ntls-ca 3\nbody 0\n\n"));
    }
    #[test]
    fn script_and_private_scopes_are_disjoint() {
        let mut s = Scope {
            unix_socket: None,
            tls_ca: None,
            redirects: Some(0),
            public: true,
            stream: false,
            deadline: Some(Duration::from_secs(1)),
        };
        assert!(s.validate("PATCH", "HTTPS://a/", b"x").is_ok());
        assert!(s.validate("HEAD", "https://a/", b"x").is_err());
        s.unix_socket = Some("/sock");
        assert!(s.validate("GET", "http://localhost/", b"").is_err());
        s.public = false;
        assert!(s.validate("GET", "http://localhost/", b"").is_ok());
        s.tls_ca = Some(b"ca");
        assert!(s.validate("GET", "http://localhost/", b"").is_err());
    }
    #[test]
    fn header_failures_only_borrow_names() {
        assert_eq!(check_head("a", &[("x:y", "")]), Err(Invalid::Name("x:y")));
        assert_eq!(check_head("a", &[("x", "\r")]), Err(Invalid::Value("x")));
        assert_eq!(check_head("a", &[("x", "\t")]), Ok(()));
    }
}
