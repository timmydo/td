//! CSP3 URL matching for scripts, pictures, style sheets, fonts,
//! the document base and form submissions.
use super::Policy;
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_js::Termination;
use td_url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    Image,
    Style,
    Font,
    /// The URL a `base` element names.
    Base,
    /// Where a form is sent.
    Form,
}

/// One policy's effective lists, its fallbacks applied. None is a kind the
/// policy says nothing of.
#[derive(Default)]
pub(super) struct Lists {
    pub image: Option<BudgetString>,
    pub style: Option<BudgetString>,
    pub font: Option<BudgetString>,
    pub base: Option<BudgetString>,
    pub form: Option<BudgetString>,
}

impl Lists {
    fn of(&self, kind: Resource) -> Option<&str> {
        match kind {
            Resource::Image => self.image.as_deref(),
            Resource::Style => self.style.as_deref(),
            Resource::Font => self.font.as_deref(),
            Resource::Base => self.base.as_deref(),
            Resource::Form => self.form.as_deref(),
        }
    }
}

/// What every enforced policy of one page allows it to ask for. It
/// outlives the parse, for the requests made once scripts have run.
pub struct Resources {
    page: td_alloc::Resident<Url>,
    lists: BudgetVec<Lists>,
    upgrades: bool,
}

impl Resources {
    /// What `policies`, each enforced, allow the page at `page`: nothing
    /// once one has refused a field.
    pub fn of<'a>(
        b: &Budget,
        page: &Url,
        policies: impl Iterator<Item = &'a Policy>,
    ) -> Result<Self, Termination> {
        let mut lists = BudgetVec::new(b)?;
        let mut upgrades = false;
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
                    base: Some(BudgetString::new(b)?),
                    form: Some(BudgetString::new(b)?),
                })?;
                continue;
            }
            upgrades |= policy.upgrades();
            for from in policy.lists() {
                lists.try_push(Lists {
                    image: copy(&from.image)?,
                    style: copy(&from.style)?,
                    font: copy(&from.font)?,
                    base: copy(&from.base)?,
                    form: copy(&from.form)?,
                })?;
            }
        }
        Ok(Self {
            page: copy_url(b, page)?,
            lists,
            upgrades,
        })
    }

    /// What a form's navigation keeps of these once the page is gone, in
    /// `b`: the lists of where it may go, and whether it is upgraded.
    /// None where neither says anything.
    pub fn forms(&self, b: &Budget) -> Result<Option<Self>, Termination> {
        if !self.upgrades && !self.judges(Resource::Form) {
            return Ok(None);
        }
        let mut lists = BudgetVec::new(b)?;
        for list in self.lists.iter().filter_map(|lists| lists.form.as_ref()) {
            lists.try_push(Lists {
                form: Some(BudgetString::copy(b, list)?),
                ..Lists::default()
            })?;
        }
        Ok(Some(Self {
            page: copy_url(b, &self.page)?,
            lists,
            upgrades: self.upgrades,
        }))
    }

    /// Whether a policy has a list for `kind`.
    pub fn judges(&self, kind: Resource) -> bool {
        self.lists.iter().any(|lists| lists.of(kind).is_some())
    }

    /// Whether every policy lets the page ask `url`. Judge each redirect
    /// anew: `redirected` leaves out the paths of the lists, as CSP3 has
    /// it, so that no answer tells a page where another site redirects.
    /// An address `upgraded` changes is judged as changed.
    pub fn admits(&self, kind: Resource, url: &Url, redirected: bool) -> bool {
        self.lists.iter().all(|lists| {
            lists
                .of(kind)
                .is_none_or(|list| matches(list, &self.page, url, redirected))
        })
    }

    /// The base that the `href` of a `base` element gives `page`, the
    /// page's address now; none where it does not count.
    pub fn base(&self, page: &Url, href: &str) -> Result<Option<Url>, Termination> {
        Ok(
            crate::address::optional(crate::address::base(self.lists.budget(), page, href))?
                .filter(|url| self.admits(Resource::Base, url, false)),
        )
    }

    /// Whether the page's own requests and forms go to `https` instead of
    /// `http`, redirects too.
    pub fn upgrades(&self) -> bool {
        self.upgrades
    }

    /// `url` as the page's requests and forms ask it.
    pub fn upgraded(&self, url: Url) -> Url {
        if self.upgrades {
            url.upgraded()
        } else {
            url
        }
    }

    /// `url` as a link the page followed asks it: only its own host is
    /// known to answer there.
    pub fn followed(&self, url: Url) -> Url {
        if url.same_host(&self.page) && url.other_port() == self.page.other_port() {
            self.upgraded(url)
        } else {
            url
        }
    }
}

pub(super) fn copy_url(b: &Budget, url: &Url) -> Result<td_alloc::Resident<Url>, Termination> {
    let charge =
        b.charge(url.origin().len() + url.path_and_query().len() + url.destination.host.len())?;
    let url = url
        .copy_with(|len| td_alloc::string_with_capacity_in(b, len).ok())
        .ok_or(Termination::OutOfMemory)?;
    let bytes = url.retained_bytes();
    Ok(td_alloc::Resident::new(url, charge, bytes)?)
}

/// CSP3 "Does url match source list in origin with redirect count?". An
/// expression that does not read, a keyword, a nonce and a hash match
/// nothing.
pub(super) fn matches(list: &str, page: &Url, url: &Url, redirected: bool) -> bool {
    list.split_ascii_whitespace()
        .any(|one| expression(one, page, url, redirected).unwrap_or(false))
}

fn expression(one: &str, page: &Url, url: &Url, redirected: bool) -> Option<bool> {
    if one == "*" {
        return Some(true);
    }
    if one.eq_ignore_ascii_case("'self'") {
        // A page over `http` is itself over `https` too.
        return Some(
            url.origin() == page.origin()
                || !page.https
                    && url.https
                    && url.same_host(page)
                    && url.other_port() == page.other_port(),
        );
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
    match port {
        None => Some(url.other_port().is_none()),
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
