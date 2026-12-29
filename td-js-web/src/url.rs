//! Bounded browser URL parsing and form coding. The page keeps only
//! strings and pairs, never a native URL or a network capability.
use super::dom::{bounded_string, check};
use crate::address::{self, MAX_URL};
use td_alloc::BudgetString;
use td_js::{Binding, BindingError, Host, Reply, StrView, Termination};
use td_url::{Reference, Url};

const COMPONENT: usize = 64 << 10;

/// The text of a page's judged base.
pub(super) fn base<'a>(
    url: &Url,
    call: &mut Binding<'_>,
    out: &'a mut BudgetString,
) -> Result<Reply<'a>, BindingError> {
    call.charge((url.origin().len() + url.path_and_query().len()) as u32);
    out.clear();
    out.try_push_str(url.origin()).map_err(Termination::from)?;
    out.try_push_str(url.path_and_query())
        .map_err(Termination::from)?;
    Ok(Reply::Text(out))
}

pub(super) fn call<'a>(
    host: &mut dyn crate::PageHost,
    call: &mut Binding<'_>,
    out: &'a mut BudgetString,
) -> Result<Reply<'a>, BindingError> {
    let op = call.text(1)?;
    let is = |name: &[u8]| op.same(StrView::Latin1(name));
    if is(b"limit") {
        return Ok(Reply::Number(MAX_URL as f64));
    }
    if is(b"componentLimit") {
        return Ok(Reply::Number(COMPONENT as f64));
    }
    if is(b"overlong") {
        let units = call.number(2)? as usize;
        if units > MAX_URL {
            host.long_address(address::Length::Utf16(units));
        }
        return Ok(Reply::Bool(false));
    }
    let socket = is(b"socket");
    let policy = if socket {
        address::SOCKET
    } else {
        td_url::BROWSER
    };
    let request = socket || is(b"request");
    let join = request || is(b"join");
    let parse = join || is(b"parse");
    let encode = is(b"encode");
    let decode = is(b"decode");
    let form = encode || decode;
    let part = if is(b"path") {
        Some(Part::Path)
    } else if is(b"query") {
        Some(Part::Query)
    } else if is(b"hash") {
        Some(Part::Fragment)
    } else {
        None
    };
    let mut input = BudgetString::new(out.budget()).map_err(Termination::from)?;
    let limit = if form { COMPONENT } else { policy.max_bytes() };
    let fits = if request {
        super::dom::bounded_address(host, &mut input, call.text(2)?, limit)?
    } else {
        bounded_string(host, &mut input, call.text(2)?, limit)?
    };
    if !fits {
        return if form {
            Err(BindingError::Range("Form component too long"))
        } else {
            Ok(Reply::Null)
        };
    }
    out.clear();
    call.charge(input.len() as u32);
    if parse {
        let reference = if join {
            // The closure passes an already canonical absolute base.
            if !bounded_string(host, out, call.text(3)?, MAX_URL)? {
                return Ok(Reply::Null);
            }
            // A fragment can contain a literal backslash, forbidden
            // in a fetch URL and irrelevant to reference resolution.
            let base = out.split_once('#').map_or(out.as_str(), |(base, _)| base);
            call.charge(base.len() as u32);
            address::parse(out.budget(), base)
                .and_then(|base| address::resolve_within(out.budget(), &base, &input, policy))
        } else if absolute(&input) {
            address::address(out.budget(), &input)
        } else {
            return Ok(Reply::Null);
        };
        let result = if request {
            address::attempted(host, reference)?
        } else {
            address::optional(reference)?
        };
        let Some(Reference::Fetch { url, fragment }) = result else {
            return Ok(Reply::Null);
        };
        serialize(host, out, &url, fragment.as_deref())?;
    } else if decode {
        form_decode(host, out, &input)?;
    } else if encode {
        let mut at = 0;
        td_url::form_component(&input, &mut |piece| {
            if at % 1024 == 0 {
                check(host)?;
            }
            at += 1;
            out.try_push_str(piece).map_err(Termination::from)
        })?;
    } else if let Some(part) = part {
        escape(host, out, &input, part)?;
    } else {
        return Err(BindingError::Type("Invalid URL operation"));
    }
    call.charge(out.len() as u32);
    if !form && out.len() > limit {
        if request {
            host.long_address(address::Length::Bytes(out.len() - (limit - MAX_URL)));
        }
        return Ok(Reply::Null);
    }
    Ok(Reply::Text(out))
}

pub(super) fn serialize(
    host: &mut dyn Host,
    out: &mut BudgetString,
    url: &Url,
    fragment: Option<&str>,
) -> Result<(), Termination> {
    out.clear();
    out.try_push_str(url.origin())?;
    out.try_push_str(url.path_and_query())?;
    if let Some(fragment) = fragment {
        out.try_push('#')?;
        escape(host, out, fragment, Part::Fragment)?;
    }
    Ok(())
}

// address() can infer a missing scheme or missing slashes for the
// address bar. Require both here, after the same whitespace cleaning.
fn absolute(text: &str) -> bool {
    let mut input = text
        .trim_start_matches(|c: char| c <= ' ')
        .bytes()
        .filter(|b| !matches!(b, b'\t' | b'\r' | b'\n'))
        .map(|b| b.to_ascii_lowercase())
        .peekable();
    input.by_ref().take(4).eq(b"http".iter().copied()) && {
        input.next_if_eq(&b's');
        input.next() == Some(b':')
            && matches!(input.next(), Some(b'/' | b'\\'))
            && matches!(input.next(), Some(b'/' | b'\\'))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Path,
    Query,
    Fragment,
}

// Protect delimiters and trailing spaces in component setters before
// resolving the whole URL. The fragment bypasses td-url's encoder.
pub(super) fn escape(
    host: &mut dyn Host,
    out: &mut BudgetString,
    text: &str,
    part: Part,
) -> Result<(), Termination> {
    for (i, byte) in text.bytes().enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        escape_byte(out, byte, part)?;
    }
    Ok(())
}

/// Escape one bounded navigation fragment the same way as location.hash.
pub fn escaped_fragment(
    fragment: &str,
    budget: &td_alloc::Budget,
) -> Result<Option<BudgetString>, td_alloc::BudgetError> {
    if fragment.len() > MAX_URL {
        return Ok(None);
    }
    let mut out = BudgetString::new(budget)?;
    for byte in fragment.bytes() {
        escape_byte(&mut out, byte, Part::Fragment)?;
        if out.len() > MAX_URL {
            return Ok(None);
        }
    }
    Ok(Some(out))
}

fn escape_byte(out: &mut BudgetString, byte: u8, part: Part) -> Result<(), td_alloc::BudgetError> {
    if matches!(byte, b'\t' | b'\r' | b'\n') {
        return Ok(());
    }
    if !byte.is_ascii_graphic()
        || matches!(byte, b'"' | b'<' | b'>')
        || (part != Part::Query && byte == b'`')
        || (part != Part::Fragment && byte == b'#')
        || (part == Part::Path && byte == b'?')
    {
        let hex = |n: u8| char::from(if n < 10 { b'0' + n } else { b'A' + n - 10 });
        out.try_push('%')?;
        out.try_push(hex(byte >> 4))?;
        out.try_push(hex(byte & 15))?;
    } else {
        out.try_push(char::from(byte))?;
    }
    Ok(())
}

fn form_decode(host: &mut dyn Host, out: &mut BudgetString, text: &str) -> Result<(), Termination> {
    let mut bytes = td_alloc::BudgetVec::with_capacity(out.budget(), text.len())?;
    let mut input = text.as_bytes();
    while let Some((&b, rest)) = input.split_first() {
        input = rest;
        if bytes.len() % 1024 == 0 {
            check(host)?;
        }
        let mut byte = if b == b'+' { b' ' } else { b };
        if b == b'%' {
            if let [hi, lo, tail @ ..] = rest {
                let digit = |b| char::from(b).to_digit(16);
                if let (Some(hi), Some(lo)) = (digit(*hi), digit(*lo)) {
                    byte = (hi * 16 + lo) as u8;
                    input = tail;
                }
            }
        }
        bytes.try_push(byte)?;
    }
    for (i, chunk) in bytes.utf8_chunks().enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        out.try_push_str(chunk.valid())?;
        if !chunk.invalid().is_empty() {
            out.try_push(char::REPLACEMENT_CHARACTER)?;
        }
    }
    Ok(())
}
