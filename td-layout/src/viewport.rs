//! Project CSS geometry into the scrolled pane's device pixels.

use td_font::prose::Scale;
use td_pixels::Rect;

fn bounded(value: i128) -> i64 {
    value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Page magnification, independent of the window's integer surface scale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Zoom(u8);

impl Default for Zoom {
    fn default() -> Self {
        Self::NORMAL
    }
}

impl Zoom {
    pub const NORMAL: Self = Self(100);

    pub fn new(percent: u8) -> Option<Self> {
        (50..=200).contains(&percent).then_some(Self(percent))
    }

    pub fn percent(self) -> u8 {
        self.0
    }

    /// Multiply before dividing so exact comparisons against a parsed
    /// CSS resolution make the same rounding decision.
    pub fn density(self, scale: i64) -> f64 {
        (scale as f64 * f64::from(self.0)) / 100.0
    }
}

/// The page's pane in the window: its rectangle, the inset each side and
/// the scale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pane {
    pub rect: Rect,
    pub inset: i64,
    pub scale: i64,
    pub zoom: Zoom,
    /// A body line, in device pixels: what `Up` and `Down` scroll.
    pub line: i64,
}

impl Pane {
    pub fn density(&self) -> f64 {
        self.zoom.density(self.scale.max(1))
    }
    /// Project the page origin after scrolling, in device pixels.
    pub fn frame(&self, scroll_x: i64, scroll_y: i64) -> Frame {
        let origin = bounded(i128::from(self.rect.x) + i128::from(self.inset));
        Frame {
            pane: self.rect,
            x: bounded(i128::from(origin) - i128::from(scroll_x)),
            y: self.rect.y.saturating_sub(scroll_y),
            scale: self.scale,
            zoom: self.zoom,
            fixed: (origin, self.rect.y),
        }
    }
    /// Furthest horizontal and vertical scroll offsets in device pixels.
    pub fn scroll_limits(&self, overflow: crate::block::Rect, layout_height: f64) -> (i64, i64) {
        let scale = self.density();
        let right = (overflow.x + overflow.width).max(0.0);
        let bottom = (overflow.y + overflow.height).max(layout_height).max(0.0);
        let width = td_math::f64::ceil(right * scale) as i64;
        let height = td_math::f64::ceil(bottom * scale) as i64;
        (
            width.saturating_sub(self.width()).max(0),
            height.saturating_sub(self.height()).max(0),
        )
    }

    /// Visible vertical interval in page CSS pixels at a device scroll offset.
    pub fn visible_y(&self, scroll_y: i64) -> (f64, f64) {
        let scale = self.density();
        let bottom = i128::from(scroll_y) + i128::from(self.height());
        (scroll_y as f64 / scale, bottom as f64 / scale)
    }

    pub fn height(&self) -> i64 {
        i64::from(self.rect.height)
    }
    pub fn width(&self) -> i64 {
        bounded(i128::from(self.rect.width) - 2 * i128::from(self.inset))
    }
}

/// A rectangle in CSS px, held as f32: a clip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clip {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Clip {
    pub const NONE: Self = Self {
        left: f32::NEG_INFINITY,
        top: f32::NEG_INFINITY,
        right: f32::INFINITY,
        bottom: f32::INFINITY,
    };
    pub fn meet(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }
}

/// Where the page lies in the window: its pane, the device pixel the
/// page's origin falls on, and the one it falls on unscrolled, where a
/// fixed box is drawn (td-web/DESIGN.md §10, "Fixed boxes").
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub pane: Rect,
    pub x: i64,
    pub y: i64,
    pub scale: i64,
    pub zoom: Zoom,
    pub fixed: (i64, i64),
}

impl Frame {
    pub fn density(&self) -> f64 {
        self.zoom.density(self.scale.max(1))
    }
    /// A one-CSS-pixel stroke, always visible.
    pub fn stroke(&self) -> u32 {
        (td_math::f64::round(self.density()) as u32).max(1)
    }

    /// The frame a fixed box is drawn in: the page unscrolled.
    pub fn pinned(&self) -> Self {
        Self {
            x: self.fixed.0,
            y: self.fixed.1,
            ..*self
        }
    }
    /// The scroll in CSS px: what a point on the page less a point on a
    /// fixed box is.
    pub fn scroll(&self) -> (f64, f64) {
        let s = self.density();
        (
            self.fixed.0.saturating_sub(self.x) as f64 / s,
            self.fixed.1.saturating_sub(self.y) as f64 / s,
        )
    }
    pub fn x(&self, css: f64) -> i64 {
        self.x
            .saturating_add(td_math::f64::round(css * self.zoom.density(self.scale)) as i64)
    }
    pub fn y(&self, css: f64) -> i64 {
        self.y
            .saturating_add(td_math::f64::round(css * self.zoom.density(self.scale)) as i64)
    }
    /// Project both edges before computing the device width and height.
    pub fn rect(&self, x: f64, y: f64, width: f64, height: f64) -> Option<Rect> {
        let left = self.x(x);
        let top = self.y(y);
        let right = self.x(x + width);
        let bottom = self.y(y + height);
        (right > left && bottom > top).then(|| Rect {
            x: left,
            y: top,
            width: u32::try_from(right.saturating_sub(left)).unwrap_or(u32::MAX),
            height: u32::try_from(bottom.saturating_sub(top)).unwrap_or(u32::MAX),
        })
    }
    /// Intersect with the pane before narrowing a possibly unbounded clip.
    pub fn clip(&self, clip: Clip) -> Option<Rect> {
        if clip == Clip::NONE {
            return Some(self.pane);
        }
        let pane = self.pane;
        let mut left = pane.x;
        let mut top = pane.y;
        let mut right = left.saturating_add(i64::from(pane.width));
        let mut bottom = top.saturating_add(i64::from(pane.height));
        if clip.left.is_finite() {
            left = left.max(self.x(f64::from(clip.left)));
        }
        if clip.top.is_finite() {
            top = top.max(self.y(f64::from(clip.top)));
        }
        if clip.right.is_finite() {
            right = right.min(self.x(f64::from(clip.right)));
        }
        if clip.bottom.is_finite() {
            bottom = bottom.min(self.y(f64::from(clip.bottom)));
        }
        (right > left && bottom > top).then(|| Rect {
            x: left,
            y: top,
            width: (right - left) as u32,
            height: (bottom - top) as u32,
        })
    }

    pub fn surface_scale(&self) -> Scale {
        Scale::new(u8::try_from(self.scale).unwrap_or(1)).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_includes_insets_fractional_overflow_and_the_page_height() {
        let pane = Pane {
            rect: Rect {
                x: 15,
                y: 10,
                width: 100,
                height: 40,
            },
            inset: 4,
            scale: 2,
            zoom: Zoom::NORMAL,
            line: 12,
        };
        let overflow = crate::block::Rect {
            x: -2.0,
            y: 0.0,
            width: 60.25,
            height: 18.0,
        };
        assert_eq!(pane.scroll_limits(overflow, 40.25), (25, 41));
        assert_eq!(pane.visible_y(41), (20.5, 40.5));
        assert_eq!(
            pane.scroll_limits(crate::block::Rect::default(), 1.0),
            (0, 0)
        );
    }

    #[test]
    fn a_clip_bounded_on_one_axis_reaches_the_scrolled_pane() {
        let pane = Pane {
            rect: Rect {
                x: 100,
                y: 30,
                width: 80,
                height: 60,
            },
            inset: 5,
            scale: 2,
            zoom: Zoom::NORMAL,
            line: 20,
        };
        let frame = pane.frame(10, 8);
        assert_eq!((frame.x(0.25), frame.y(-0.25)), (96, 21));
        let columns = Clip {
            left: 10.0,
            right: 30.0,
            ..Clip::NONE
        };
        let rows = Clip {
            top: 6.0,
            bottom: 12.0,
            ..Clip::NONE
        };
        assert_eq!(
            frame.clip(columns),
            Some(Rect {
                x: 115,
                y: 30,
                width: 40,
                height: 60
            })
        );
        assert_eq!(
            frame.clip(rows),
            Some(Rect {
                x: 100,
                y: 34,
                width: 80,
                height: 12
            })
        );
        assert_eq!(
            frame.clip(rows.meet(columns)),
            Some(Rect {
                x: 115,
                y: 34,
                width: 40,
                height: 12
            })
        );
        assert_eq!(frame.clip(Clip::NONE), Some(pane.rect));
        assert_eq!(
            frame.clip(Clip {
                right: 2.0,
                ..Clip::NONE
            }),
            None
        );
    }
}
