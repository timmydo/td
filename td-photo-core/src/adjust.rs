//! Quantization shared by adjustment controls and keyboard nudges.
use crate::library::{self, Key};
/// The coarse exposure step, a third of a stop in hundredths.
pub const EXPOSURE_STEP: i32 = 33;
/// The fine exposure step, a tenth of a stop in hundredths.
pub const EXPOSURE_FINE: i32 = 10;
/// The contrast step, a tenth in hundredths: `2^0.1` the tone's
/// steepness.
pub const CONTRAST_STEP: i32 = 10;
/// The shadows step, a twentieth in hundredths: the pane's slider step.
pub const SHADOWS_STEP: i32 = 5;
/// The clarity step, a twentieth in hundredths, as the shadows'.
pub const CLARITY_STEP: i32 = 5;
/// The lighting step, a twentieth in hundredths, as the clarity's.
pub const LIGHTING_STEP: i32 = 5;
/// The look intensity step, a tenth of the look in hundredths.
pub const LOOK_INTENSITY_STEP: i32 = 10;

/// The exposure slider's steps: a tenth of a stop each over the range,
/// so value 0 is `-MAX_EXPOSURE`, 50 is zero and 100 is `MAX_EXPOSURE`.
pub const EXPOSURE_STEPS: usize = 100;
const _: () = assert!(library::MAX_EXPOSURE == 5 * EXPOSURE_STEPS as i32);

/// The slider's value for an exposure in hundredths of a stop.
pub fn exposure_value(hundredths: i32) -> usize {
    let offset = (hundredths.clamp(-library::MAX_EXPOSURE, library::MAX_EXPOSURE)
        + library::MAX_EXPOSURE) as usize;
    (offset + 5) / 10
}

/// The exposure, in hundredths of a stop, at a slider value.
pub fn exposure_at(value: usize) -> i32 {
    (value.min(EXPOSURE_STEPS) as i32) * 10 - library::MAX_EXPOSURE
}

/// The look intensity slider's steps: a twentieth of the look each, so
/// value 0 is none of the look, 20 the whole and 40 twice it, few enough
/// to fit after the looks on their last row where a step a hundredth
/// would not.
pub const INTENSITY_STEPS: usize = 40;
const _: () = assert!(library::MAX_LOOK_INTENSITY == 5 * INTENSITY_STEPS as i32);

/// The intensity slider's value for a look intensity in hundredths.
pub fn intensity_step(hundredths: i32) -> usize {
    (hundredths.clamp(0, library::MAX_LOOK_INTENSITY) as usize + 2) / 5
}

/// The look intensity, in hundredths, at an intensity slider value.
pub fn intensity_at(value: usize) -> i32 {
    (value.min(INTENSITY_STEPS) as i32) * 5
}

/// The pane's labelled slider rows, in order: each one's name and the
/// develop key it sets, a signed value in hundredths within 1.00.
pub const ADJUSTS: &[(&str, Key)] = &[
    ("Contrast", Key::Contrast),
    ("Highlights", Key::Highlights),
    ("Shadows", Key::Shadows),
    ("Whites", Key::Whites),
    ("Blacks", Key::Blacks),
    ("Clarity", Key::Clarity),
    ("Lighting", Key::Lighting),
];

/// The labelled sliders' steps: a fortieth of the way from -1.00 to 1.00
/// each (0.05), zero in the middle.
pub const ADJUST_STEPS: usize = 40;
const _: () = assert!(library::MAX_CONTRAST == 5 * (ADJUST_STEPS / 2) as i32);
const _: () = assert!(library::MAX_TONE == library::MAX_CONTRAST);
// `s` and `S` land on the shadows row's steps, `k` and `K` on the
// clarity's, `i` and `I` on the lighting's.
const _: () = assert!(library::MAX_TONE == SHADOWS_STEP * (ADJUST_STEPS / 2) as i32);
const _: () = assert!(library::MAX_CLARITY == CLARITY_STEP * (ADJUST_STEPS / 2) as i32);
const _: () = assert!(library::MAX_LIGHTING == LIGHTING_STEP * (ADJUST_STEPS / 2) as i32);
const _: () = assert!(library::MAX_CLARITY == library::MAX_CONTRAST);

/// A labelled slider's value for a signed value in hundredths, the
/// nearest step.
pub fn adjust_step(hundredths: i32) -> usize {
    (hundredths.clamp(-100, 100) + 100 + 2) as usize / 5
}

/// The signed value, in hundredths, at a labelled slider's value.
pub fn adjust_at(value: usize) -> i32 {
    (value.min(ADJUST_STEPS) as i32) * 5 - 100
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_step_round_trips_and_extremes_clamp() {
        for step in 0..=EXPOSURE_STEPS {
            assert_eq!(exposure_value(exposure_at(step)), step);
        }
        for step in 0..=ADJUST_STEPS {
            assert_eq!(adjust_step(adjust_at(step)), step);
        }
        for step in 0..=INTENSITY_STEPS {
            assert_eq!(intensity_step(intensity_at(step)), step);
        }
        assert_eq!(adjust_at(usize::MAX), 100);
        assert_eq!(exposure_value(i32::MIN), 0);
        assert_eq!(intensity_step(i32::MAX), INTENSITY_STEPS);
    }
}
