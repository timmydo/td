//! `content`, which a `::before` or `::after` pseudo-element's box shows
//! (DESIGN.md, "Generated content").
use super::*;

/// Items one `content` value holds; past it the declaration is invalid.
pub const MAX_CONTENT_ITEMS: usize = 64;
/// String bytes one `content` value holds, its items together; past it
/// the declaration is invalid.
pub const MAX_CONTENT_BYTES: usize = 16 * 1024;

/// One item of a `content` list, in order.
#[derive(Debug, PartialEq, Eq)]
pub enum ContentItem {
    /// A string, as its token decoded it.
    Text(Text),
}

/// A `content` list: what a pseudo-element's box shows, its items' text
/// in order.
#[derive(Debug, PartialEq, Eq)]
pub struct Content {
    pub(crate) items: BudgetVec<ContentItem>,
}
impl Content {
    pub fn items(&self) -> &[ContentItem] {
        &self.items
    }
}

/// `normal`, `none`, or one or more strings, then optionally a `/` and
/// one or more strings of alternative text, which is checked and
/// dropped: nothing reads it. Anything else, or a list past
/// MAX_CONTENT_ITEMS or MAX_CONTENT_BYTES, is invalid.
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
    let strings = |part: &[Component]| {
        let mut any = false;
        for value in part.iter().filter(|v| !v.whitespace()) {
            if !matches!(value, Component::Token(Token::String(_))) {
                return false;
            }
            any = true;
        }
        any
    };
    if !strings(list) || alternative.is_some_and(|part| !strings(part)) {
        return Ok(None);
    }
    let mut items = BudgetVec::new(memory)?;
    let mut bytes = 0usize;
    for value in list {
        let Component::Token(Token::String(text)) = value else {
            continue;
        };
        bytes = bytes.saturating_add(text.len());
        if items.len() == MAX_CONTENT_ITEMS || bytes > MAX_CONTENT_BYTES {
            return Ok(None);
        }
        items.try_push(ContentItem::Text(text.try_clone()?))?;
    }
    Ok(Some(Specified::Ready(ComputedValue::Content(
        BudgetShared::new(memory, Content { items })?,
    ))))
}
