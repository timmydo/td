//! A bounded open-addressed measurement cache. Refusal disables further
//! allocation attempts; existing storage remains usable and answers stay exact.
use super::{Style, TextFamily, MAX_MEASURES};
use crate::family::{Advance, Measured};
use td_alloc::{Budget, BudgetVec};
pub(super) type Key = (TextFamily, Style, char);
/// The measurement and its width at the default prose size.
pub(super) type Value = (Glyph, u32);

/// What measures a scalar: the families' headless measurement, or a
/// page's own font that maps it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Glyph {
    Measured(Measured),
    Page(Advance),
    Wide,
    Invisible,
}

impl Glyph {
    /// Advance in `UNIT`s at `pixels_per_em`, the bitmap cell's `bitmap`.
    pub(super) fn at(self, pixels_per_em: u16, bitmap: u32) -> u32 {
        match self {
            Self::Measured(measured) => measured.at(pixels_per_em, bitmap),
            Self::Page(advance) => advance.at(pixels_per_em),
            Self::Wide => bitmap.saturating_mul(2),
            Self::Invisible => 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    scalar: char,
    /// `TextFamily::code` when it fits. Higher families use uncached lookup.
    family: u8,
    style: Style,
    glyph: Glyph,
    width: u32,
}

impl Entry {
    fn holds(self, (family, style, scalar): Key) -> bool {
        u32::from(self.family) == family.code() && self.style == style && self.scalar == scalar
    }
}

// Cache capacity is charged in slots under the caller's budget.
const _: () = assert!(core::mem::size_of::<Option<Entry>>() <= 16);

#[derive(Debug, Default)]
pub(super) struct Cache {
    slots: Option<BudgetVec<Option<Entry>>>,
    provide: Option<fn(usize) -> Result<Budget, td_alloc::BudgetError>>,
    used: usize,
    refused: bool,
}
impl Clone for Cache {
    fn clone(&self) -> Self {
        // A clone need not duplicate an optional cache's backing storage.
        self.slots.as_ref().map_or_else(
            || Self {
                refused: self.refused,
                provide: self.provide,
                ..Self::default()
            },
            |s| Self::new(s.budget()),
        )
    }
}
fn index(family: u32, style: Style, scalar: char, size: usize) -> usize {
    let hash = (scalar as u32).wrapping_mul(0x9e3779b1)
        ^ family.wrapping_mul(0x85ebca6b)
        ^ (style as u32).wrapping_mul(0xc2b2ae35);
    (hash as usize) & (size - 1)
}
impl Cache {
    pub(super) fn deferred(provide: fn(usize) -> Result<Budget, td_alloc::BudgetError>) -> Self {
        Self {
            provide: Some(provide),
            ..Self::default()
        }
    }
    pub(super) fn new(budget: &Budget) -> Self {
        match BudgetVec::new(budget) {
            Ok(slots) => Self {
                slots: Some(slots),
                provide: None,
                used: 0,
                refused: false,
            },
            Err(_) => Self {
                refused: true,
                ..Self::default()
            },
        }
    }
    pub(super) fn get(&self, key: Key) -> Option<Value> {
        let slots = self.slots.as_ref()?;
        if slots.is_empty() {
            return None;
        }
        let (family, style, scalar) = key;
        let mut at = index(family.code(), style, scalar, slots.len());
        for _ in 0..slots.len() {
            let entry = slots.get(at)?.as_ref()?;
            if entry.holds(key) {
                return Some((entry.glyph, entry.width));
            }
            at = (at + 1) & (slots.len() - 1);
        }
        None
    }
    /// Forgets every measurement, keeping the storage.
    pub(super) fn clear(&mut self) {
        if let Some(slots) = &mut self.slots {
            slots.fill(None);
        }
        self.used = 0;
    }
    pub(super) fn insert(&mut self, key: Key, value: Value) {
        let (family, style, scalar) = key;
        let Ok(family) = u8::try_from(family.code()) else {
            return;
        };
        if let Some(provide) = self.provide.take() {
            let limit =
                4 * MAX_MEASURES * core::mem::size_of::<Option<Entry>>() + Budget::metadata_bytes();
            match provide(limit).and_then(|b| BudgetVec::new(&b)) {
                Ok(slots) => self.slots = Some(slots),
                Err(_) => self.refused = true,
            }
        }
        let Some(slots) = &mut self.slots else {
            return;
        };
        if self.used >= slots.len() / 2 {
            if !self.refused && slots.len() < 2 * MAX_MEASURES {
                let size = (slots.len() * 2).max(128);
                match BudgetVec::filled(slots.budget(), size, None) {
                    Ok(mut next) => {
                        for entry in slots.iter().flatten() {
                            put(&mut next, *entry);
                        }
                        *slots = next;
                    }
                    Err(_) => self.refused = true,
                }
            }
            if self.used >= slots.len() / 2 {
                // Forgetting measurements changes speed, never glyph placement.
                slots.fill(None);
                self.used = 0;
            }
        }
        if !slots.is_empty() {
            let (glyph, width) = value;
            put(
                slots,
                Entry {
                    family,
                    style,
                    scalar,
                    glyph,
                    width,
                },
            );
            self.used += 1;
        }
    }
}
fn put(slots: &mut [Option<Entry>], entry: Entry) {
    let mut at = index(
        u32::from(entry.family),
        entry.style,
        entry.scalar,
        slots.len(),
    );
    for _ in 0..slots.len() {
        if let Some(slot) = slots.get_mut(at) {
            if slot.is_none() {
                *slot = Some(entry);
                return;
            }
        }
        at = (at + 1) & (slots.len() - 1);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// An entry of another family where a key's probe starts, as a
    /// displaced cluster leaves one, is not that key's measurement.
    #[test]
    fn another_familys_entry_in_a_keys_slot_is_not_its_measurement() {
        let budget = Budget::new(2 << 20).unwrap();
        let mut slots = BudgetVec::filled(&budget, 128, None).unwrap();
        let sans = TextFamily::Sans;
        let at = index(sans.code(), Style::Regular, 'a', slots.len());
        let advance = Advance {
            units: 7,
            units_per_em: 1000,
        };
        *slots.get_mut(at).unwrap() = Some(Entry {
            scalar: 'a',
            family: TextFamily::Serif.code() as u8,
            style: Style::Regular,
            glyph: Glyph::Page(advance),
            width: 7,
        });
        let cache = Cache {
            slots: Some(slots),
            provide: None,
            used: 1,
            refused: false,
        };
        assert_eq!(cache.get((sans, Style::Regular, 'a')), None);
    }

    /// The same scalars measured in every family and each page font's
    /// place, crowded enough that probes pass one another's entries, are
    /// each family's own.
    #[test]
    fn a_scalar_is_measured_apart_in_each_family_and_page_font() {
        let budget = Budget::new(2 << 20).unwrap();
        let mut cache = Cache::new(&budget);
        let families: Vec<TextFamily> = [TextFamily::Sans, TextFamily::Serif, TextFamily::Mono]
            .into_iter()
            .chain((0..16).map(TextFamily::Page))
            .collect();
        let keys: Vec<Key> = families
            .iter()
            .flat_map(|&family| {
                (0..100).map(move |n| (family, Style::Regular, char::from(b'!' + n)))
            })
            .collect();
        let value = |n: usize| {
            let advance = Advance {
                units: n as u16,
                units_per_em: 1000,
            };
            (Glyph::Page(advance), n as u32)
        };
        for (n, &key) in keys.iter().enumerate() {
            cache.insert(key, value(n));
        }
        for (n, &key) in keys.iter().enumerate() {
            assert_eq!(cache.get(key), Some(value(n)), "{key:?}");
        }
    }
    #[test]
    fn collisions_growth_and_restarts_never_return_another_keys_measurement() {
        let budget = Budget::new(2 << 20).unwrap();
        let base = budget.used();
        let mut cache = Cache::new(&budget);
        for offset in 0..3 {
            for n in 0..(MAX_MEASURES * 2) as u32 {
                let scalar = char::from_u32(32 + n).unwrap_or('x');
                let family = match n % 4 {
                    0 => TextFamily::Sans,
                    1 => TextFamily::Serif,
                    2 => TextFamily::Page(0),
                    _ => TextFamily::Page(15),
                };
                let key = (family, Style::Regular, scalar);
                let advance = Advance {
                    units: (n + offset) as u16,
                    units_per_em: 1000,
                };
                let glyph = if n % 3 == 0 {
                    Glyph::Page(advance)
                } else {
                    Glyph::Measured(Measured::Family {
                        style: Style::Bold,
                        advance,
                    })
                };
                let value = (glyph, n);
                // Insert only on a miss, as Metrics does.
                if let Some(found) = cache.get(key) {
                    assert_eq!(found, value);
                } else {
                    cache.insert(key, value);
                }
                assert_eq!(cache.get(key), Some(value));
            }
            cache = Cache::new(&budget);
            assert_eq!(budget.used(), base);
        }
    }
}
