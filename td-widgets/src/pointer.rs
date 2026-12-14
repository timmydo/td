//! Bounded pointer decoding, axis frames and completed-click pairing.

use crate::wire::{Cursor, Message};
pub use td_draw::pointer::{DoubleClick, Event, Wheel};
use td_std::string::String;

pub const CURSOR_WIDTH: usize = 16;
pub const CURSOR_HEIGHT: usize = 24;

/// The pointer image: a 16x24 ARGB8888 arrow in the palette's ink and a
/// paper-white fill, transparent elsewhere.
pub fn cursor_pixels() -> [u8; CURSOR_WIDTH * CURSOR_HEIGHT * 4] {
    let rows: &[&str] = &[
        "#",
        "##",
        "#+#",
        "#++#",
        "#+++#",
        "#++++#",
        "#+++++#",
        "#++++++#",
        "#+++++++#",
        "#++++++++#",
        "#+++++++++#",
        "#++++++++++#",
        "#+++++++#####",
        "#++++#++#",
        "#+++# #++#",
        "#++#  #++#",
        "#+#    #++#",
        "##     #++#",
        "#      ####",
        "",
        "",
        "",
        "",
        "",
    ];
    let mut pixels = [0; CURSOR_WIDTH * CURSOR_HEIGHT * 4];
    for (row, output) in rows
        .iter()
        .zip(pixels.as_chunks_mut::<{ CURSOR_WIDTH * 4 }>().0)
    {
        for (cell, pixel) in row.bytes().zip(output.as_chunks_mut::<4>().0) {
            let value: u32 = match cell {
                b'#' => 0xff48453f,
                b'+' => 0xfff0eadf,
                _ => 0,
            };
            pixel.copy_from_slice(&value.to_le_bytes());
        }
    }
    pixels
}

pub fn decode(message: &Message) -> Result<Event, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    decode_in(&admission, message)
}

/// Drain retired pointers after validating the complete event. Only a
/// live pointer on the window surface can change the cursor serial.
pub fn route_in(
    admission: &(dyn td_alloc::Reservations + Sync),
    message: &Message,
    live: Option<u32>,
    enter: &mut Option<u32>,
) -> Result<Option<Event>, String> {
    let event = decode_in(admission, message)?;
    if live != Some(message.object) {
        return Ok(None);
    }
    match event {
        Event::Enter {
            serial, surface, ..
        } => {
            if surface != crate::client::SURFACE {
                return Err(
                    td_alloc::string_in(admission, "pointer enter for unknown surface")
                        .unwrap_or_default(),
                );
            }
            *enter = Some(serial);
        }
        Event::Leave(surface) => {
            if surface != crate::client::SURFACE {
                return Err(
                    td_alloc::string_in(admission, "pointer leave for unknown surface")
                        .unwrap_or_default(),
                );
            }
            *enter = None;
        }
        _ => {}
    }
    Ok(Some(event))
}

fn decode_in(
    admission: &(dyn td_alloc::Reservations + Sync),
    message: &Message,
) -> Result<Event, String> {
    let diagnostic = |text| td_alloc::string_in(admission, text).unwrap_or_default();
    let axis = |value: u32| {
        if value <= 1 {
            Ok(value as usize)
        } else {
            Err(diagnostic("invalid pointer axis"))
        }
    };
    let mut c = Cursor::new_in(admission, &message.payload);
    let event = match message.opcode {
        0 => Event::Enter {
            serial: c.u32()?,
            surface: c.u32()?,
            x: c.i32()?,
            y: c.i32()?,
        },
        1 => {
            c.u32()?;
            Event::Leave(c.u32()?)
        }
        2 => {
            c.u32()?;
            Event::Motion(c.i32()?, c.i32()?)
        }
        3 => {
            let serial = c.u32()?;
            c.u32()?;
            let button = c.u32()?;
            let pressed = match c.u32()? {
                0 => false,
                1 => true,
                _ => return Err(diagnostic("invalid pointer button state")),
            };
            Event::Button {
                serial,
                button,
                pressed,
            }
        }
        4 => {
            c.u32()?;
            Event::Axis(axis(c.u32()?)?, c.i32()?)
        }
        5 => Event::Frame,
        6 => {
            let source = c.u32()?;
            if source > 3 {
                return Err(diagnostic("invalid pointer axis source"));
            }
            Event::Source(source)
        }
        7 => {
            c.u32()?;
            Event::Stop(axis(c.u32()?)?)
        }
        8 => Event::Discrete(axis(c.u32()?)?, c.i32()?),
        _ => return Err(diagnostic("unknown pointer event")),
    };
    c.finish()?;
    Ok(event)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn message(opcode: u16, words: &[u32]) -> Message {
        Message {
            object: 17,
            opcode,
            payload: words.iter().flat_map(|v| v.to_ne_bytes()).collect(),
        }
    }

    #[test]
    fn only_complete_live_transitions_change_the_cursor_serial() {
        let none = td_alloc::Alloc::new(0);
        let mut serial = Some(42);
        for event in [message(0, &[9, 0, 0, 0]), message(1, &[10, 0])] {
            assert_eq!(
                route_in(&none, &event, Some(17), &mut serial),
                Err(String::new())
            );
            assert_eq!(route_in(&none, &event, Some(18), &mut serial), Ok(None));
        }
        let surface = crate::client::SURFACE;
        for bad in [
            message(0, &[9, surface, 0]),
            message(1, &[10, surface, 0]),
            message(4, &[1, 2, 3]),
        ] {
            for live in [Some(17), None] {
                assert_eq!(route_in(&none, &bad, live, &mut serial), Err(String::new()));
            }
        }
        assert_eq!(serial, Some(42));
        let enter = message(0, &[9, surface, 0, 0]);
        let leave = message(1, &[10, surface]);
        assert_eq!(
            route_in(&none, &enter, Some(17), &mut serial),
            Ok(Some(decode(&enter).unwrap()))
        );
        assert_eq!(route_in(&none, &leave, None, &mut serial), Ok(None));
        assert_eq!(serial, Some(9));
        assert_eq!(
            route_in(&none, &leave, Some(17), &mut serial),
            Ok(Some(Event::Leave(surface)))
        );
        assert_eq!(serial, None);
    }

    #[test]
    fn all_schemas_are_exact_and_unknown_values_are_refused() {
        for (opcode, words) in [
            (0, vec![1, 7, (-1i32) as u32, i32::MIN as u32]),
            (1, vec![1, 7]),
            (2, vec![0, 1, 2]),
            (3, vec![0, 0, 0x110, 1]),
            (4, vec![0, 1, 256]),
            (5, vec![]),
            (6, vec![3]),
            (7, vec![0, 0]),
            (8, vec![1, (-1i32) as u32]),
        ] {
            let m = message(opcode, &words);
            assert!(decode(&m).is_ok());
            for size in 0..m.payload.len() {
                let mut short = message(opcode, &words);
                short.payload.truncate(size);
                assert!(decode(&short).is_err());
            }
            let mut long = m;
            long.payload.push(0);
            assert!(decode(&long).is_err());
        }
        for m in [
            message(9, &[]),
            message(3, &[0, 0, 0x111, 2]),
            message(4, &[0, 2, 0]),
            message(6, &[4]),
            message(7, &[0, 2]),
            message(8, &[2, 0]),
        ] {
            assert!(decode(&m).is_err());
        }
        assert_eq!(
            decode(&message(0, &[1, 7, u32::MAX, i32::MIN as u32])).unwrap(),
            Event::Enter {
                serial: 1,
                surface: 7,
                x: -1,
                y: i32::MIN
            }
        );
    }

    #[test]
    fn discrete_and_diagonal_frames_never_double_count_distance() {
        let mut wheel = Wheel::default();
        wheel.update(Event::Discrete(0, 2)).unwrap();
        wheel.update(Event::Axis(0, 30000)).unwrap();
        wheel.update(Event::Source(0)).unwrap();
        wheel.update(Event::Discrete(1, -1)).unwrap();
        wheel.update(Event::Axis(1, -30000)).unwrap();
        assert_eq!(wheel.frame(), (6, -3));
        assert_eq!(wheel.frame(), (0, 0));
    }

    #[test]
    fn smooth_frames_carry_signed_fractions_and_stop_or_source_resets_them() {
        let mut wheel = Wheel::default();
        for _ in 0..3 {
            wheel.update(Event::Axis(0, 4 * 256)).unwrap();
            wheel.update(Event::Axis(1, -2 * 256)).unwrap();
            assert_eq!(wheel.frame(), (0, 0));
        }
        wheel.update(Event::Axis(0, 4 * 256)).unwrap();
        wheel.update(Event::Axis(1, -2 * 256)).unwrap();
        assert_eq!(wheel.frame(), (1, -1));
        wheel.update(Event::Axis(0, 15 * 256)).unwrap();
        wheel.update(Event::Stop(0)).unwrap();
        assert_eq!(wheel.frame(), (0, 0));
        wheel.update(Event::Axis(0, 256)).unwrap();
        assert_eq!(wheel.frame(), (0, 0));
        wheel.update(Event::Axis(0, 14 * 256)).unwrap();
        assert_eq!(wheel.frame(), (0, 0));
        wheel.update(Event::Source(1)).unwrap();
        wheel.update(Event::Axis(0, 256)).unwrap();
        assert_eq!(wheel.frame(), (0, 0));
    }

    #[test]
    fn frame_work_is_bounded_and_extreme_deltas_are_clamped_without_overflow() {
        let mut wheel = Wheel::default();
        for _ in 0..256 {
            wheel.update(Event::Axis(0, i32::MAX)).unwrap();
        }
        assert!(wheel.update(Event::Axis(0, 1)).is_err());
        assert_eq!(wheel.frame(), (16_777_216, 0));
        wheel.update(Event::Discrete(1, i32::MIN)).unwrap();
        assert_eq!(wheel.frame(), (0, -16_777_216));
    }

    #[test]
    fn zero_discrete_step_does_not_hide_smooth_motion_or_its_fraction() {
        let mut wheel = Wheel::default();
        wheel.update(Event::Axis(0, 8 * 256)).unwrap();
        assert_eq!(wheel.frame(), (0, 0));
        wheel.update(Event::Discrete(0, 0)).unwrap();
        wheel.update(Event::Axis(0, 8 * 256)).unwrap();
        assert_eq!(wheel.frame(), (1, 0));
    }

    #[test]
    fn completed_pairs_require_identity_time_and_position_and_are_consumed() {
        let mut clicks = DoubleClick::default();
        assert!(!clicks.completed(1, 100, 10, 20));
        assert!(clicks.completed(1, 200, 11, 21));
        assert!(!clicks.completed(1, 300, 11, 21));
        assert!(!clicks.completed(2, 400, 11, 21));
        assert!(!clicks.completed(2, 500_000_401, 11, 21));
        assert!(!clicks.completed(2, 400, 11, 21));
        assert!(!clicks.completed(2, 500, i64::MIN, i64::MAX));
        clicks.cancel();
        assert!(!clicks.completed(2, 600, i64::MIN, i64::MAX));
    }
}
