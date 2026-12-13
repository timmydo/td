//! Pointer gestures over caller-supplied surface coordinates and time.

use td_font::prose::{CELL_HEIGHT, CELL_WIDTH};
use td_std::string::String;

/// Pairs completed semantic clicks using caller-supplied monotonic time.
#[derive(Clone, Copy, Debug)]
pub struct DoubleClick<I> {
    previous: Option<(I, u64, i64, i64)>,
}
impl<I> Default for DoubleClick<I> {
    fn default() -> Self {
        Self { previous: None }
    }
}
impl<I: Copy + Eq> DoubleClick<I> {
    pub fn cancel(&mut self) {
        self.previous = None;
    }
    pub fn completed(&mut self, id: I, now_ns: u64, x: i64, y: i64) -> bool {
        let paired = self.previous.is_some_and(|(previous, at, px, py)| {
            previous == id
                && now_ns
                    .checked_sub(at)
                    .is_some_and(|elapsed| elapsed <= 500_000_000)
                && x.abs_diff(px) <= 4
                && y.abs_diff(py) <= 4
        });
        self.previous = if paired {
            None
        } else {
            Some((id, now_ns, x, y))
        };
        paired
    }
}

/// A decoded pointer event. Axis zero is vertical and axis one horizontal.
/// Smooth distances are signed 24.8 values in surface coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Enter {
        serial: u32,
        surface: u32,
        x: i32,
        y: i32,
    },
    Leave(u32),
    Motion(i32, i32),
    Button {
        serial: u32,
        button: u32,
        pressed: bool,
    },
    Axis(usize, i32),
    Frame,
    Source(u32),
    Stop(usize),
    Discrete(usize, i32),
}

#[derive(Clone, Copy, Debug, Default)]
struct Axis {
    distance: i64,
    steps: Option<i64>,
    remainder: i64,
    stop: bool,
}

#[derive(Debug, Default)]
pub struct Wheel {
    axes: [Axis; 2],
    source: Option<u32>,
    events: usize,
}

impl Wheel {
    /// Like [Self::try_update], with an owned diagnostic. If its storage
    /// is refused, the error string is empty.
    pub fn update(&mut self, event: Event) -> Result<(), String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        self.update_in(event, &admission)
    }

    fn update_in(
        &mut self,
        event: Event,
        admission: &dyn td_alloc::Reservations,
    ) -> Result<(), String> {
        self.try_update(event)
            .map_err(|reason| td_alloc::string_in(admission, reason).unwrap_or_default())
    }

    /// Accumulate a decoded axis event without allocating. Even rejected
    /// events count toward the frame's work limit until [Self::frame].
    pub fn try_update(&mut self, event: Event) -> Result<(), &'static str> {
        if self.events >= 256 {
            return Err("pointer axis frame budget");
        }
        self.events += 1;
        match event {
            Event::Source(source) => {
                if self.source != Some(source) {
                    for a in &mut self.axes {
                        a.remainder = 0;
                    }
                    self.source = Some(source);
                }
            }
            Event::Axis(index, value) | Event::Discrete(index, value) => {
                let a = self.axes.get_mut(index).ok_or("pointer axis index")?;
                if matches!(event, Event::Axis(..)) {
                    a.distance += i64::from(value);
                } else if value != 0 {
                    a.steps = Some(a.steps.unwrap_or(0) + i64::from(value));
                }
            }
            Event::Stop(index) => self.axes.get_mut(index).ok_or("pointer axis index")?.stop = true,
            _ => return Err("non-axis event in pointer wheel"),
        }
        Ok(())
    }

    pub fn frame(&mut self) -> (isize, isize) {
        let mut result = [0; 2];
        for ((axis, unit), output) in self
            .axes
            .iter_mut()
            // Native presentation currently has one surface unit per font
            // pixel (scale 1); keep smooth distances tied to cell metrics.
            .zip([CELL_HEIGHT as i64 * 256, CELL_WIDTH as i64 * 256])
            .zip(&mut result)
        {
            let delta = if let Some(steps) = axis.steps {
                axis.remainder = 0;
                steps * 3
            } else {
                let distance = axis.distance + axis.remainder;
                axis.remainder = distance % unit;
                distance / unit
            };
            *output = delta.clamp(-16_777_216, 16_777_216) as isize;
            axis.distance = 0;
            axis.steps = None;
            if axis.stop {
                axis.remainder = 0;
            }
            axis.stop = false;
        }
        self.events = 0;
        let [rows, columns] = result;
        (rows, columns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_events_use_the_same_budget_and_never_lose_pending_motion() {
        let mut wheel = Wheel::default();
        let deny = td_alloc::Alloc::new(0);
        assert_eq!(wheel.update_in(Event::Discrete(1, -1), &deny), Ok(()));
        assert_eq!(wheel.update_in(Event::Frame, &deny), Err(String::new()));
        let one = td_alloc::Alloc::new(1);
        assert_eq!(
            wheel.update_in(Event::Frame, &one),
            Err(String::from("non-axis event in pointer wheel"))
        );
        for event in [
            Event::Stop(2),
            Event::Axis(usize::MAX, 1),
            Event::Discrete(2, 1),
        ] {
            assert_eq!(wheel.try_update(event), Err("pointer axis index"));
        }
        for _ in 6..256 {
            assert_eq!(
                wheel.try_update(Event::Frame),
                Err("non-axis event in pointer wheel")
            );
        }
        assert_eq!(
            wheel.try_update(Event::Discrete(0, 1)),
            Err("pointer axis frame budget")
        );
        assert_eq!(wheel.frame(), (0, -3));
        assert_eq!(wheel.try_update(Event::Discrete(0, 1)), Ok(()));
        assert_eq!(wheel.frame(), (3, 0));
    }

    #[test]
    fn inclusive_pair_limits_hold_near_the_clock_and_coordinate_bounds() {
        let mut clicks = DoubleClick::default();
        assert!(!clicks.completed(1, u64::MAX - 500_000_000, i64::MIN, i64::MAX));
        assert!(clicks.completed(1, u64::MAX, i64::MIN + 4, i64::MAX - 4));
        assert!(!clicks.completed(1, 0, 0, 0));
        assert!(!clicks.completed(1, 1, 5, 0));
        assert!(!clicks.completed(1, 2, 5, -5));
        assert!(clicks.completed(1, 3, 5, -5));
    }
}
