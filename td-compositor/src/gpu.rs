//! Per-output compute bookkeeping. No GPU device or KMS access.
use crate::buffer::DamageRegion;
use crate::output::Damage;
use td_gpu::frames::Slot;
use td_gpu::scene::Rect;

/// Keep one per pair of private slots. Recreate on a mode change.
pub struct Repairs {
    width: u16,
    height: u16,
    first: Option<DamageRegion>,
    second: Option<DamageRegion>,
}

impl Repairs {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            first: None,
            second: None,
        }
    }

    fn owed(&mut self, slot: Slot) -> &mut Option<DamageRegion> {
        match slot {
            Slot::First => &mut self.first,
            Slot::Second => &mut self.second,
        }
    }

    /// Include changes shown by the CPU and changes while work is in flight.
    pub fn record(&mut self, damage: Damage) {
        let region = match damage {
            Damage::Region(r) => Some(r.clipped(self.width.into(), self.height.into())),
            Damage::Unknown | Damage::Whole | Damage::StatusBar => None,
        };
        for slot in [&mut self.first, &mut self.second] {
            DamageRegion::accrue(slot, region.as_ref());
        }
    }

    pub fn invalidate(&mut self, slot: Slot) {
        *self.owed(slot) = None;
    }

    pub fn invalidate_all(&mut self) {
        self.first = None;
        self.second = None;
    }

    /// Clear only the changes handed off by a successful submission.
    /// A failed sender can have touched storage. Repaint the slot fully.
    /// Polling never clears damage accumulated since this call.
    pub fn submit<T, E>(
        &mut self,
        slot: Slot,
        send: impl FnOnce(Rect) -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        let (width, height) = (self.width, self.height);
        if width == 0 || height == 0 {
            return None;
        }
        let owed = self.owed(slot);
        let area = match owed {
            None => Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            Some(region) => {
                let bounds = region
                    .rects()
                    .iter()
                    .copied()
                    .reduce(|a, b| a.bounding(&b))?;
                // Only rectangles clipped to the u16 output entered the region.
                Rect {
                    x: bounds.x0 as i32,
                    y: bounds.y0 as i32,
                    width: (bounds.x1 - bounds.x0) as u16,
                    height: (bounds.y1 - bounds.y0) as u16,
                }
            }
        };
        let sent = send(area);
        *owed = sent.is_ok().then(DamageRegion::default);
        Some(sent)
    }

    /// Trusted CPU drawing dirties only the slot it lands on.
    pub fn drawn(&mut self, slot: Slot, region: &DamageRegion) {
        let region = region.clipped(self.width.into(), self.height.into());
        DamageRegion::accrue(self.owed(slot), Some(&region));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::buffer::DamageRect;
    use Slot::{First, Second};

    fn paint(x: i32, y: i32) -> DamageRegion {
        let mut r = DamageRegion::default();
        r.add(DamageRect::from_request(x, y, 4, 4));
        r
    }
    fn next(r: &mut Repairs, slot: Slot) -> Option<Rect> {
        r.submit(slot, Ok::<_, ()>).map(Result::unwrap)
    }
    const ALL: Option<Rect> = Some(Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 32,
    });
    #[test]
    fn repairs_include_fallback_and_changes_while_the_other_slot_is_busy() {
        let mut r = Repairs::new(64, 32);
        assert_eq!(next(&mut r, First), ALL);
        r.record(Damage::Region(paint(-2, 1)));
        assert_eq!(next(&mut r, Second), ALL);
        r.record(Damage::Region(paint(62, 25)));
        r.record(Damage::Region(paint(61, 24)));
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 0,
                y: 1,
                width: 64,
                height: 28
            })
        );
        r.drawn(First, &paint(5, 5));
        assert_eq!(
            next(&mut r, Second),
            Some(Rect {
                x: 61,
                y: 24,
                width: 3,
                height: 5
            })
        );
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 5,
                y: 5,
                width: 4,
                height: 4
            })
        );
        r.record(Damage::Region(paint(64, 0)));
        assert_eq!(next(&mut r, First), None);
        assert_eq!(next(&mut r, Second), None);
    }

    #[test]
    fn reset_and_trusted_clipping_respect_empty_and_invalid_slots() {
        for (w, h) in [(0, 32), (64, 0)] {
            assert_eq!(next(&mut Repairs::new(w, h), First), None);
        }
        let mut r = Repairs::new(64, 32);
        assert_eq!(next(&mut r, First), ALL);
        assert_eq!(next(&mut r, Second), ALL);
        r.drawn(First, &paint(63, 31));
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 63,
                y: 31,
                width: 1,
                height: 1
            })
        );
        r.invalidate_all();
        r.drawn(First, &paint(1, 2));
        assert_eq!(next(&mut r, First), ALL);
        assert_eq!(next(&mut r, Second), ALL);
    }

    #[test]
    fn refused_or_lost_work_cannot_clear_repairs() {
        let mut r = Repairs::new(64, 32);
        for damage in [Damage::Whole, Damage::Unknown, Damage::StatusBar] {
            r.record(damage);
            assert_eq!(next(&mut r, First), ALL);
            assert_eq!(next(&mut r, Second), ALL);
            r.record(Damage::Region(paint(2, 3)));
            assert_eq!(r.submit(First, |_| Err::<(), _>(false)), Some(Err(false)));
            r.invalidate(Second);
            assert_eq!(next(&mut r, First), ALL);
            assert_eq!(next(&mut r, Second), ALL);
        }
    }
}
