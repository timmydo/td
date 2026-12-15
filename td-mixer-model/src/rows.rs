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
    /// The microphone mute: whether it is muted.
    Microphone(bool),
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

    pub fn level(&self) -> Option<Level> {
        match self {
            Self::Master(level) => Some(*level),
            Self::App(app) => Some(app.level),
            Self::Output(_) | Self::Microphone(_) => None,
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

impl Snapshot {
    pub fn rows(&self) -> impl Iterator<Item = Row<'_>> {
        self.master
            .map(Row::Master)
            .into_iter()
            .chain(self.microphone.map(Row::Microphone))
            .chain(self.outputs.iter().map(Row::Output))
            .chain(self.apps.iter().map(Row::App))
    }
}
