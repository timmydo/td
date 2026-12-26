//! Classify parser-inserted scripts and check response media types.
//! The caller supplies policy fields and owns all network authority.
use td_h1::{is_forbidden_control, is_token, trim_ows};
use td_html::document::{Element, Namespace};
mod policy;
mod sources;
pub use policy::{InlineHash, Policy};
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

/// Browser policy boundary for a prepared page. All references are
/// untrusted. The host checks origin, every redirect and response, and
/// enforces its own transfer, time and request limits.
pub trait ModuleSource {
    /// Write a canonical request URL. None uses the document base.
    /// Only a script element's src sets entry.
    fn resolve(
        &mut self,
        referrer: Option<&str>,
        reference: &str,
        entry: bool,
        url: &mut td_alloc::BudgetString,
    ) -> bool;
    /// Supply an admitted final URL and decoded JavaScript.
    fn fetch(
        &mut self,
        url: &str,
        final_url: &mut td_alloc::BudgetString,
        body: &mut td_alloc::BudgetString,
    ) -> bool;
    /// Supply a classic using the document's encoding rules. Denied
    /// unless the caller explicitly supports async classic scripts.
    fn fetch_classic(
        &mut self,
        _url: &str,
        _final_url: &mut td_alloc::BudgetString,
        _body: &mut td_alloc::BudgetString,
    ) -> bool {
        false
    }
    fn cancelled(&self) -> bool;
}
