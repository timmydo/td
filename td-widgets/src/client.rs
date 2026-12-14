//! Wayland registry and keyboard event handling for display clients.

use crate::wire::{Cursor, Message};
use td_keyboard::{keyboard::Modifiers, repeat::MAX_DOWN};
use td_std::{string::String, vec::Vec};

/// A registry is ordered by numeric name, even for out-of-order announcements.
#[derive(Debug, Default)]
pub struct Globals {
    entries: Vec<(u32, String, u32)>,
}

/// Maximum live globals and interface name bytes per entry.
pub const GLOBALS: usize = 128;
pub const NAME_BYTES: usize = 256;

impl Globals {
    fn index(&self, id: u32) -> Result<usize, usize> {
        self.entries.binary_search_by_key(&id, |(id, _, _)| *id)
    }

    /// Accept a complete wl_registry.global payload before retaining its name.
    pub fn announce_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        payload: &[u8],
    ) -> Result<(), String> {
        let mut cursor = Cursor::new_in(admission, payload);
        let id = cursor.u32()?;
        let name = cursor.string_ref()?;
        let version = cursor.u32()?;
        cursor.finish()?;
        let invalid = || {
            td_alloc::string_in(admission, "invalid or excessive Wayland globals")
                .unwrap_or_default()
        };
        if id == 0
            || name.len() > NAME_BYTES
            || name.contains('\0')
            || version == 0
            || self.entries.len() >= GLOBALS
        {
            return Err(invalid());
        }
        if self.index(id).is_ok() {
            return Err(invalid());
        }
        let name = td_alloc::string_in(admission, name).map_err(|_| String::new())?;
        td_alloc::push_in(admission, &mut self.entries, (id, name, version))
            .map_err(|_| String::new())?;
        self.entries.sort_unstable_by_key(|entry| entry.0);
        Ok(())
    }

    pub fn remove(&mut self, id: u32) {
        self.entries.retain(|(key, _, _)| *key != id);
    }

    pub fn name(&self, id: u32) -> Option<&str> {
        let (_, name, _) = self.entries.get(self.index(id).ok()?)?;
        Some(name)
    }

    pub fn find(&self, name: &str, minimum: u32) -> Option<(u32, u32)> {
        self.entries
            .iter()
            .find(|(_, n, v)| n == name && *v >= minimum)
            .map(|(id, _, version)| (*id, *version))
    }

    pub fn advertised(&self) -> impl Iterator<Item = (&str, u32)> {
        self.entries
            .iter()
            .map(|(_, name, version)| (name.as_str(), *version))
    }
}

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

    fn global(id: u32, name: &str, version: u32) -> Vec<u8> {
        let mut body = crate::wire::Builder::new();
        body.u32(id);
        body.string(name).unwrap();
        body.u32(version);
        let mut bytes = body.message(2, 0).unwrap();
        crate::wire::take(&mut bytes).unwrap().unwrap().payload
    }

    #[test]
    fn globals_admit_only_complete_entries_and_keep_registry_order() {
        let mut globals = Globals::default();
        let first = global(9, "wl_seat", 6);
        for attempts in 0..=1 {
            assert_eq!(
                globals.announce_in(&Alloc::new(attempts), &first),
                Err(String::new())
            );
            assert_eq!(globals.name(9), None);
        }
        let unlimited = Alloc::UNLIMITED;
        let mut trailing = first.clone();
        trailing.push(0);
        assert!(globals.announce_in(&unlimited, &trailing).is_err());
        assert!(globals.advertised().next().is_none());
        globals.announce_in(&Alloc::new(2), &first).unwrap();
        globals
            .announce_in(&unlimited, &global(3, "wl_seat", 4))
            .unwrap();
        globals
            .announce_in(&unlimited, &global(7, "wl_shm", 1))
            .unwrap();
        assert_eq!(
            globals.announce_in(&Alloc::new(0), &global(7, "other", 2)),
            Err(String::new())
        );
        assert!(globals
            .advertised()
            .eq([("wl_seat", 4), ("wl_shm", 1), ("wl_seat", 6)]));
        assert_eq!(globals.find("wl_seat", 5), Some((9, 6)));
        assert_eq!(globals.find("wl_seat", 4), Some((3, 4)));
        globals.remove(3);
        assert_eq!(globals.find("wl_seat", 4), Some((9, 6)));
    }

    #[test]
    fn removal_releases_one_slot_at_the_registry_ceiling() {
        let mut globals = Globals::default();
        let unlimited = Alloc::UNLIMITED;
        for id in (1..=GLOBALS as u32).rev() {
            globals
                .announce_in(&unlimited, &global(id, "name", 1))
                .unwrap();
        }
        let extra = global(1000, &"a".repeat(NAME_BYTES), 1);
        assert!(globals.announce_in(&unlimited, &extra).is_err());
        globals.remove(1);
        globals.announce_in(&unlimited, &extra).unwrap();
        assert_eq!(globals.advertised().count(), GLOBALS);
    }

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
