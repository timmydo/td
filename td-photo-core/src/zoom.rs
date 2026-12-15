//! The zoom ladder and pan arithmetic in oriented image coordinates.
use crate::develop::{CENTRE_UNIT, ZOOM_STEPS};
use core::fmt;

/// The zoom of the develop box: `None` fits the whole image in it (the
/// develop as it was), `Some(percent)` shows the image at that percent of
/// full resolution around a centre. The `state` word: `fit`, or the
/// percent and the centre as `Z@X,Y`.
pub fn zoom_word(zoom: Option<(u32, (u32, u32))>) -> impl fmt::Display {
    fmt::from_fn(move |f| match zoom {
        None => f.write_str("fit"),
        Some((percent, (x, y))) => write!(f, "{percent}@{x},{y}"),
    })
}

/// The centre held where a `box_w` by `box_h` window at `zoom` percent
/// over `extent` lies inside the image: at least half the window from
/// either edge on each axis, so a pan has no dead travel at an edge, and
/// the middle where the window covers the axis. The rule the develop's
/// viewport clamps by too, so a centre outside it names the same window
/// as its clamped one.
pub fn clamped_centre(
    centre: (u32, u32),
    zoom: u32,
    extent: (usize, usize),
    box_w: u32,
    box_h: u32,
) -> (u32, u32) {
    let unit = u128::from(CENTRE_UNIT);
    // Half the window, in units of the axis: the box at `100 / zoom`
    // photosites a pixel, halved, over the extent.
    let margin = |px: u32, extent: usize| {
        let half = u128::from(px) * 50 * unit / (u128::from(zoom).max(1) * (extent as u128).max(1));
        u32::try_from(half.min(unit / 2)).unwrap_or(CENTRE_UNIT / 2)
    };
    let (mx, my) = (margin(box_w, extent.0), margin(box_h, extent.1));
    (
        centre.0.clamp(mx, CENTRE_UNIT - mx),
        centre.1.clamp(my, CENTRE_UNIT - my),
    )
}

/// Which way the zoom ladder is walked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ZoomStep {
    In,
    Out,
}

/// The zoom a `step` in or out from `zoom` lands on, with the fit at
/// `fit` percent: in, the first of `ZOOM_STEPS` past the zoom in force
/// (the fit's percent when fitting); out, the last of them short of it
/// and past the fit, else the fit. The zoom itself when there is no step
/// that way.
pub fn zoom_step(zoom: Option<u32>, fit: u32, step: ZoomStep) -> Option<u32> {
    let now = zoom.unwrap_or(fit);
    match step {
        ZoomStep::In => match ZOOM_STEPS.iter().find(|&&step| step > now) {
            Some(step) => Some(*step),
            None => zoom,
        },
        ZoomStep::Out => ZOOM_STEPS
            .iter()
            .rev()
            .find(|&&step| step < now && step > fit)
            .copied(),
    }
}

/// Apply pointer travel to a centre in image units, before viewport clamping.
pub fn pan(
    centre: (u32, u32),
    travel: (i64, i64),
    zoom: u32,
    extent: (usize, usize),
) -> (u32, u32) {
    let moved = |at: u32, travel: i64, extent: usize| {
        let units = i128::from(travel) * 100 * i128::from(CENTRE_UNIT)
            / (i128::from(zoom.max(1)) * (extent as i128).max(1));
        (i128::from(at) - units).clamp(0, i128::from(CENTRE_UNIT)) as u32
    };
    (
        moved(centre.0, travel.0, extent.0),
        moved(centre.1, travel.1, extent.1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pointer_travel_is_inverted_and_bounded() {
        assert_eq!(
            pan((5000, 5000), (100, -50), 50, (1000, 1000)),
            (3000, 6000)
        );
        assert_eq!(
            pan((5000, 5000), (i64::MAX, i64::MIN), 0, (0, 0)),
            (0, CENTRE_UNIT)
        );
        assert_eq!(
            clamped_centre((0, 0), 2, (usize::MAX, 1), 1, 1),
            (0, CENTRE_UNIT / 2)
        );
    }
}
