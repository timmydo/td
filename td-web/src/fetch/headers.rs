//! The page supplies a list, never a wire head. Form the head again at
//! each redirect, including the names that require permission there.
use super::{grant_list, Failure, Reply, USER_AGENT};
use td_alloc::{Budget, BudgetString};
use td_fetch_client::{MAX_HEADERS, MAX_LINE};

type Pair<'a> = (&'a str, &'a str);

pub(super) fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn forbidden(name: &str, value: &str) -> bool {
    match name {
        "x-http-method" | "x-http-method-override" | "x-method-override" => value
            .split(',')
            .map(|v| v.trim_matches([' ', '\t']))
            .any(|v| {
                ["CONNECT", "TRACE", "TRACK"]
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(v))
            }),
        "accept-charset"
        | "accept-encoding"
        | "access-control-request-headers"
        | "access-control-request-method"
        | "connection"
        | "content-length"
        | "cookie"
        | "cookie2"
        | "date"
        | "dnt"
        | "expect"
        | "host"
        | "keep-alive"
        | "origin"
        | "referer"
        | "set-cookie"
        | "set-cookie2"
        | "te"
        | "trailer"
        | "transfer-encoding"
        | "upgrade"
        | "user-agent"
        | "via" => true,
        _ => name.starts_with("proxy-") || name.starts_with("sec-"),
    }
}

fn valid(value: &str) -> bool {
    value
        .chars()
        .all(|c| matches!(c,'\t'|' '..='~'|'\u{80}'..='\u{ff}'))
}

#[derive(Clone, Copy)]
pub(super) struct Fields<'a> {
    lines: &'a BudgetString,
    strip_auth: bool,
    strip_body: bool,
}

impl<'a> Fields<'a> {
    pub fn new(lines: &'a BudgetString) -> Option<Self> {
        let mut last = "";
        if !lines.is_empty() && !lines.as_str().ends_with('\n') {
            return None;
        }
        for (i, line) in lines.as_str().split_terminator('\n').enumerate() {
            let (k, v) = line.split_once(':')?;
            if i >= MAX_HEADERS
                || k.len() + v.len() > MAX_LINE - "header : \n".len()
                || k <= last
                || !k
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                || !valid(v)
                || v.trim_matches([' ', '\t']) != v
                || forbidden(k, v)
            {
                return None;
            }
            last = k;
        }
        Some(Self {
            lines,
            strip_auth: false,
            strip_body: false,
        })
    }

    pub fn redirect(&mut self, changed_origin: bool, dropped_body: bool) {
        self.strip_auth |= changed_origin;
        self.strip_body |= dropped_body;
    }

    pub fn prepare(self, media: &'a str) -> Result<Head<'a>, Failure> {
        let mut head = Head::default();
        let mut supplied = false;
        for line in self.lines.as_str().split_terminator('\n') {
            let (key, value) = line.split_once(':').ok_or(Failure::Fetch)?;
            if (self.strip_auth && key == "authorization")
                || (self.strip_body
                    && matches!(
                        key,
                        "content-encoding"
                            | "content-language"
                            | "content-location"
                            | "content-type"
                    ))
            {
                continue;
            }
            supplied |= key == "content-type";
            head.try_push(key, value)?;
        }
        if !self.strip_body && !supplied && !media.is_empty() {
            head.try_push("content-type", media)?;
            head.pairs
                .get_mut(..head.used)
                .ok_or(Failure::Fetch)?
                .sort_unstable();
        }
        Ok(head)
    }

    pub fn requested(&self, fields: &[Pair<'_>]) -> Result<BudgetString, Failure> {
        let mut out = BudgetString::new(self.lines.budget()).map_err(|_| Failure::Fetch)?;
        for &(key, value) in fields {
            if simple(key, value) {
                continue;
            }
            if !out.is_empty() {
                out.try_push(',').map_err(|_| Failure::Fetch)?;
            }
            out.try_push_str(key).map_err(|_| Failure::Fetch)?;
            if out.len() > MAX_LINE - "header access-control-request-headers: \n".len() {
                return Err(Failure::Fetch);
            }
        }
        Ok(out)
    }
}

pub(super) struct Head<'a> {
    pairs: [Pair<'a>; MAX_HEADERS],
    used: usize,
}

impl Default for Head<'_> {
    fn default() -> Self {
        Self {
            pairs: [("", ""); MAX_HEADERS],
            used: 0,
        }
    }
}

impl<'a> Head<'a> {
    fn try_push(&mut self, key: &'a str, value: &'a str) -> Result<(), Failure> {
        *self.pairs.get_mut(self.used).ok_or(Failure::Fetch)? = (key, value);
        self.used += 1;
        Ok(())
    }

    pub fn get(&self) -> Result<&[Pair<'a>], Failure> {
        self.pairs.get(..self.used).ok_or(Failure::Fetch)
    }

    pub fn request(
        accept: &'a str,
        origin: &'a str,
        cookie: &'a str,
        fields: &[Pair<'a>],
    ) -> Result<Self, Failure> {
        let mut out = Self::default();
        if !fields.iter().any(|(k, _)| *k == "accept") {
            out.try_push("accept", accept)?;
        }
        out.try_push("user-agent", USER_AGENT)?;
        if !origin.is_empty() {
            out.try_push("origin", origin)?;
        }
        for &(k, v) in fields {
            out.try_push(k, v)?;
        }
        if !cookie.is_empty() {
            out.try_push("cookie", cookie)?;
        }
        Ok(out)
    }
}

fn simple(key: &str, value: &str) -> bool {
    if value.len() > 128 {
        return false;
    }
    match key {
        "accept" => !value.bytes().any(|b| b"\"():<>?@[\\]{}".contains(&b)),
        "accept-language" | "content-language" => value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" *,-.;=".contains(&b)),
        "content-type" => {
            [
                "text/plain",
                "text/plain;charset=UTF-8",
                "application/x-www-form-urlencoded",
                "application/x-www-form-urlencoded;charset=UTF-8",
            ]
            .iter()
            .any(|s| value.eq_ignore_ascii_case(s))
                || value
                    .strip_prefix("multipart/form-data; boundary=td-form-data-")
                    .is_some_and(|token| {
                        token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit())
                    })
        }
        "range" => value
            .strip_prefix("bytes=")
            .and_then(|v| v.split_once('-'))
            .is_some_and(|(start, end)| {
                let Ok(start) = start.parse::<u64>() else {
                    return false;
                };
                !value.contains('+')
                    && (end.is_empty() || end.parse::<u64>().is_ok_and(|last| last >= start))
            }),
        _ => false,
    }
}

pub(super) fn allowed(reply: &Reply, names: &str) -> bool {
    let grant = "access-control-allow-headers";
    if names.is_empty() {
        return grant_list(reply, grant, false, |_| false);
    }
    names.split(',').all(|k| {
        grant_list(reply, grant, true, |s| {
            s.eq_ignore_ascii_case(k) || (s == "*" && k != "authorization")
        })
    })
}

pub(crate) fn response(reply: &Reply, cross: bool, budget: &Budget) -> Option<BudgetString> {
    if reply.headers.len() > td_fetch_client::MAX_BROWSER_HEADERS {
        return None;
    }
    let mut out = BudgetString::new(budget).ok()?;
    for (key, value) in &reply.headers {
        if !token(key)
            || key.eq_ignore_ascii_case("set-cookie")
            || key.eq_ignore_ascii_case("set-cookie2")
        {
            continue;
        }
        if cross
            && ![
                "cache-control",
                "content-language",
                "content-length",
                "content-type",
                "expires",
                "last-modified",
                "pragma",
            ]
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
            && !grant_list(reply, "access-control-expose-headers", true, |s| {
                s == "*" || s.eq_ignore_ascii_case(key)
            })
        {
            continue;
        }
        if !valid(value) {
            continue;
        }
        out.try_push_str(key).ok()?;
        out.try_push(':').ok()?;
        out.try_push_str(value).ok()?;
        out.try_push('\n').ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn wire_lists_must_be_normalized_even_when_the_binding_drops_forbidden_fields() {
        let budget = Budget::new(1 << 20).unwrap();
        for lines in [
            "k:no end",
            "a:x\rb:y\n",
            "a:x\na:y\n",
            "z:x\na:y\n",
            "a: x\n",
            "a:\0\n",
            "x:bad\n\n",
            "x:bad\ninjected\n",
            "X-TEST:ok\n",
            "cookie:a=b\n",
            "proxy-test:1\n",
            "sec-test:1\n",
            "origin:none\n",
            "user-agent:faked\n",
            "host:h\n",
            "content-length:3\n",
            "x-http-method:head, tRaCe\n",
        ] {
            let wire = BudgetString::copy(&budget, lines).unwrap();
            assert!(Fields::new(&wire).is_none(), "{lines:?}");
        }
        let value = "x".repeat(MAX_LINE - "header x: \n".len());
        let at = BudgetString::copy(&budget, &format!("x:{value}\n")).unwrap();
        let over = BudgetString::copy(&budget, &format!("x:{value}x\n")).unwrap();
        assert!(Fields::new(&at).is_some());
        assert!(Fields::new(&over).is_none());
        let fields = [("x", "y"); MAX_HEADERS - 2];
        let head = Head::request("*/*", "", "", &fields).ok().unwrap();
        assert_eq!(head.get().ok().unwrap().len(), MAX_HEADERS);
        assert!(Head::request("*/*", "https://example.org", "", &fields).is_err());
    }

    #[test]
    fn only_simple_values_skip_permission() {
        assert!(simple("accept", &"a".repeat(128)));
        assert!(!simple("accept", &"a".repeat(129)));
        assert!(!simple("accept", "a:b"));
        assert!(simple("accept-language", "fr-CA, en;q=0.7"));
        assert!(!simple("content-language", "fr/ca"));
        assert!(simple("content-type", "Text/Plain"));
        assert!(!simple("content-type", "application/json"));
        let label = "multipart/form-data; boundary=td-form-data-0123456789abcdef0123456789abcdef";
        assert!(simple("content-type", label));
        for bad in [
            format!("{label}1"),
            label.trim_end_matches('f').to_string(),
            label.replace("td-form", "td-file"),
            label.replace("9a", "9z"),
            format!("{label}; charset=UTF-8"),
        ] {
            assert!(!simple("content-type", &bad), "{bad}");
        }
        assert!(simple("range", "bytes=24-"));
        assert!(!simple("range", "bytes=1-0"));
        assert!(!simple("range", "bytes=-4"));
        assert!(!simple("range", "bytes=1-3,5-7"));
        assert!(!simple("range", "bytes=+1-3"));
    }

    #[test]
    fn browser_response_preserves_long_exposed_fields_and_hides_cookies() {
        let budget = Budget::new(2 << 20).unwrap();
        let mut reply = Reply::default();
        let wide = "x".repeat(20_124);
        for name in [
            "content-security-policy",
            "location",
            "x-private",
            "set-cookie",
            "set-cookie2",
        ] {
            reply.headers.push((name.into(), wide.clone()));
        }
        reply.headers.push((
            "access-control-expose-headers".into(),
            "content-security-policy, location, set-cookie, set-cookie2".into(),
        ));
        let visible = format!("content-security-policy:{wide}\nlocation:{wide}\n");
        let cross = response(&reply, true, &budget).unwrap();
        assert_eq!(cross.as_str(), visible);
        let local = response(&reply, false, &budget).unwrap();
        assert!(local.starts_with(&visible));
        assert!(local.contains("x-private:"));
        assert!(!local.contains("set-cookie:"));
        assert!(!local.contains("set-cookie2:"));
    }

    #[test]
    fn malformed_duplicate_exposures_cannot_open_a_cross_origin_reply() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut reply = Reply::default();
        for (name, value) in [
            ("access-control-expose-headers", "*"),
            ("Access-Control-Expose-Headers", "ok, bad name"),
            ("Set-Cookie", "a=b"),
            ("Set-Cookie2", "private"),
            ("X-Test", "secret"),
            ("Pragma", "no-cache"),
        ] {
            reply.headers.push((name.into(), value.into()));
        }
        let filtered = response(&reply, true, &budget).unwrap();
        assert_eq!(filtered.as_str(), "Pragma:no-cache\n");
        let local = response(&reply, false, &budget).unwrap();
        assert!(local.contains("X-Test:secret\n"));
        assert!(!local.contains("Cookie"));
    }
}
