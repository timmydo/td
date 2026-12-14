//! Retained XRGB pixels and the last frame that changed each row.

use crate::{Changed, Surface};
use core::ops::Range;
use td_alloc::{reserve_vec_exact, resize_in, Reservations};
use td_font::prose::GeometryError;
use td_std::vec::Vec;

#[derive(Default)]
pub struct Repaint {
    pixels: Vec<u8>,
    extent: Option<(usize, usize)>,
    frame: u64,
    rows: Vec<u64>,
}

#[derive(Debug)]
pub enum PaintError<E> {
    Surface(GeometryError),
    FrameCount,
    Storage,
    Paint(E),
}

/// A complete frame and the damage since the immediately preceding paint.
pub struct Painted<'a> {
    pub frame: u64,
    pub pixels: &'a [u8],
    pub bands: Option<Vec<Range<usize>>>,
    rows: &'a [u64],
    stride: usize,
}

/// A malformed raster is rejected before any writes. A sink error
/// may have left a prefix in the backing store.
#[derive(Debug, Eq, PartialEq)]
pub enum UpdateError<E> {
    Raster,
    Write(E),
}

impl Painted<'_> {
    /// Supply tight four-byte pixel runs at their byte offsets. The
    /// backing store must forget its frame after any failed update.
    pub fn write_stale<E>(
        &self,
        held: Option<u64>,
        mut write: impl FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), UpdateError<E>> {
        if self.pixels.len() != self.rows.len() * self.stride {
            return Err(UpdateError::Raster);
        }
        for run in self.stale_rows(held) {
            let offset = run.start * self.stride;
            let bytes = self
                .pixels
                .get(offset..run.end * self.stride)
                .ok_or(UpdateError::Raster)?;
            write(offset as u64, bytes).map_err(UpdateError::Write)?;
        }
        Ok(())
    }

    /// Maximal runs to update in a buffer holding an older frame from
    /// this raster. A fresh buffer needs every row.
    pub fn stale_rows(&self, held: Option<u64>) -> impl Iterator<Item = Range<usize>> + '_ {
        let mut rows = self.rows.iter().enumerate().peekable();
        let stale = move |changed: &u64| held.is_none_or(|frame| *changed > frame);
        core::iter::from_fn(move || {
            let (start, _) = rows.find(|(_, changed)| stale(changed))?;
            while rows.next_if(|(_, changed)| stale(changed)).is_some() {}
            Some(start..rows.peek().map_or(self.rows.len(), |(end, _)| *end))
        })
    }
}

impl Repaint {
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// A failed presentation requires a full paint next time.
    pub fn invalidate(&mut self) {
        self.extent = None;
    }

    /// Clear even the tail left by a previous, larger extent.
    pub fn scrub(&mut self) {
        self.invalidate();
        self.pixels.fill(0);
        for byte in self.pixels.spare_capacity_mut() {
            byte.write(0);
        }
        core::hint::black_box(self.pixels.as_mut_slice());
        core::hint::black_box(self.pixels.spare_capacity_mut());
    }

    /// Admit both buffers before changing the retained pixels. When
    /// `held` is false the callback must paint every pixel. A callback
    /// error invalidates the frame even if the extent is unchanged.
    pub fn paint_in<E>(
        &mut self,
        admission: &dyn Reservations,
        surface: Surface,
        paint: impl FnOnce(&mut [u8], bool) -> Result<Changed, E>,
    ) -> Result<Painted<'_>, PaintError<E>> {
        surface.check().map_err(PaintError::Surface)?;
        let extent = (surface.width, surface.height);
        let frame = self.frame.checked_add(1).ok_or(PaintError::FrameCount)?;
        let growth = surface.height.saturating_sub(self.rows.len());
        reserve_vec_exact(admission, &mut self.rows, growth).map_err(|_| PaintError::Storage)?;
        resize_in(
            admission,
            &mut self.pixels,
            surface.width * surface.height * 4,
            0,
        )
        .map_err(|_| PaintError::Storage)?;
        let held = self.extent.take() == Some(extent);
        let bands = paint(&mut self.pixels, held)
            .map_err(PaintError::Paint)?
            .into_bands(surface.height, held);
        if let Some(bands) = &bands {
            for band in bands {
                if let Some(rows) = self.rows.get_mut(band.start..band.end) {
                    rows.fill(frame);
                }
            }
        } else {
            self.rows.clear();
            resize_in(admission, &mut self.rows, surface.height, frame)
                .map_err(|_| PaintError::Storage)?;
        }
        self.frame = frame;
        self.extent = Some(extent);
        Ok(Painted {
            frame,
            bands,
            pixels: &self.pixels,
            rows: &self.rows,
            stride: surface.width * 4,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    fn surface(height: usize) -> Surface {
        Surface::new(3, height, Default::default()).unwrap()
    }

    #[test]
    fn byte_runs_use_the_original_stride_and_stop_at_the_first_failure() {
        let mut raster = Repaint::default();
        let budget = Alloc::new(2);
        let frame = raster
            .paint_in(&budget, surface(8), |_, _| Ok::<_, ()>(Changed::All))
            .unwrap()
            .frame;
        let mut painted = raster
            .paint_in(&budget, surface(8), |_, _| {
                Ok::<_, ()>(Changed::Rows(vec![1..3, 4..5, 7..8]))
            })
            .unwrap();
        let mut seen = Vec::new();
        let result = painted.write_stale(Some(frame), |offset, bytes| {
            seen.push((offset, bytes.len()));
            if offset == 48 {
                Err("full")
            } else {
                Ok(())
            }
        });
        assert_eq!(result, Err(UpdateError::Write("full")));
        assert_eq!(seen, [(12, 24), (48, 12)]);
        seen.clear();
        painted
            .write_stale(None, |offset, bytes| {
                seen.push((offset, bytes.len()));
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(seen, [(0, 96)]);
        painted.pixels = &[];
        assert_eq!(
            painted.write_stale(None, |_, _| Err("unexpected write")),
            Err(UpdateError::Raster)
        );
    }

    #[test]
    fn writes_cover_every_change_since_the_buffer_was_last_used() {
        let mut raster = Repaint::default();
        let budget = Alloc::new(2);
        let first = raster
            .paint_in(&budget, surface(10), |_, held| {
                assert!(!held);
                Ok::<_, ()>(Changed::Rows(Vec::new()))
            })
            .unwrap();
        assert!(first.bands.is_none());
        assert_eq!(first.stale_rows(None).next(), Some(0..10));
        let first = first.frame;
        let second = raster
            .paint_in(&budget, surface(10), |_, held| {
                assert!(held);
                Ok::<_, ()>(Changed::Rows(vec![1..3, 5..6]))
            })
            .unwrap()
            .frame;
        let third = raster
            .paint_in(&budget, surface(10), |_, held| {
                assert!(held);
                Ok::<_, ()>(Changed::Rows(vec![3..5, 9..11]))
            })
            .unwrap();
        assert!(third.stale_rows(Some(first)).eq([1..6, 9..10]));
        assert!(third.stale_rows(Some(second)).eq([3..5, 9..10]));
        assert!(third.stale_rows(Some(third.frame)).next().is_none());
        assert!(third.stale_rows(None).eq(core::iter::once(0..10)));
    }

    #[test]
    fn both_reservations_precede_paint_and_a_failed_callback_invalidates() {
        let mut raster = Repaint::default();
        let no = Alloc::new(0);
        raster
            .paint_in(&Alloc::new(2), surface(1), |pixels, _| {
                pixels.fill(9);
                Ok::<_, ()>(Changed::All)
            })
            .unwrap();
        for attempts in [0, 1] {
            assert!(matches!(
                raster.paint_in(&Alloc::new(attempts), surface(10), |_, _| Err(())),
                Err(PaintError::Storage)
            ));
            assert_eq!(raster.pixels(), &[9; 12]);
        }
        assert!(matches!(
            raster.paint_in(&no, surface(1), |pixels, held| {
                assert!(held);
                pixels.fill(7);
                Err("partial")
            }),
            Err(PaintError::Paint("partial"))
        ));
        let next = raster
            .paint_in(&no, surface(1), |_, held| {
                assert!(!held);
                Ok::<_, ()>(Changed::Rows(Vec::new()))
            })
            .unwrap();
        assert!(next.bands.is_none());
        assert_eq!(next.frame, 2);
        raster.scrub();
        assert_eq!(raster.pixels(), &[0; 12]);
        assert!(raster.extent.is_none());
    }
}
