//! The prose faces at sizes other than a raster's own: one family at one
//! size a page, at most `PAGES` pages, held in fixed storage, covering
//! their glyphs in one shared scratch. A size no page holds takes an empty
//! place, else the place of the page drawn from longest ago, whose atlas
//! storage the new face covers into, so after the first `PAGES` no page is
//! allocated again; a page let go is made again when its size is next
//! drawn, its glyphs covered again as they are asked for. A page of a
//! page's own font, forgotten when the fonts are replaced, lets its face,
//! and so the font's bytes, go and keeps its atlas storage for the next.
use super::{Bytes, PAGES, PAGE_KEYS};
use crate::atlas::{Atlas, Slot, Style};
use crate::face::{Face, Scratch};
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
    /// Lookups so far: the age each page's `used` is read against.
    clock: u64,
    /// Pages made, each remade one counted again.
    made: u64,
}

impl Default for Pages {
    fn default() -> Self {
        Self {
            held: std::array::from_fn(|_| None),
            scratch: Scratch::default(),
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
    /// refused at the size, which `Faces::new`'s checks rule out for a
    /// family; a page's own font that refuses it is refused before any
    /// place is taken, so it evicts no page and gives up no atlas.
    pub(super) fn glyph(
        &mut self,
        bytes: Bytes<'_>,
        family: TextFamily,
        pixels: u16,
        style: Style,
        scalar: char,
    ) -> Option<(Slot, &Atlas)> {
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let found = self.held.iter().position(|place| {
            matches!(place, Some(Place::Drawn(page)) if page.family == family && page.pixels == pixels)
        });
        let index = match found {
            Some(index) => index,
            None => {
                if !bytes.sizes(pixels) {
                    return None;
                }
                let index = self
                    .held
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, place)| match place {
                        Some(Place::Drawn(page)) => page.used,
                        None | Some(Place::Spare(_)) => 0,
                    })
                    .map(|(index, _)| index)?;
                let place = self.held.get_mut(index)?;
                let atlas = match place.take() {
                    None => Atlas::with_keys(PAGE_KEYS),
                    Some(Place::Spare(atlas)) => atlas,
                    Some(Place::Drawn(page)) => page.face.into_atlas(),
                };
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
        let slot = page.face.glyph_with(&mut self.scratch, style, scalar);
        Some((slot, page.face.atlas()))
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
