//! Stable identities for the borrowed rows in a sound panel snapshot.
use crate::{AppLevel, Level, Output, Snapshot, Target};
use td_alloc::Reservations;
use td_std::string::String;

/// What a row is, kept across snapshots so focus stays on it when rows
/// come and go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Master,
    Microphone,
    Output(String),
    App(String),
}

pub enum Row<'a> {
    Master(Level),
    Microphone(Level),
    Output(&'a Output),
    App(&'a AppLevel),
}

impl Row<'_> {
    /// Whether this is the row `key` names.
    pub fn is(&self, key: &Key) -> bool {
        match (self, key) {
            (Self::Master(_), Key::Master) | (Self::Microphone(_), Key::Microphone) => true,
            (Self::Output(output), Key::Output(name)) => &output.name == name,
            (Self::App(app), Key::App(name)) => &app.name == name,
            _ => false,
        }
    }

    pub fn key(&self, admission: &impl Reservations) -> Option<Key> {
        Some(match self {
            Self::Master(_) => Key::Master,
            Self::Microphone(_) => Key::Microphone,
            Self::Output(output) => Key::Output(td_alloc::string_in(admission, &output.name).ok()?),
            Self::App(app) => Key::App(td_alloc::string_in(admission, &app.name).ok()?),
        })
    }

    pub fn max_percent(&self) -> u32 {
        crate::gesture::max_percent(matches!(self, Self::Microphone(_)))
    }

    pub fn level(&self) -> Option<Level> {
        match self {
            Self::Master(level) | Self::Microphone(level) => Some(*level),
            Self::App(app) => Some(app.level),
            Self::Output(_) => None,
        }
    }

    pub fn target(&self, admission: &impl Reservations) -> Option<Target> {
        match self {
            Self::Master(_) => Some(Target::Master),
            Self::Microphone(_) => Some(Target::Microphone),
            Self::App(app) => td_alloc::string_in(admission, &app.name)
                .ok()
                .map(Target::App),
            Self::Output(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyAction {
    Quit,
    Select(usize),
    Step(bool),
    Toggle,
    Activate,
}

impl Snapshot {
    pub fn selected(&self, focus: &Key, fallback: usize) -> usize {
        self.rows()
            .position(|row| row.is(focus))
            .unwrap_or(fallback)
    }

    pub fn key_action(&self, at: usize, chord: &str, repeat: bool) -> Option<KeyAction> {
        use KeyAction::*;
        Some(match chord {
            "C-q" | "Escape" => Quit,
            "Up" | "S-Tab" => Select(at.saturating_sub(1)),
            "Down" | "Tab" => Select(at.saturating_add(1)),
            "Home" => Select(0),
            "End" => Select(self.rows().count().saturating_sub(1)),
            "Left" | "-" => Step(false),
            "Right" | "+" | "=" => Step(true),
            // A held key repeats a step, never a toggle or switch.
            _ if repeat => return None,
            "m" | "M" => Toggle,
            "Return" | " " => Activate,
            _ => return None,
        })
    }

    pub fn rows(&self) -> impl Iterator<Item = Row<'_>> {
        self.master
            .map(Row::Master)
            .into_iter()
            .chain(self.microphone.map(Row::Microphone))
            .chain(self.outputs.iter().map(Row::Output))
            .chain(self.apps.iter().map(Row::App))
    }
}

/// A level as a row's right column says it.
#[derive(Clone, Copy, Default)]
pub struct LevelText {
    // "MUTED ", ten decimal digits of a u32, and "%".
    bytes: [u8; 17],
    len: u8,
}

impl LevelText {
    pub fn new(level: Level) -> Self {
        let mut bytes = [0; 17];
        let prefix = if level.muted { "MUTED " } else { "" };
        let len = td_alloc::format_into(&mut bytes, format_args!("{prefix}{}%", level.percent))
            .map_or(0, |text| text.len() as u8);
        Self { bytes, len }
    }

    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.len))
            .and_then(|b| core::str::from_utf8(b).ok())
            .unwrap_or("")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn empty_rows_saturate_and_repeated_switches_are_ignored() {
        let snapshot = super::Snapshot::default();
        use super::KeyAction::*;
        for chord in ["Up", "Home", "End"] {
            assert_eq!(snapshot.key_action(0, chord, true), Some(Select(0)));
        }
        for chord in ["Return", " ", "m", "M"] {
            assert_eq!(snapshot.key_action(0, chord, true), None);
        }
        assert_eq!(snapshot.key_action(0, "+", true), Some(Step(true)));
    }
    use super::*;

    #[test]
    fn level_column_fits_every_percentage() {
        for (muted, percent, text) in [(false, 0, "0%"), (true, u32::MAX, "MUTED 4294967295%")] {
            assert_eq!(LevelText::new(Level { muted, percent }).as_str(), text);
        }
    }
}
