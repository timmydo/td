//! A caller-owned slot for complete mixed graphics and text frames.
use crate::{Layout, RenderNode, Surface};
use std::fs::File;

#[derive(Default)]
pub struct MixedImage(Option<(u64, Surface)>);

impl MixedImage {
    fn layout((width, height): (usize, usize)) -> Option<Layout> {
        Layout::text(width.try_into().ok()?, height.try_into().ok()?).ok()
    }

    /// Includes the encoder's ramp table, row padding and page rounding.
    pub fn supports(size: (usize, usize)) -> bool {
        Self::layout(size).is_some()
    }

    /// Open a private file for a fresh image or update this released image.
    /// Keep the slot alive and unchanged until the consumer releases it.
    /// On reuse, previous may only name the last input of this same slot.
    /// A failure requires retiring the import and discarding this slot.
    pub fn draw(
        &mut self,
        device: u64,
        size: (usize, usize),
        frame: &[u8],
        previous: Option<&[u8]>,
    ) -> Option<(&File, usize)> {
        let image = update(
            &mut self.0,
            device,
            size,
            Surface::layout,
            |layout| RenderNode::reopen(device)?.render(layout, frame),
            |surface| surface.redraw(frame, None, previous),
        )?;
        Some((image.image(), image.layout().output().pitch as usize))
    }
}

// Consume the released image before checking it. Neither a mismatch
// nor a failed redraw may leave an old export in the slot.
fn update<I>(
    slot: &mut Option<(u64, I)>,
    device: u64,
    size: (usize, usize),
    layout: fn(&I) -> Layout,
    create: impl FnOnce(Layout) -> Option<I>,
    redraw: impl FnOnce(I) -> Option<I>,
) -> Option<&I> {
    let next = match slot.take() {
        None => create(MixedImage::layout(size)?)?,
        Some((node, image)) => {
            let target = layout(&image).output();
            if node != device || (usize::from(target.width), usize::from(target.height)) != size {
                return None;
            }
            redraw(image)?
        }
    };
    let (_, image) = Option::insert(slot, (device, next));
    Some(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_size_or_device_leaves_no_export() {
        let mut slot = MixedImage::default();
        for size in [(0, 1), (3841, 2160), (800, 600)] {
            assert!(slot.draw(0, size, &[], None).is_none());
            assert!(slot.0.is_none());
        }
    }

    #[test]
    fn mismatches_and_failed_redraws_retire_the_slot() {
        // Use the real layout as a stand-in for a hardware surface.
        let size = (800, 600);
        let mut slot = None;
        for (device, extent) in [(7, size), (6, (801, 600)), (6, (800, 601))] {
            assert!(update(&mut slot, 6, size, |s| *s, Some, |_| None).is_some());
            assert!(update(&mut slot, device, extent, |s| *s, Some, Some).is_none());
            assert!(slot.is_none());
        }
        assert!(update(&mut slot, 6, size, |s| *s, Some, |_| None).is_some());
        assert!(update(&mut slot, 6, size, |s| *s, |_| None, Some).is_some());
        assert!(update(&mut slot, 6, size, |s| *s, Some, |_| None).is_none());
        assert!(slot.is_none());
    }

    #[test]
    fn both_allocations_must_fit_before_offering_an_image() {
        assert!(MixedImage::supports((3840, 2160)));
        // Output padding alone would cross the limit.
        assert!(!MixedImage::supports((3841, 2160)));
        // The output fits exactly but there is no space for the ramps.
        assert!(!MixedImage::supports((8192, 1024)));
        assert!(!MixedImage::supports((usize::MAX, 1)));
        assert!(!MixedImage::supports((0, 1)));
    }
}
