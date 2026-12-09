//! `::before` and `::after` boxes and their text (DESIGN.md,
//! "Generated content").
use crate::{BoxId, Error, StyleId};
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_css::selectors::PseudoElement;
use td_css::values::{ComputedValue, ContentItem};
use td_css::{ComputedStyle, Property};

/// A generated text box's bytes in the styled document's generated text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GeneratedText {
    pub id: BoxId,
    pub start: u32,
    pub end: u32,
}

/// A pseudo-element the cascade found generating a box: its originating
/// element's node index, which one, and its style.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pending {
    pub node: usize,
    pub pseudo: PseudoElement,
    pub style: StyleId,
}

/// Whether a pseudo-element of this computed style generates a box: its
/// `content` is a list, not `normal` or `none` (CSS Generated Content 3
/// §1), its display is not `none`, and its position is not `absolute`
/// or `fixed`, which td lays out nowhere: laid in flow, a CSS tooltip
/// would show inline (DESIGN.md, "Generated content").
pub(crate) fn generates(style: &ComputedStyle) -> bool {
    let word = |p| match style.get(p) {
        Some(ComputedValue::Keyword(w)) => Some(*w),
        _ => None,
    };
    matches!(
        style.get(Property::Content),
        Some(ComputedValue::Content(_))
    ) && word(Property::Display) != Some("none")
        && !matches!(word(Property::Position), Some("absolute" | "fixed"))
}

/// The pseudo-elements found while cascading, sorted by element and
/// which, then their boxes' text as box generation makes it.
pub(crate) struct Generation {
    pending: BudgetVec<Pending>,
    texts: BudgetVec<GeneratedText>,
    text: BudgetString,
    /// The text's capacity charged so far, in doubling steps.
    text_charged: usize,
}
impl Generation {
    pub fn new(memory: &Budget) -> Result<Self, Error> {
        Ok(Self {
            pending: BudgetVec::new(memory)?,
            texts: BudgetVec::new(memory)?,
            text: BudgetString::new(memory)?,
            text_charged: 0,
        })
    }
    /// One found while cascading; `charge` admits the record's growth.
    pub fn found(
        &mut self,
        pending: Pending,
        charge: &mut dyn FnMut(usize) -> Result<(), Error>,
    ) -> Result<(), Error> {
        grow(&mut self.pending, charge)?;
        self.pending.try_push(pending)?;
        Ok(())
    }
    /// How many were found: at most two boxes each.
    pub fn found_count(&self) -> usize {
        self.pending.len()
    }
    /// Sorted for `style_of`; the cascade meets elements in its own order.
    pub fn settle(&mut self) {
        self.pending
            .sort_unstable_by_key(|p| (p.node, p.pseudo == PseudoElement::After));
    }
    /// The style of element `node`'s `pseudo`, if it generates a box.
    pub fn style_of(&self, node: usize, pseudo: PseudoElement) -> Option<StyleId> {
        if self.pending.is_empty() {
            return None;
        }
        let key = (node, pseudo == PseudoElement::After);
        self.pending
            .binary_search_by_key(&key, |p| (p.node, p.pseudo == PseudoElement::After))
            .ok()
            .and_then(|at| self.pending.get(at))
            .map(|p| p.style)
    }
    /// The text of `content` appended for box `id`, its items' strings in
    /// order; false, appending nothing, when it is empty. `charge`
    /// admits the text's and the record's growth.
    pub fn text(
        &mut self,
        id: BoxId,
        style: &ComputedStyle,
        charge: &mut dyn FnMut(usize) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let Some(ComputedValue::Content(content)) = style.get(Property::Content) else {
            return Ok(false);
        };
        let start = self.text.len();
        for item in content.items() {
            let ContentItem::Text(text) = item;
            let needed = self
                .text
                .len()
                .checked_add(text.len())
                .ok_or(Error::Limit("MAX_PAGE_BYTES"))?;
            if needed > self.text_charged {
                let capacity = needed.max(self.text_charged.saturating_mul(2)).max(64);
                charge(
                    capacity
                        .checked_sub(self.text_charged)
                        .and_then(|n| n.checked_mul(2))
                        .and_then(|n| n.checked_add(32))
                        .ok_or(Error::Limit("MAX_PAGE_BYTES"))?,
                )?;
                self.text_charged = capacity;
            }
            self.text.try_push_str(text)?;
        }
        let end = self.text.len();
        if end == start {
            return Ok(false);
        }
        let narrow = |n: usize| u32::try_from(n).map_err(|_| Error::Limit("MAX_PAGE_BYTES"));
        grow(&mut self.texts, charge)?;
        self.texts.try_push(GeneratedText {
            id,
            start: narrow(start)?,
            end: narrow(end)?,
        })?;
        Ok(true)
    }
    /// The boxes' text and records, once box generation is done.
    pub fn finish(self) -> (BudgetString, BudgetVec<GeneratedText>) {
        (self.text, self.texts)
    }
}

#[cfg(test)]
mod tests;

/// A doubling step of `values`, charged before it is reserved.
fn grow<T>(
    values: &mut BudgetVec<T>,
    charge: &mut dyn FnMut(usize) -> Result<(), Error>,
) -> Result<(), Error> {
    if values.len() == values.capacity() {
        let added = values.capacity().max(4);
        charge(doubled::<T>(added))?;
        BudgetVec::try_reserve_exact(values, added)?;
    }
    Ok(())
}

/// What `count` values' storage is charged: doubled, and an allocation.
fn doubled<T>(count: usize) -> usize {
    count
        .saturating_mul(2 * core::mem::size_of::<T>())
        .saturating_add(32)
}
