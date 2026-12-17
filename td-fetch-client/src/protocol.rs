//! Scope and syntax for the client half of the local fetch protocol.
use core::time::Duration;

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

#[cfg(test)]
mod tests {
    use super::*;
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
