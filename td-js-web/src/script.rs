//! Classify parser-inserted scripts and check response media types.
//! The caller supplies policy fields and owns all network authority.
use td_h1::{is_forbidden_control, is_token, trim_ows};
use td_html::document::{Document, Element, Namespace, NodeId};
mod policy;
mod sources;
pub use policy::{InlineHash, Policy, ScriptAccess, ScriptNeeds, ScriptRules};
pub use sources::{Resource, Resources};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Classic,
    Module,
}

/// The requested CORS setting. A host must still cap cross-origin
/// credentials even for UseCredentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    NoCors,
    Anonymous,
    UseCredentials,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Script<'a> {
    pub kind: Kind,
    /// An unresolved, untrusted reference. None means inline.
    pub src: Option<&'a str>,
    pub mode: Mode,
    pub asynchronous: bool,
}

/// Why a script element of the page's markup is never offered to the
/// host. Told once for each, as the markup is prepared
/// (`PageHost::left_out`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftOut {
    /// A policy of the page holds a rule this crate does not know, so none
    /// of its scripts runs. Told once for the page.
    Rules,
    /// Another origin's, not admitted by a digest.
    Site,
    /// The page's own policy does not allow it.
    Policy,
    /// External, where the page or its source is not over `https`.
    Insecure,
    /// It asks for a charset, or a check of its digest, that is not
    /// supported.
    Form,
}

impl LeftOut {
    /// What is told of a source at `url` that is not of the origin of
    /// `page`, whichever rule also refuses it: the page's own host over
    /// another scheme is no other site.
    pub fn away(url: &td_url::Url, page: &td_url::Url) -> Option<Self> {
        (url.origin() != page.origin()).then(|| {
            if url.same_host(page) && url.https != page.https {
                Self::Insecure
            } else {
                Self::Site
            }
        })
    }
}

/// Why a script element offered to the host did not get its source, or a
/// module it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loss {
    Left(LeftOut),
    /// The host blocks the request, and counts it itself.
    Blocked,
    /// It did not come, or not as a script.
    Failed,
    Late,
    Memory,
    /// Past the requests a page may make.
    Many,
}

/// What a host learns to count the script elements that do not run: all
/// it is not told the running of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// How many the markup has. An empty one is none.
    Found(usize),
    /// An external script created by the page reached a connected tree.
    Added,
    /// One ran, to its end or until it threw.
    Ran,
    /// How many are still to have their turn; before this, all.
    Waiting(usize),
}

/// The script elements of a parsed page, empty ones and those of a
/// `noscript` aside.
pub fn elements(doc: &Document) -> usize {
    crate::dom::descendants(doc, doc.root())
        .filter(|(id, node)| {
            let script = node.element().and_then(classify);
            script.is_some_and(|script| !vacant(doc, *id, &script)) && !fallback(doc, *id)
        })
        .count()
}

/// Only a parse without scripting has elements in a `noscript`. In the
/// head it moves a script out of one, and that is the page's own then.
fn fallback(doc: &Document, id: NodeId) -> bool {
    let parent = |id: NodeId| doc.node(id).and_then(|node| node.parent());
    core::iter::successors(parent(id), |id| parent(*id))
        .filter_map(|id| doc.node(id)?.element())
        .any(|e| e.namespace == Namespace::Html && e.name.as_str() == "noscript")
}

/// Whether it has neither a source nor a text: nothing is lost with it.
pub(crate) fn vacant(doc: &Document, id: NodeId, script: &Script<'_>) -> bool {
    let mut texts = doc.children(id).filter_map(|(_, child)| child.text());
    script.src.is_none() && texts.all(str::is_empty)
}

/// A resolved script URL and its charge through policy checks and handoff.
/// Invalid references have no destination. Storage refusal is a separate loss.
pub fn resolve(
    budget: &td_alloc::Budget,
    base: &td_url::Url,
    reference: &str,
    upgrade: bool,
) -> Result<Option<(td_url::Url, td_alloc::Charge)>, td_alloc::BudgetError> {
    let url = match crate::address::resolve(budget, base, reference) {
        Ok(td_url::Reference::Fetch { url, .. }) => url,
        Err(td_url::AddressError::Storage) => return Err(td_alloc::BudgetError::Limit),
        _ => return Ok(None),
    };
    let url = if upgrade { url.upgraded() } else { url };
    if url.origin().len() + url.path_and_query().len() > crate::address::MAX_URL {
        return Ok(None);
    }
    let charge = budget.charge(url.retained_bytes())?;
    Ok(Some((url, charge)))
}

const TYPES: &[&str] = &[
    "application/ecmascript",
    "application/javascript",
    "application/x-ecmascript",
    "application/x-javascript",
    "text/ecmascript",
    "text/javascript",
    "text/javascript1.0",
    "text/javascript1.1",
    "text/javascript1.2",
    "text/javascript1.3",
    "text/javascript1.4",
    "text/javascript1.5",
    "text/jscript",
    "text/livescript",
    "text/x-ecmascript",
    "text/x-javascript",
];

fn javascript(essence: &[u8]) -> bool {
    TYPES
        .iter()
        .any(|name| essence.eq_ignore_ascii_case(name.as_bytes()))
}

pub(super) fn trim(s: &str) -> &str {
    s.trim_matches([' ', '\r', '\n', '\t', '\x0c'])
}

/// Classify a single element in the connected parse tree. The caller
/// excludes detached template contents and scripts already started.
pub fn classify(element: &Element) -> Option<Script<'_>> {
    if element.namespace != Namespace::Html || element.name.as_str() != "script" {
        return None;
    }
    let kind = match element.attribute("type") {
        Some(value) if value.eq_ignore_ascii_case("module") => Kind::Module,
        Some(value) if value.is_empty() || javascript(trim(value).as_bytes()) => Kind::Classic,
        Some(_) => return None,
        None => {
            let language = element.attribute("language").unwrap_or("");
            if !language.is_empty()
                && !TYPES
                    .iter()
                    .filter_map(|s| s.strip_prefix("text/"))
                    .any(|name| language.eq_ignore_ascii_case(name))
            {
                return None;
            }
            Kind::Classic
        }
    };
    if kind == Kind::Classic {
        if let (Some(target), Some(event)) = (element.attribute("for"), element.attribute("event"))
        {
            let event = trim(event);
            if !trim(target).eq_ignore_ascii_case("window")
                || !(event.eq_ignore_ascii_case("onload") || event.eq_ignore_ascii_case("onload()"))
            {
                return None;
            }
        }
    }
    let src = element
        .attribute("src")
        .map(|s| s.trim_matches(|c: char| c <= ' '));
    if src == Some("") || kind == Kind::Classic && element.attribute("nomodule").is_some() {
        return None;
    }
    let mode = match element.attribute("crossorigin") {
        None if kind == Kind::Classic => Mode::NoCors,
        Some(value) if value.eq_ignore_ascii_case("use-credentials") => Mode::UseCredentials,
        _ => Mode::Anonymous,
    };
    Some(Script {
        kind,
        src,
        mode,
        asynchronous: (src.is_some() || kind == Kind::Module)
            && element.attribute("async").is_some(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Incomplete,
    AmbiguousHeaders,
    DisallowedType,
}

/// Check the final status and all field lines, preserving duplicates.
/// The host separately checks completeness, size, decoding, integrity,
/// CSP, CORS and every hop's request policy.
pub fn check_response<'a>(
    kind: Kind,
    status: u16,
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), Refusal> {
    check(kind == Kind::Module, status, headers)
}

/// Require a JavaScript MIME type even for a classic without nosniff.
pub fn check_strict_response<'a>(
    status: u16,
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), Refusal> {
    check(true, status, headers)
}

fn check<'a>(
    mut strict: bool,
    status: u16,
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), Refusal> {
    if status != 200 {
        return Err(Refusal::Incomplete);
    }
    let mut essence = None;
    for (name, value) in headers {
        if !is_token(name.as_bytes()) || value.bytes().any(is_forbidden_control) {
            return Err(Refusal::AmbiguousHeaders);
        }
        if name.eq_ignore_ascii_case("content-range") {
            return Err(Refusal::Incomplete);
        }
        if name.eq_ignore_ascii_case("x-content-type-options") {
            // Unknown or conflicting options cannot relax nosniff.
            strict = true;
        }
        if name.eq_ignore_ascii_case("content-type") {
            if essence.is_some() || value.contains(',') {
                return Err(Refusal::AmbiguousHeaders);
            }
            essence = Some(trim_ows(
                value.split_once(';').map_or(value, |(v, _)| v).as_bytes(),
            ));
        }
    }
    if let Some(mime) = essence {
        let mut parts = mime.splitn(2, |&b| b == b'/');
        let major = parts.next().unwrap_or_default();
        let minor = parts.next().unwrap_or_default();
        if !is_token(major) || !is_token(minor) || mime.contains(&b'*') {
            return Err(Refusal::AmbiguousHeaders);
        }
        if major.eq_ignore_ascii_case(b"image")
            || major.eq_ignore_ascii_case(b"audio")
            || major.eq_ignore_ascii_case(b"video")
            || mime.eq_ignore_ascii_case(b"text/csv")
        {
            return Err(Refusal::DisallowedType);
        }
    }
    if strict && !essence.is_some_and(javascript) {
        return Err(Refusal::DisallowedType);
    }
    Ok(())
}

/// Lazily computed over one response, shared by elements that name the
/// same module. Rechecking each element must not rehash a large body.
#[derive(Default)]
pub struct Digests {
    pub sha256: Option<[u8; 32]>,
    pub sha384: Option<[u8; 48]>,
    pub sha512: Option<[u8; 64]>,
}

/// Browser policy boundary for a prepared page. All references are
/// untrusted. The host checks origin, every redirect and response, and
/// enforces its own transfer, time and request limits.
pub trait ModuleSource {
    /// Require the site's per-hop checks on the next resolution and
    /// fetch. A host without support must refuse the trial.
    fn begin_script(&mut self, _access: ScriptAccess) -> Result<(), Loss> {
        Err(Loss::Left(LeftOut::Policy))
    }
    /// What that module fetch required, redirects included.
    /// Without this record a trial module cannot enter the map.
    fn needs(&self) -> Option<ScriptNeeds> {
        None
    }

    /// Write a canonical request URL. None uses the document base.
    /// Only a script element's src sets entry. A refusal for its origin
    /// writes that origin instead.
    fn resolve(
        &mut self,
        referrer: Option<&str>,
        reference: &str,
        entry: bool,
        url: &mut td_alloc::BudgetString,
    ) -> Result<(), Loss>;
    /// Refuse unreadable integrity metadata before any request.
    fn readable(&self, _integrity: &str) -> bool {
        false
    }
    /// Compare the original bytes, including a leading UTF-8 BOM.
    fn verifies(&self, _integrity: &str, _body: &[u8], _cache: &mut Digests) -> bool {
        false
    }
    /// Supply an admitted final URL and UTF-8 source, retaining any BOM.
    /// A refusal for a redirect's origin writes that origin as the URL.
    fn fetch(
        &mut self,
        url: &str,
        final_url: &mut td_alloc::BudgetString,
        body: &mut td_alloc::BudgetString,
    ) -> Result<(), Loss>;
    /// Supply a classic under document encoding rules, retaining any BOM. Denied
    /// unless the caller explicitly supports async classic scripts.
    fn fetch_classic(
        &mut self,
        _url: &str,
        _final_url: &mut td_alloc::BudgetString,
        _body: &mut td_alloc::BudgetString,
    ) -> Result<(), Loss> {
        Err(Loss::Failed)
    }
    /// A script element does not run, for the first reason met in its
    /// source and the modules it needs; `origin` is the refused one. Told
    /// once for each element gathered.
    fn lost(&mut self, _why: Loss, _origin: Option<&str>) {}
    fn cancelled(&self) -> bool;
}
