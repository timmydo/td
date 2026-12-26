//! CSP3 source lists for what a scripted page loads without running it:
//! pictures, style sheets and fonts.
use super::Policy;
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_js::Termination;
use td_url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    Image,
    Style,
    Font,
}

/// One policy's effective lists, its fallbacks applied. None is a kind the
/// policy says nothing of.
#[derive(Default)]
pub(super) struct Lists {
    pub image: Option<BudgetString>,
    pub style: Option<BudgetString>,
    pub font: Option<BudgetString>,
}

/// What every enforced policy of one page allows it to load. It outlives
/// the parse, for the requests made once scripts have run.
pub struct Resources {
    page: Url,
    lists: BudgetVec<Lists>,
}

impl Resources {
    /// What `policies`, each enforced, allow the page at `page`: nothing
    /// once one has refused a field.
    pub fn of<'a>(
        b: &Budget,
        page: Url,
        policies: impl Iterator<Item = &'a Policy>,
    ) -> Result<Self, Termination> {
        let mut lists = BudgetVec::new(b)?;
        let copy = |list: &Option<BudgetString>| {
            list.as_ref()
                .map(|list| BudgetString::copy(b, list))
                .transpose()
        };
        for policy in policies {
            // A refused one says nothing that can be relied on.
            if !policy.valid() {
                lists.try_push(Lists {
                    image: Some(BudgetString::new(b)?),
                    style: Some(BudgetString::new(b)?),
                    font: Some(BudgetString::new(b)?),
                })?;
                continue;
            }
            for from in policy.lists() {
                lists.try_push(Lists {
                    image: copy(&from.image)?,
                    style: copy(&from.style)?,
                    font: copy(&from.font)?,
                })?;
            }
        }
        Ok(Self { page, lists })
    }

    /// Whether every policy lets the page ask `url`. Judge each redirect
    /// anew: `redirected` leaves out the paths of the lists, as CSP3 has
    /// it, so that no answer tells a page where another site redirects.
    pub fn admits(&self, kind: Resource, url: &Url, redirected: bool) -> bool {
        self.lists.iter().all(|lists| {
            let list = match kind {
                Resource::Image => &lists.image,
                Resource::Style => &lists.style,
                Resource::Font => &lists.font,
            };
            list.as_ref()
                .is_none_or(|list| matches(list, &self.page, url, redirected))
        })
    }
}

/// CSP3 "Does url match source list in origin with redirect count?". An
/// expression that does not read, a keyword, a nonce and a hash match
/// nothing.
fn matches(list: &str, page: &Url, url: &Url, redirected: bool) -> bool {
    list.split_ascii_whitespace()
        .any(|one| expression(one, page, url, redirected).unwrap_or(false))
}

fn expression(one: &str, page: &Url, url: &Url, redirected: bool) -> Option<bool> {
    if one == "*" {
        return Some(true);
    }
    if one.eq_ignore_ascii_case("'self'") {
        return Some(url.origin() == page.origin());
    }
    let (scheme, rest) = match one.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => match one.strip_suffix(':') {
            Some(scheme) => return Some(scheme_matches(scheme, url)),
            None => (None, one),
        },
    };
    let scheme = match scheme {
        Some(scheme) => scheme_matches(scheme, url),
        // The page's own scheme, or its secure form.
        None => url.https || !page.https,
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at_checked(at)?,
        None => (rest, ""),
    };
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    Some(
        scheme
            && host_matches(host, &url.destination.host)?
            && port_matches(port, url)?
            && (path_matches(path, url)? || redirected),
    )
}

/// `http` stands for `https` too, never the other way.
fn scheme_matches(scheme: &str, url: &Url) -> bool {
    scheme.eq_ignore_ascii_case("https") && url.https || scheme.eq_ignore_ascii_case("http")
}

/// CSP3 "host-part matches". An address is no domain: just 127.0.0.1 has a
/// source, written out ("Source Lists", its note).
fn host_matches(pattern: &str, host: &str) -> Option<bool> {
    let address = host.starts_with('[') || host.parse::<core::net::Ipv4Addr>().is_ok();
    if pattern == "*" {
        return Some(!address);
    }
    let name = pattern.strip_prefix("*.").unwrap_or(pattern);
    if name.split('.').any(str::is_empty)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return None;
    }
    if name.len() == pattern.len() {
        return Some(host.eq_ignore_ascii_case(name) && (!address || host == "127.0.0.1"));
    }
    // `*.` stands for at least one label.
    let Some(at) = host.len().checked_sub(name.len()).filter(|_| !address) else {
        return Some(false);
    };
    Some(host.split_at_checked(at).is_some_and(|(before, tail)| {
        before.len() > 1 && before.ends_with('.') && tail.eq_ignore_ascii_case(name)
    }))
}

fn port_matches(port: Option<&str>, url: &Url) -> Option<bool> {
    let default = if url.https { 443 } else { 80 };
    match port {
        None => Some(url.destination.port == default),
        Some("*") => Some(true),
        Some(port) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(port.parse::<u16>().ok()? == url.destination.port)
        }
    }
}

/// Whether `path` is the grammar's: RFC 3986's `path-absolute`, or none.
fn path_reads(path: &str) -> bool {
    let mut rest = path.as_bytes();
    if rest.is_empty() {
        return true;
    }
    if !rest.starts_with(b"/") || rest.starts_with(b"//") {
        return false;
    }
    while let Some((&first, after)) = rest.split_first() {
        rest = match (first, after) {
            (b'%', [high, low, after @ ..])
                if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() =>
            {
                after
            }
            _ if first.is_ascii_alphanumeric() || b"/-._~!$&'()*+=:@".contains(&first) => after,
            _ => return false,
        };
    }
    true
}

/// CSP3 "path-part matches": a path ending in a slash names all below it,
/// any other just itself.
fn path_matches(path: &str, url: &Url) -> Option<bool> {
    if !path_reads(path) {
        return None;
    }
    if path.is_empty() {
        return Some(true);
    }
    let asked = url.path_and_query();
    let asked = asked.split_once('?').map_or(asked, |(path, _)| path);
    let (prefix, below) = match path.strip_suffix('/') {
        Some(prefix) => (prefix, true),
        None => (path, false),
    };
    let mut asked = asked.split('/');
    for piece in prefix.split('/') {
        if !asked
            .next()
            .is_some_and(|other| decoded(piece).eq(decoded(other)))
        {
            return Some(false);
        }
    }
    Some(asked.next().is_some() == below)
}

/// Percent-decoded bytes. A `%` before no two hexadecimal digits stays.
fn decoded(text: &str) -> impl Iterator<Item = u8> + '_ {
    let mut rest = text.as_bytes();
    core::iter::from_fn(move || {
        let (&first, after) = rest.split_first()?;
        if first == b'%' {
            if let Some((&[high, low], after)) = after.split_first_chunk::<2>() {
                let digit = |b: u8| char::from(b).to_digit(16);
                if let (Some(high), Some(low)) = (digit(high), digit(low)) {
                    rest = after;
                    return u8::try_from(high * 16 + low).ok();
                }
            }
        }
        rest = after;
        Some(first)
    })
}
