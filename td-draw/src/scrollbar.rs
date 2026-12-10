use crate::Rect;
use td_font::prose::Scale;

/// A scrollbar's track and thumb for a viewport of `visible` units over
/// `total`, with the first visible unit at `first`, along one axis.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scrollbar {
    pub track: Rect,
    pub thumb: Rect,
    maximum: usize,
    horizontal: bool,
}

impl Scrollbar {
    /// A viewport of `visible` units over `total` along a track, either
    /// count possibly zero: nothing to scroll is a disabled thumb, never a
    /// division by zero.
    pub fn new(
        track: Rect,
        visible: usize,
        total: usize,
        first: usize,
        scale: Scale,
        horizontal: bool,
    ) -> Self {
        let scale = scale.value();
        let maximum = total.saturating_sub(visible);
        let length = if horizontal {
            track.width
        } else {
            track.height
        };
        let size =
            (u128::from(length) * visible as u128 / total.max(visible).max(1) as u128) as u32;
        // A track shorter than a cell (no consumer lays one out) keeps the
        // travel rule: `scale` pixels stay free when scrolling is possible
        // and the thumb shrinks to fit; on a track no longer than that, the
        // thumb is nothing and the whole track is the travel. Nothing
        // underflows.
        let ceiling = length.saturating_sub(if maximum == 0 { 0 } else { scale as u32 });
        let size = size.max((24 * scale) as u32).min(ceiling);
        let travel = length - size;
        let offset =
            (u128::from(travel) * first.min(maximum) as u128 / maximum.max(1) as u128) as i64;
        let thumb = if horizontal {
            Rect {
                x: track.x.saturating_add(offset),
                width: size,
                ..track
            }
        } else {
            Rect {
                y: track.y.saturating_add(offset),
                height: size,
                ..track
            }
        };
        Self {
            track,
            thumb,
            maximum,
            horizontal,
        }
    }
    pub fn horizontal(self) -> bool {
        self.horizontal
    }
    pub fn coordinate(self, x: i64, y: i64) -> i64 {
        if self.horizontal {
            x
        } else {
            y
        }
    }
    pub fn enabled(self) -> bool {
        self.maximum != 0
    }

    pub fn position_at(self, coordinate: i64, grab: i64, origin: usize) -> usize {
        // The fields are public, so a thumb wider than its track is a
        // caller's edit, not an underflow.
        let travel = if self.horizontal {
            self.track.width.saturating_sub(self.thumb.width)
        } else {
            self.track.height.saturating_sub(self.thumb.height)
        };
        let start = self.coordinate(self.track.x, self.track.y);
        let leading_edge = coordinate.saturating_sub(grab);
        let delta = leading_edge.saturating_sub(self.coordinate(self.thumb.x, self.thumb.y));
        // Anchor to the exact original position: a click/release must not
        // jump by the units lost when the thumb was rounded to pixels.
        if delta == 0 {
            return origin.min(self.maximum);
        }
        if leading_edge <= start {
            return 0;
        }
        if leading_edge >= start.saturating_add(i64::from(travel)) {
            return self.maximum;
        }
        let distance = i128::from(delta) * self.maximum as i128;
        let units = (distance.abs() + i128::from(travel / 2)) / i128::from(travel.max(1));
        (origin as i128 + units * distance.signum()).clamp(0, self.maximum as i128) as usize
    }
}
