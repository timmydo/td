//! The prose faces at sizes other than a raster's own: one family at one
//! size a page, at most `PAGES` pages, held in fixed storage, covering
//! their glyphs in one shared scratch. A size no page holds takes a spare or empty
//! place, else the place of the page drawn from longest ago, whose atlas
//! storage the new face covers into, so after the first `PAGES` no page is
//! allocated again; a page let go is made again when its size is next
//! drawn, its glyphs covered again as they are asked for. A page of a
//! page's own font, forgotten when the fonts are replaced, lets its face,
//! and so the font's bytes, go and keeps its atlas storage for the next.
use super::{Bytes, PAGES, PAGE_KEYS};
use crate::atlas::{Atlas, Slot, Style};
use crate::coverage::Work;
use crate::face::{Face, Scratch, MISS_WORK};
use crate::raster::TextFamily;

#[derive(Debug)]
struct Page {
    family: TextFamily,
    pixels: u16,
    /// The lookup that last drew from it.
    used: u64,
    face: Face,
}

/// A place: a page drawn from, or the atlas storage of one let go.
/// `PAGES` of them sit inline, so boxing the larger would allocate.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum Place {
    Drawn(Page),
    Spare(Atlas),
}

#[derive(Debug)]
pub(super) struct Pages {
    held: [Option<Place>; PAGES],
    scratch: Scratch,
    /// Stop requesting storage after a refusal until the scale changes.
    refused: bool,
    /// Lookups so far: the age each page's `used` is read against.
    clock: u64,
    /// Pages made, each remade one counted again.
    made: u64,
}

impl Default for Pages {
    fn default() -> Self {
        Self {
            held: core::array::from_fn(|_| None),
            scratch: Scratch::default(),
            refused: false,
            clock: 0,
            made: 0,
        }
    }
}

impl Pages {
    /// `scalar`'s slot in `style` from the face of `family`, whose bytes
    /// are `bytes`, at `pixels` per em, with the atlas it is on: the page
    /// holding that face, else one made in an empty or spare place or in
    /// the place of the page drawn from longest ago. None when the face is
    /// refused at the size or no storage is available. A page font that
    /// refuses the size is rejected before any place is taken.
    /// A page font's glyph is covered within `work`; none once it is spent.
    /// A page of it not held is charged too, a `MISS_WORK` for each parse:
    /// one to ask its size and two to make it, before which no place is
    /// taken without enough left to look a glyph up.
    pub(super) fn glyph(
        &mut self,
        bytes: Bytes<'_>,
        family: TextFamily,
        pixels: u16,
        style: Style,
        scalar: char,
        mut work: Option<&mut Work>,
    ) -> Option<(Slot, &Atlas)> {
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let found = self.held.iter().position(|place| {
            matches!(place, Some(Place::Drawn(page)) if page.family == family && page.pixels == pixels)
        });
        let index = match found {
            Some(index) => index,
            None => {
                if let Some(work) = &mut work {
                    work.take(MISS_WORK).ok()?;
                }
                if !bytes.sizes(pixels) {
                    return None;
                }
                if let Some(work) = &mut work {
                    if work.left() < 3 * MISS_WORK {
                        work.take(u64::MAX).ok()?;
                    }
                    work.take(2 * MISS_WORK).ok()?;
                }
                let (index, atlas) = self.storage(&super::ATLAS_ADMISSION)?;
                let place = self.held.get_mut(index)?;
                let face = bytes.face_in(atlas, pixels).ok()?;
                self.made = self.made.saturating_add(1);
                *place = Some(Place::Drawn(Page {
                    family,
                    pixels,
                    used: clock,
                    face,
                }));
                index
            }
        };
        let Some(Place::Drawn(page)) = self.held.get_mut(index)?.as_mut() else {
            return None;
        };
        page.used = clock;
        let slot = match work {
            Some(work) => page
                .face
                .glyph_within(&mut self.scratch, work, style, scalar)?,
            None => page.face.glyph_with(&mut self.scratch, style, scalar),
        };
        Some((slot, page.face.atlas()))
    }

    fn storage(
        &mut self,
        admission: &(impl td_alloc::Reservations + ?Sized),
    ) -> Option<(usize, Atlas)> {
        loop {
            let (index, place) = self
                .held
                .iter_mut()
                .enumerate()
                .filter(|(_, place)| !self.refused || place.is_some())
                .min_by_key(|(_, place)| match place {
                    Some(Place::Spare(_)) => (0, 0),
                    None => (1, 0),
                    Some(Place::Drawn(page)) => (2, page.used),
                })?;
            match place.take() {
                Some(Place::Spare(atlas)) => return Some((index, atlas)),
                Some(Place::Drawn(page)) => return Some((index, page.face.into_atlas())),
                None => match Atlas::with_keys(admission, PAGE_KEYS) {
                    Ok(atlas) => return Some((index, atlas)),
                    Err(_) => self.refused = true,
                },
            }
        }
    }

    /// Lets go of every page of a page's own font, whose fonts have been
    /// replaced: its face, and with it the font's bytes, goes; its atlas
    /// storage stays, spare, the next place taken.
    pub(super) fn forget_page_faces(&mut self) {
        for place in &mut self.held {
            let mine = matches!(place, Some(Place::Drawn(page)) if matches!(page.family, TextFamily::Page(_)));
            if !mine {
                continue;
            }
            if let Some(Place::Drawn(page)) = place.take() {
                *place = Some(Place::Spare(page.face.into_atlas()));
            }
        }
    }

    fn drawn(&self) -> impl Iterator<Item = &Page> {
        self.held.iter().filter_map(|place| match place {
            Some(Place::Drawn(page)) => Some(page),
            _ => None,
        })
    }

    /// The pages held.
    pub(super) fn held(&self) -> usize {
        self.drawn().count()
    }

    pub(super) fn made(&self) -> u64 {
        self.made
    }

    /// The most keys a page held resets at.
    pub(super) fn keys(&self) -> Option<usize> {
        self.drawn().map(|page| page.face.atlas().keys()).max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_spare_precedes_empty_slots_without_spending_admission() {
        let mut pages = Pages::default();
        let atlas = Atlas::with_keys(&Alloc::new(2), PAGE_KEYS).unwrap();
        *pages.held.last_mut().unwrap() = Some(Place::Spare(atlas));
        let admission = Alloc::new(2);
        assert_eq!(pages.storage(&admission).unwrap().0, PAGES - 1);
        assert!(pages.storage(&admission).is_some());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_page_font_too_dear_to_make_takes_no_place() {
        use crate::test_fonts::{encoded, Glyph};
        let bytes: std::sync::Arc<[u8]> = encoded(&[('0', Glyph::Empty, 500)], 800, -200).into();
        let bytes = td_font::sfnt::FaceBytes::from(bytes);
        let mut pages = Pages::default();
        let mut look = |pixels, units| {
            let mut work = Work::new(units);
            let family = TextFamily::Page(0);
            let slot = pages
                .glyph(
                    Bytes::Page(&bytes),
                    family,
                    pixels,
                    Style::Regular,
                    '0',
                    Some(&mut work),
                )
                .map(|(slot, _)| slot);
            let sizes: Vec<_> = pages.drawn().map(|page| page.pixels).collect();
            (slot, work.left(), pages.made(), sizes)
        };
        let sizes: Vec<_> = (16..16 + PAGES as u16).collect();
        for (at, &pixels) in sizes.iter().enumerate() {
            // Three parses for the page, and the glyph's own.
            let (slot, left, made, _) = look(pixels, 4 * MISS_WORK + 5);
            assert_eq!((slot, left, made), (Some(Slot::Blank), 5, at as u64 + 1));
        }
        let made = PAGES as u64;
        for units in [0, 1, MISS_WORK, 3 * MISS_WORK, 4 * MISS_WORK - 1] {
            assert_eq!(look(90, units), (None, 0, made, sizes.clone()), "{units}");
        }
        assert_eq!(look(90, 4 * MISS_WORK).2, made + 1);
    }

    #[test]
    fn the_first_refusal_stops_attempts_until_a_scale_change() {
        let unlimited = Alloc::UNLIMITED;
        for attempts in [0, 1] {
            let mut pages = Pages::default();
            assert!(pages.storage(&Alloc::new(attempts)).is_none());
            assert!(pages.storage(&unlimited).is_none());
        }
        assert!(Pages::default().storage(&unlimited).is_some());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn refused_growth_reuses_drawn_pages_now_and_on_later_misses() {
        use crate::test_fonts::{encoded, Glyph};
        for allowance in [0, 1] {
            let bytes = encoded(&[('0', Glyph::Empty, 500)], 800, -200);
            let mut pages = Pages::default();
            let mut face = Face::new(bytes, None, 16).unwrap();
            for (used, attempts) in [(1, allowance), (2, 2)] {
                let id = face.atlas().page().as_ptr();
                *pages.held.last_mut().unwrap() = Some(Place::Drawn(Page {
                    family: TextFamily::Sans,
                    pixels: 16,
                    used,
                    face,
                }));
                let (slot, atlas) = pages.storage(&Alloc::new(attempts)).unwrap();
                assert_eq!(slot, PAGES - 1);
                assert_eq!(atlas.page().as_ptr(), id);
                let bytes = encoded(&[('0', Glyph::Empty, 500)], 800, -200);
                face = Face::sized_in(atlas, bytes.into(), None, 16.0).unwrap();
            }
            assert!(pages.storage(&Alloc::new(2)).is_none());
        }
    }
}
