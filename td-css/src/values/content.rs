//! `content`, which a `::before` or `::after` pseudo-element's box shows
//! (DESIGN.md, "Generated content").
use super::*;

/// Items one `content` value holds; past it the declaration is invalid.
pub const MAX_CONTENT_ITEMS: usize = 64;
/// String bytes one `content` value holds, its items together, attribute
/// names included; past it the declaration is invalid.
pub const MAX_CONTENT_BYTES: usize = 16 * 1024;

/// One item of a `content` list, in order.
#[derive(Debug, PartialEq, Eq)]
pub enum ContentItem {
    /// A string, as its token decoded it.
    Text(Text),
    /// `attr(name)`: the originating element's attribute of that name,
    /// ASCII-lowercased as HTML's attribute names are, or nothing.
    Attr(Text),
    /// `open-quote` and `close-quote`: a quotation mark for the nesting
    /// depth, which they step.
    OpenQuote,
    CloseQuote,
    /// `no-open-quote` and `no-close-quote`: the depth stepped, no mark.
    NoOpenQuote,
    NoCloseQuote,
}
impl ContentItem {
    /// The text it names itself: a string's, or an attribute's name.
    pub fn text(&self) -> Option<&Text> {
        match self {
            Self::Text(text) | Self::Attr(text) => Some(text),
            _ => None,
        }
    }
}

/// A `content` list: what a pseudo-element's box shows, its items in
/// order.
#[derive(Debug, PartialEq, Eq)]
pub struct Content {
    pub(crate) items: BudgetVec<ContentItem>,
}
impl Content {
    pub fn items(&self) -> &[ContentItem] {
        &self.items
    }
}

/// `normal`, `none`, or one or more of strings, `attr(name)` and the
/// four quote keywords, then optionally a `/` and one or more strings or
/// `attr()`s of alternative text, which is checked and dropped: nothing
/// reads it. Anything else, or a list past MAX_CONTENT_ITEMS or
/// MAX_CONTENT_BYTES, is invalid.
pub(super) fn parse(values: &[Component], memory: &Budget) -> Result<Option<Specified>, Error> {
    if let Some(word) = keyword(values, &["normal", "none"]) {
        return Ok(Some(word));
    }
    let mut parts = values.split(|v| v.delim('/'));
    let list = parts.next().unwrap_or_default();
    let alternative = parts.next();
    if parts.next().is_some() {
        return Ok(None);
    }
    if let Some(part) = alternative {
        let mut any = false;
        for value in part.iter().filter(|v| !v.whitespace()) {
            match item(value) {
                Some(Parsed::Text(_) | Parsed::Attr(_)) => any = true,
                _ => return Ok(None),
            }
        }
        if !any {
            return Ok(None);
        }
    }
    let mut items = BudgetVec::new(memory)?;
    let mut bytes = 0usize;
    for value in list.iter().filter(|v| !v.whitespace()) {
        let Some(parsed) = item(value) else {
            return Ok(None);
        };
        if items.len() == MAX_CONTENT_ITEMS {
            return Ok(None);
        }
        let item = match parsed {
            Parsed::Text(text) => {
                bytes = bytes.saturating_add(text.len());
                ContentItem::Text(text.try_clone()?)
            }
            Parsed::Attr(name) => {
                bytes = bytes.saturating_add(name.len());
                ContentItem::Attr(syntax::lower_text(memory, name)?)
            }
            Parsed::Quote(quote) => quote,
        };
        if bytes > MAX_CONTENT_BYTES {
            return Ok(None);
        }
        items.try_push(item)?;
    }
    if items.is_empty() {
        return Ok(None);
    }
    Ok(Some(Specified::Ready(ComputedValue::Content(
        BudgetShared::new(memory, Content { items })?,
    ))))
}

enum Parsed<'a> {
    Text(&'a Text),
    Attr(&'a str),
    Quote(ContentItem),
}

/// One component of a list; None for one no list takes.
fn item(value: &Component) -> Option<Parsed<'_>> {
    match value {
        Component::Token(Token::String(text)) => Some(Parsed::Text(text)),
        Component::Token(Token::Ident(name)) => syntax::keyword(
            name,
            &[
                "open-quote",
                "close-quote",
                "no-open-quote",
                "no-close-quote",
            ],
        )
        .map(|word| {
            Parsed::Quote(match word {
                "open-quote" => ContentItem::OpenQuote,
                "close-quote" => ContentItem::CloseQuote,
                "no-open-quote" => ContentItem::NoOpenQuote,
                _ => ContentItem::NoCloseQuote,
            })
        }),
        // CSS 2.2's `attr(name)`: one identifier, no type or fallback.
        Component::Function { name, values } if name.eq_ignore_ascii_case("attr") => {
            match syntax::trim(values) {
                [Component::Token(Token::Ident(name))] => Some(Parsed::Attr(name)),
                _ => None,
            }
        }
        _ => None,
    }
}
