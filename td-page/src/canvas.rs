//! Immutable canvas sizes and pixels on an opted-in snapshot.

use crate::inline::{Inline, Set, Shown, MAX_PICTURES};
use crate::tree::Tree;
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetVec, Resident};
use td_html::document::{Namespace, NodeId};
use td_layout::block::IntrinsicSize;
use td_pixels::Picture;

/// Straight RGBA, or empty for a clear bitmap or private measurement.
/// A nonzero revision identifies one bitmap within a session. Revision
/// zero always means transparent.
pub struct Canvas<'a> {
    pub width: usize,
    pub height: usize,
    pub revision: u64,
    pub rgba: &'a [u8],
}

struct Entry {
    id: NodeId,
    dimensions: (usize, usize),
    revision: u64,
}

pub(crate) struct Surfaces {
    sizes: BudgetVec<Entry>,
    pub(crate) painted: Option<Set>,
}

impl Surfaces {
    fn entry(&self, id: NodeId) -> Option<&Entry> {
        let at = self
            .sizes
            .binary_search_by_key(&id.index(), |e| e.id.index())
            .ok()?;
        self.sizes.get(at).filter(|e| e.id == id)
    }

    pub(crate) fn size(&self, id: NodeId) -> Option<IntrinsicSize> {
        let (w, h) = self.entry(id)?.dimensions;
        let pixels = |n| u32::try_from(n).unwrap_or(u32::MAX);
        let mut size = IntrinsicSize::picture_px(pixels(w), pixels(h));
        if w == 0 || h == 0 {
            size.ratio = None;
        }
        Some(size)
    }

    fn retained(&self, entry: &Entry) -> Option<&BudgetShared<Inline>> {
        let old = self.entry(entry.id)?;
        if old.revision != entry.revision || old.dimensions != entry.dimensions {
            return None;
        }
        self.painted.as_ref()?.get(entry.id)
    }
}

fn copy(page: &Budget, canvas: &Canvas<'_>) -> Result<BudgetShared<Inline>, BudgetError> {
    let charge = page.charge(canvas.rgba.len())?;
    let pixels = td_alloc::copy_vec(page, canvas.rgba)?;
    let retained = pixels.capacity();
    let image =
        Picture::new(canvas.width, canvas.height, pixels).map_err(|_| BudgetError::Limit)?;
    let resident = Resident::new(image.into_fitted(), charge, retained)?;
    BudgetShared::new(
        page,
        Inline::new(resident, (canvas.width, canvas.height), None),
    )
}

impl Tree {
    /// Replace attached HTML canvases, preserving their fallback children
    /// in the DOM. Supply only a previous snapshot of this same session.
    pub fn with_canvases<'a>(
        mut self,
        page: &Budget,
        previous: Option<&Tree>,
        work: u64,
        read: impl FnMut(NodeId) -> Option<Canvas<'a>>,
    ) -> Result<Self, BudgetError> {
        let old = previous.and_then(|t| t.canvases.as_deref());
        // Neither foreign content nor canvas fallback children are laid.
        let mut next = Some(self.document().root());
        let ids = core::iter::from_fn(|| loop {
            let id = next?;
            let element = self.document().node(id).and_then(|n| n.element());
            let foreign = element.is_some_and(|e| e.namespace != Namespace::Html);
            let canvas = !foreign && element.is_some_and(|e| e.name == "canvas");
            next = self.next(id, foreign || canvas);
            if canvas {
                return Some(id);
            }
        });
        self.canvases = Surfaces::project(page, ids, old, work, read)?;
        Ok(self)
    }

    pub(crate) fn refresh_pixels<'a>(
        &self,
        page: &Budget,
        work: u64,
        mut read: impl FnMut(NodeId) -> Option<Canvas<'a>>,
    ) -> Result<Self, BudgetError> {
        let old = self.canvases.as_ref().ok_or(BudgetError::Limit)?;
        let mut tree = self.without_canvases()?;
        let ids = old.sizes.iter().map(|e| e.id);
        tree.canvases = Surfaces::project(page, ids, Some(old), work, |id| {
            let canvas = read(id)?;
            (old.entry(id)?.dimensions == (canvas.width, canvas.height)
                && (canvas.revision == 0 || !canvas.rgba.is_empty()))
            .then_some(canvas)
        })?;
        Ok(tree)
    }
}

impl Surfaces {
    fn project<'a>(
        page: &Budget,
        ids: impl Iterator<Item = NodeId>,
        old: Option<&Self>,
        work: u64,
        mut read: impl FnMut(NodeId) -> Option<Canvas<'a>>,
    ) -> Result<Option<BudgetShared<Self>>, BudgetError> {
        let mut sizes = BudgetVec::new(page)?;
        let mut shown = BudgetVec::new(page)?;
        for id in ids {
            let canvas = read(id).ok_or(BudgetError::Limit)?;
            if !canvas.rgba.is_empty() {
                let (w, h) = (canvas.width, canvas.height);
                if w > td_pixels::MAX_PICTURE_AXIS
                    || h > td_pixels::MAX_PICTURE_AXIS
                    || w * h > td_pixels::MAX_PICTURE_PIXELS
                    || canvas.rgba.len() != w * h * 4
                {
                    return Err(BudgetError::Limit);
                }
            }
            let entry = Entry {
                id,
                dimensions: (canvas.width, canvas.height),
                revision: canvas.revision,
            };
            if !canvas.rgba.is_empty() && entry.revision != 0 {
                if shown.len() == MAX_PICTURES {
                    return Err(BudgetError::Limit);
                }
                let picture = match old.and_then(|c| c.retained(&entry)) {
                    Some(image) => image.try_clone()?,
                    None => copy(page, &canvas)?,
                };
                shown.try_push(Shown::new(id, picture))?;
            }
            sizes.try_push(entry)?;
        }
        if sizes.is_empty() {
            return Ok(None);
        }
        sizes.sort_unstable_by_key(|entry| entry.id.index());
        let painted = if shown.is_empty() {
            None
        } else {
            let term = page.child((16 << 20) + Budget::metadata_bytes())?;
            Some(Set::new(shown, &term, work)?)
        };
        BudgetShared::new(page, Surfaces { sizes, painted }).map(Some)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn snapshot(page: &Budget) -> Tree {
        let doc = td_html::document::parse("<canvas></canvas>").unwrap();
        Tree::from_snapshot(doc, page).unwrap()
    }

    fn project(
        page: &Budget,
        previous: Option<&Tree>,
        revision: u64,
        rgba: &[u8],
    ) -> Result<Tree, BudgetError> {
        snapshot(page).with_canvases(page, previous, 128, |_| {
            Some(Canvas {
                width: 1,
                height: 1,
                revision,
                rgba,
            })
        })
    }

    fn image(tree: &Tree) -> &BudgetShared<Inline> {
        let surfaces = tree.canvases.as_ref().unwrap();
        let id = surfaces.sizes.first().unwrap().id;
        surfaces.painted.as_ref().unwrap().get(id).unwrap()
    }

    #[test]
    fn publication_keeps_immutable_pixels_only_for_the_same_revision() {
        let page = Budget::new(32 << 20).unwrap();
        let old = project(&page, None, 1, &[2, 4, 6, 128]).unwrap();
        let kept = project(&page, Some(&old), 1, &[2, 4, 6, 128]).unwrap();
        assert!(BudgetShared::ptr_eq(image(&old), image(&kept)));
        let changed = project(&page, Some(&kept), 2, &[20, 40, 60, 255]).unwrap();
        assert!(!BudgetShared::ptr_eq(image(&kept), image(&changed)));
        assert_eq!(image(&old).picture().bgra, [3, 2, 1, 128]);
        assert_eq!(image(&changed).picture().bgra, [60, 40, 20, 255]);
        let clear = project(&page, Some(&changed), 0, &[0; 4]).unwrap();
        assert!(clear.canvases.as_ref().unwrap().painted.is_none());
    }

    #[test]
    fn pixel_refresh_requires_complete_same_size_surfaces() {
        let page = Budget::new(32 << 20).unwrap();
        let old = project(&page, None, 1, &[2, 4, 6, 128]).unwrap();
        let before = page.used();
        let changed = |width, rgba: &'static [u8]| {
            Some(Canvas {
                width,
                height: 1,
                revision: 2,
                rgba,
            })
        };
        assert!(old.refresh_pixels(&page, 128, |_| None).is_err());
        assert!(old
            .refresh_pixels(&page, 128, |_| changed(2, &[0; 8]))
            .is_err());
        assert!(old.refresh_pixels(&page, 128, |_| changed(1, &[])).is_err());
        let tiny = page.child(512).unwrap();
        let used = tiny.used();
        assert!(old
            .refresh_pixels(&tiny, 128, |_| changed(1, &[0; 4]))
            .is_err());
        assert_eq!(tiny.used(), used);
        drop(tiny);
        assert_eq!(page.used(), before);
        let new = old
            .refresh_pixels(&page, 128, |_| changed(1, &[20, 40, 60, 255]))
            .unwrap();
        assert!(core::ptr::eq(old.document(), new.document()));
        assert_eq!(image(&old).picture().bgra, [3, 2, 1, 128]);
        assert_eq!(image(&new).picture().bgra, [60, 40, 20, 255]);
    }

    #[test]
    fn foreign_and_fallback_subtrees_need_no_projection() {
        let page = Budget::new(1 << 20).unwrap();
        let doc = td_html::document::parse(
            "<svg><foreignObject><canvas></canvas></foreignObject></svg>\
             <canvas id=only><canvas></canvas></canvas>",
        )
        .unwrap();
        let tree = Tree::from_snapshot(doc, &page).unwrap();
        let id = tree
            .document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some("only"))
            .unwrap()
            .0;
        let tree = tree
            .with_canvases(&page, None, 0, |read| {
                assert_eq!(read, id);
                Some(Canvas {
                    width: 0,
                    height: 12,
                    revision: 0,
                    rgba: &[],
                })
            })
            .unwrap();
        let size = tree.canvases.unwrap().size(id).unwrap();
        assert_eq!(
            (size.width, size.height, size.ratio),
            (Some(0), Some(12 * 64), None)
        );
    }

    #[test]
    fn copies_stop_at_the_picture_limit_and_return_every_reservation() {
        let page = Budget::new(32 << 20).unwrap();
        let one = |_| {
            Some(Canvas {
                width: 1,
                height: 1,
                revision: 1,
                rgba: &[255; 4],
            })
        };
        let mut markup = td_alloc::BudgetString::new(&page).unwrap();
        for n in 1..=MAX_PICTURES + 1 {
            markup.try_push_str("<canvas></canvas>").unwrap();
            if n >= MAX_PICTURES {
                let doc = td_html::document::parse(&markup).unwrap();
                let tree = Tree::from_snapshot(doc, &page).unwrap();
                assert_eq!(
                    tree.with_canvases(&page, None, 0, one).is_ok(),
                    n == MAX_PICTURES
                );
            }
        }
        let mut accepted = false;
        for attempts in 0..32 {
            let term = page
                .child_with_reservation_limit(1 << 20, attempts)
                .unwrap();
            let used = term.used();
            let result = snapshot(&page).with_canvases(&term, None, 0, one);
            accepted = result.is_ok();
            drop(result);
            assert_eq!(term.used(), used);
            if accepted {
                break;
            }
        }
        assert!(accepted);
    }

    #[test]
    fn refused_or_invalid_copies_return_their_page_charge() {
        let page = Budget::new(1 << 20).unwrap();
        let before = page.used();
        assert!(project(&page, None, 1, &[1; 3]).is_err());
        assert_eq!(page.used(), before);
        let tiny = page.child(128).unwrap();
        let start = tiny.used();
        let node = snapshot(&page);
        assert!(node
            .with_canvases(&tiny, None, 128, |_| Some(Canvas {
                width: 128,
                height: 1,
                revision: 1,
                rgba: &[255; 512]
            }))
            .is_err());
        assert_eq!(tiny.used(), start);
    }
}
