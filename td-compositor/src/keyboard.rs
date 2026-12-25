use crate::scene::SurfaceKey;
use std::collections::BTreeSet;

pub use crate::keymap::*;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ModifierState {
    pub depressed: u32,
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyState {
    Released,
    Pressed,
}

impl KeyState {
    pub fn wire(self) -> u32 {
        match self {
            KeyState::Released => 0,
            KeyState::Pressed => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyInput {
    pub time: u32,
    pub key: u32,
    pub state: KeyState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyboardEvent {
    Enter {
        surface: SurfaceKey,
        keys: Vec<u32>,
    },
    Leave {
        surface: SurfaceKey,
    },
    Key {
        surface: SurfaceKey,
        input: KeyInput,
    },
    Modifiers {
        surface: SurfaceKey,
        state: ModifierState,
    },
}

impl KeyboardEvent {
    pub fn surface(&self) -> SurfaceKey {
        match self {
            KeyboardEvent::Enter { surface, .. }
            | KeyboardEvent::Leave { surface }
            | KeyboardEvent::Key { surface, .. }
            | KeyboardEvent::Modifiers { surface, .. } => *surface,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoutedKeyboardEvent {
    pub revision: u64,
    pub event: KeyboardEvent,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyboardSnapshot {
    pub revision: u64,
    pub focus: Option<SurfaceKey>,
    pub keys: Vec<u32>,
    pub modifiers: ModifierState,
}

#[derive(Default)]
pub struct KeyboardState {
    revision: u64,
    focus: Option<SurfaceKey>,
    pressed: BTreeSet<u32>,
    modifiers: ModifierState,
}

impl KeyboardState {
    pub fn snapshot(&self) -> KeyboardSnapshot {
        KeyboardSnapshot {
            revision: self.revision,
            focus: self.focus,
            keys: self.pressed.iter().copied().collect(),
            modifiers: self.modifiers,
        }
    }

    pub(crate) fn suspend(&mut self) -> Result<Vec<RoutedKeyboardEvent>, String> {
        let revision = self.advance()?;
        let previous = self.focus.take();
        self.pressed.clear();
        self.modifiers = ModifierState::default();
        Ok(previous
            .into_iter()
            .map(|surface| RoutedKeyboardEvent {
                revision,
                event: KeyboardEvent::Leave { surface },
            })
            .collect())
    }

    pub fn set_focus(
        &mut self,
        focus: Option<SurfaceKey>,
    ) -> Result<Vec<RoutedKeyboardEvent>, String> {
        if self.focus == focus {
            return Ok(Vec::new());
        }
        let revision = self.advance()?;
        let mut events = Vec::with_capacity(3);
        if let Some(surface) = self.focus {
            events.push(RoutedKeyboardEvent {
                revision,
                event: KeyboardEvent::Leave { surface },
            });
        }
        self.focus = focus;
        if let Some(surface) = focus {
            events.push(RoutedKeyboardEvent {
                revision,
                event: KeyboardEvent::Enter {
                    surface,
                    keys: self.pressed.iter().copied().collect(),
                },
            });
            events.push(RoutedKeyboardEvent {
                revision,
                event: KeyboardEvent::Modifiers {
                    surface,
                    state: self.modifiers,
                },
            });
        }
        Ok(events)
    }

    pub fn key(&mut self, input: KeyInput) -> Result<Option<RoutedKeyboardEvent>, String> {
        let changed = match input.state {
            KeyState::Pressed => !self.pressed.contains(&input.key),
            KeyState::Released => self.pressed.contains(&input.key),
        };
        if !changed {
            return Ok(None);
        }
        let revision = self.advance()?;
        match input.state {
            KeyState::Pressed => {
                self.pressed.insert(input.key);
            }
            KeyState::Released => {
                self.pressed.remove(&input.key);
            }
        }
        Ok(self.focus.map(|surface| RoutedKeyboardEvent {
            revision,
            event: KeyboardEvent::Key { surface, input },
        }))
    }

    /// The modifiers alone, without the key roster a snapshot allocates.
    pub fn held(&self) -> ModifierState {
        self.modifiers
    }

    pub(crate) fn idle(&self) -> bool {
        self.pressed.is_empty() && self.modifiers.depressed == 0 && self.modifiers.latched == 0
    }

    /// Only advance the live seat after the entire batch was staged.
    pub(crate) fn stage_keys(
        &mut self,
        surface: SurfaceKey,
        time: u32,
        strokes: impl Iterator<Item = Option<(u32, u32)>>,
        mut stage: impl FnMut(RoutedKeyboardEvent) -> Option<()>,
    ) -> Option<()> {
        if self.focus != Some(surface) || !self.idle() {
            return None;
        }
        let mut revision = self.revision;
        let mut emit = |event| {
            revision = revision.checked_add(1)?;
            stage(RoutedKeyboardEvent { revision, event })
        };
        for stroke in strokes {
            let (key, depressed) = stroke?;
            let original = self.modifiers;
            let state = ModifierState {
                depressed,
                locked: original.locked & !MOD_CAPS,
                ..original
            };
            if state != original {
                emit(KeyboardEvent::Modifiers { surface, state })?;
            }
            for state in [KeyState::Pressed, KeyState::Released] {
                emit(KeyboardEvent::Key {
                    surface,
                    input: KeyInput { time, key, state },
                })?;
            }
            if state != original {
                emit(KeyboardEvent::Modifiers {
                    surface,
                    state: original,
                })?;
            }
        }
        self.revision = revision;
        Some(())
    }

    pub fn modifiers(
        &mut self,
        modifiers: ModifierState,
    ) -> Result<Option<RoutedKeyboardEvent>, String> {
        if self.modifiers == modifiers {
            return Ok(None);
        }
        let revision = self.advance()?;
        self.modifiers = modifiers;
        Ok(self.focus.map(|surface| RoutedKeyboardEvent {
            revision,
            event: KeyboardEvent::Modifiers {
                surface,
                state: modifiers,
            },
        }))
    }

    fn advance(&mut self) -> Result<u64, String> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| "keyboard revision exhausted".to_string())?;
        Ok(self.revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(client: u64, object: u32) -> SurfaceKey {
        SurfaceKey { client, object }
    }

    fn press(time: u32, key: u32) -> KeyInput {
        KeyInput {
            time,
            key,
            state: KeyState::Pressed,
        }
    }

    #[test]
    fn focus_transitions_leave_then_enter_with_held_state() {
        let mut state = KeyboardState::default();
        assert!(state.key(press(10, 125)).unwrap().is_none());
        let logo = ModifierState {
            depressed: MOD_LOGO,
            ..ModifierState::default()
        };
        assert!(state.modifiers(logo).unwrap().is_none());
        assert_eq!(
            state.set_focus(Some(key(1, 7))).unwrap(),
            [
                RoutedKeyboardEvent {
                    revision: 3,
                    event: KeyboardEvent::Enter {
                        surface: key(1, 7),
                        keys: vec![125],
                    },
                },
                RoutedKeyboardEvent {
                    revision: 3,
                    event: KeyboardEvent::Modifiers {
                        surface: key(1, 7),
                        state: logo,
                    },
                },
            ]
        );
        assert_eq!(
            state.set_focus(Some(key(2, 9))).unwrap(),
            [
                RoutedKeyboardEvent {
                    revision: 4,
                    event: KeyboardEvent::Leave { surface: key(1, 7) },
                },
                RoutedKeyboardEvent {
                    revision: 4,
                    event: KeyboardEvent::Enter {
                        surface: key(2, 9),
                        keys: vec![125],
                    },
                },
                RoutedKeyboardEvent {
                    revision: 4,
                    event: KeyboardEvent::Modifiers {
                        surface: key(2, 9),
                        state: logo,
                    },
                },
            ]
        );
        assert!(state.set_focus(Some(key(2, 9))).unwrap().is_empty());
    }

    #[test]
    fn key_and_modifier_events_are_focused_and_snapshot_is_stable() {
        let mut state = KeyboardState::default();
        state.set_focus(Some(key(4, 2))).unwrap();
        let input = press(77, 30);
        assert_eq!(
            state.key(input).unwrap(),
            Some(RoutedKeyboardEvent {
                revision: 2,
                event: KeyboardEvent::Key {
                    surface: key(4, 2),
                    input,
                },
            })
        );
        let modifiers = ModifierState {
            depressed: MOD_SHIFT | MOD_CONTROL,
            locked: MOD_CAPS,
            ..ModifierState::default()
        };
        assert_eq!(
            state.modifiers(modifiers).unwrap(),
            Some(RoutedKeyboardEvent {
                revision: 3,
                event: KeyboardEvent::Modifiers {
                    surface: key(4, 2),
                    state: modifiers,
                },
            })
        );
        assert!(state.modifiers(modifiers).unwrap().is_none());
        assert_eq!(
            state.snapshot(),
            KeyboardSnapshot {
                revision: 3,
                focus: Some(key(4, 2)),
                keys: vec![30],
                modifiers,
            }
        );
    }

    #[test]
    fn duplicate_presses_and_unmatched_releases_do_not_change_logical_state() {
        let mut state = KeyboardState::default();
        state.set_focus(Some(key(4, 2))).unwrap();
        assert!(state.key(press(7, 30)).unwrap().is_some());
        assert!(state.key(press(8, 30)).unwrap().is_none());
        assert!(state
            .key(KeyInput {
                time: 9,
                key: 31,
                state: KeyState::Released,
            })
            .unwrap()
            .is_none());
        assert_eq!(state.snapshot().revision, 2);
        assert_eq!(state.snapshot().keys, [30]);
    }

    #[test]
    fn releases_clear_the_enter_key_set_even_without_focus() {
        let mut state = KeyboardState::default();
        state.key(press(1, 48)).unwrap();
        state
            .key(KeyInput {
                time: 2,
                key: 48,
                state: KeyState::Released,
            })
            .unwrap();
        assert!(state.snapshot().keys.is_empty());
        assert_eq!(state.snapshot().revision, 2);
        assert!(state.set_focus(None).unwrap().is_empty());
    }

    #[test]
    fn wire_states_and_event_surface_cover_every_variant() {
        assert_eq!(KeyState::Released.wire(), 0);
        assert_eq!(KeyState::Pressed.wire(), 1);
        let surface = key(1, 2);
        for event in [
            KeyboardEvent::Enter {
                surface,
                keys: Vec::new(),
            },
            KeyboardEvent::Leave { surface },
            KeyboardEvent::Key {
                surface,
                input: press(0, 1),
            },
            KeyboardEvent::Modifiers {
                surface,
                state: ModifierState::default(),
            },
        ] {
            assert_eq!(event.surface(), surface);
        }
    }

    #[test]
    fn bundled_us_keymap_is_self_contained_and_covers_protocol_modifiers() {
        assert!(XKB_KEYMAP.starts_with("xkb_keymap {"));
        assert!(XKB_KEYMAP.ends_with("};\n"));
        assert!(!XKB_KEYMAP.contains("include"));
        for needle in [
            "<AE01> = 10",
            "<AD01> = 24",
            "<AC01> = 38",
            "<AB01> = 52",
            "<LCTL> = 37",
            "<LFSH> = 50",
            "<LALT> = 64",
            "<RALT> = 108",
            "<LWIN> = 133",
            "modifier_map Lock",
            "modifier_map Control",
            "modifier_map Mod1",
            "modifier_map Mod2",
            "modifier_map Mod4",
        ] {
            assert!(XKB_KEYMAP.contains(needle), "{needle}");
        }
        for name in [
            "LCTL", "RCTL", "LFSH", "RTSH", "LALT", "RALT", "CAPS", "NMLK", "SCLK", "LWIN", "RWIN",
        ] {
            let prefix = format!("key <{name}>");
            let declaration = XKB_KEYMAP
                .lines()
                .filter(|line| line.trim_start().starts_with(&prefix))
                .map(str::trim)
                .next()
                .unwrap();
            assert!(declaration.contains("repeat=no"), "{declaration}");
        }
        for name in ["AE01", "AD01", "AC01", "AB01", "SPCE", "FK01"] {
            let prefix = format!("key <{name}>");
            let declaration = XKB_KEYMAP
                .lines()
                .filter(|line| line.trim_start().starts_with(&prefix))
                .map(str::trim)
                .next()
                .unwrap();
            assert!(!declaration.contains("repeat=no"), "{declaration}");
        }
    }

    #[test]
    fn bundled_us_keymap_has_consistent_structure_and_key_references() {
        let mut depth = 0i32;
        for character in XKB_KEYMAP.chars() {
            match character {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    assert!(depth >= 0);
                }
                _ => {}
            }
        }
        assert_eq!(depth, 0);
        assert_eq!(XKB_KEYMAP.matches('"').count() % 2, 0);

        let keycodes = XKB_KEYMAP
            .split("xkb_keycodes")
            .nth(1)
            .unwrap()
            .split("xkb_types")
            .next()
            .unwrap();
        let mut names = BTreeSet::new();
        let mut values = BTreeSet::new();
        for statement in keycodes.split(';') {
            let Some(name) = statement
                .split('<')
                .nth(1)
                .and_then(|tail| tail.split('>').next())
            else {
                continue;
            };
            let value: u16 = statement.split('=').nth(1).unwrap().trim().parse().unwrap();
            assert!(names.insert(name));
            assert!(values.insert(value));
            assert!((8..=255).contains(&value));
        }
        assert_eq!(names.len(), 107);

        let symbols = XKB_KEYMAP.split("xkb_symbols").nth(1).unwrap();
        let mut declared = BTreeSet::new();
        for statement in symbols.split(';') {
            let trimmed = statement.trim_start();
            if trimmed.starts_with("key <") {
                let name = trimmed
                    .split('<')
                    .nth(1)
                    .and_then(|tail| tail.split('>').next())
                    .unwrap();
                assert!(declared.insert(name));
                assert!(trimmed.contains('['));
                assert!(trimmed.contains(']'));
            }
            for name in statement
                .split('<')
                .skip(1)
                .filter_map(|tail| tail.split('>').next())
            {
                assert!(names.contains(name), "{name}");
            }
        }
        assert_eq!(declared, names);
        for name in ["ONE_LEVEL", "TWO_LEVEL", "ALPHABETIC"] {
            assert!(XKB_KEYMAP.contains(&format!("type \"{name}\"")));
        }
    }

    #[test]
    fn revision_exhaustion_fails_without_mutating_keyboard_state() {
        let mut state = KeyboardState {
            revision: u64::MAX,
            ..KeyboardState::default()
        };
        assert!(state.key(press(1, 30)).is_err());
        assert!(state
            .modifiers(ModifierState {
                depressed: MOD_SHIFT,
                ..ModifierState::default()
            })
            .is_err());
        assert!(state.set_focus(Some(key(1, 2))).is_err());
        assert_eq!(
            state.snapshot(),
            KeyboardSnapshot {
                revision: u64::MAX,
                focus: None,
                keys: Vec::new(),
                modifiers: ModifierState::default(),
            }
        );
    }
}
