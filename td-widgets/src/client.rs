//! Borrowed Wayland keyboard events for display clients.

use crate::wire::{Cursor, Message};
use td_keyboard::{keyboard::Modifiers, repeat::MAX_DOWN};
use td_std::string::String;

#[derive(Debug, Eq, PartialEq)]
pub enum KeyboardMessage<'a> {
    Map(u32, u32),
    Enter(u32, u32, &'a [[u8; 4]]),
    Leave(u32),
    Key(u32, u32, bool),
    Modifiers(Modifiers),
    Timing(i32, i32),
}

/// The complete `wl_keyboard` v5 through v7 event schema.
pub fn keyboard_message<'a>(
    admission: &'a (dyn td_alloc::Reservations + Sync),
    message: &'a Message,
) -> Result<KeyboardMessage<'a>, String> {
    let error = |reason| td_alloc::string_in(admission, reason).unwrap_or_default();
    let mut cursor = Cursor::new_in(admission, &message.payload);
    let event = match message.opcode {
        0 => KeyboardMessage::Map(cursor.u32()?, cursor.u32()?),
        1 => {
            let serial = cursor.u32()?;
            let surface = cursor.u32()?;
            let bytes = cursor.u32()?;
            if bytes % 4 != 0 || bytes as usize / 4 > MAX_DOWN {
                return Err(error("keyboard enter array budget"));
            }
            KeyboardMessage::Enter(serial, surface, cursor.words(bytes as usize / 4)?)
        }
        2 => {
            cursor.u32()?;
            KeyboardMessage::Leave(cursor.u32()?)
        }
        3 => {
            let serial = cursor.u32()?;
            cursor.u32()?; // Server timestamps have an unrelated, wrapping epoch.
            let key = cursor.u32()?;
            let state = cursor.u32()?;
            if state > 1 {
                return Err(error("invalid keyboard state for v5-v7"));
            }
            KeyboardMessage::Key(serial, key, state == 1)
        }
        4 => {
            cursor.u32()?;
            KeyboardMessage::Modifiers(Modifiers {
                depressed: cursor.u32()?,
                latched: cursor.u32()?,
                locked: cursor.u32()?,
                group: cursor.u32()?,
            })
        }
        5 => KeyboardMessage::Timing(cursor.i32()?, cursor.i32()?),
        _ => return Err(error("unknown keyboard event")),
    };
    cursor.finish()?;
    Ok(event)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    fn event(opcode: u16, words: &[u32]) -> Message {
        Message {
            object: 1,
            opcode,
            payload: words.iter().flat_map(|word| word.to_ne_bytes()).collect(),
        }
    }

    #[test]
    fn a_full_enter_snapshot_borrows_the_message_under_zero_allowance() {
        let no = Alloc::new(0);
        let mut words = vec![12, 7, (MAX_DOWN * 4) as u32];
        words.extend(0..MAX_DOWN as u32);
        let message = event(1, &words);
        let keys = keyboard_message(&no, &message).unwrap();
        assert!(matches!(keys, KeyboardMessage::Enter(12,7,keys)
            if keys.len() == MAX_DOWN && keys.as_ptr().cast::<u8>() == message.payload.get(12..).unwrap().as_ptr()));
        assert_eq!(
            keyboard_message(&no, &event(1, &[12, 7, 0])),
            Ok(KeyboardMessage::Enter(12, 7, &[]))
        );
    }

    #[test]
    fn malformed_events_use_the_callers_diagnostic_budget() {
        let no = Alloc::new(0);
        let unlimited = Alloc::UNLIMITED;
        for message in [
            event(0, &[1]),
            event(1, &[12, 7, 1]),
            event(1, &[12, 7, 4]),
            event(1, &[12, 7, 0, 42]),
            event(1, &[12, 7, (MAX_DOWN * 4 + 4) as u32]),
            event(3, &[7, 0, 4, 2]),
            event(6, &[]),
        ] {
            assert_eq!(keyboard_message(&no, &message), Err(String::new()));
            assert!(!keyboard_message(&unlimited, &message)
                .unwrap_err()
                .is_empty());
        }
    }
}
