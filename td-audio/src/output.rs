//! The outputs the daemon offers, and the one that plays.
//!
//! Every output is a sink to a controller: its own index, name, description
//! and level, which the mixer applies to the summed mix while that output is
//! the active one (applications/audio.md#reaching-the-hardware). A player is shown none of this:
//! one sink, `td-audio`, at unity, which follows whichever output plays.
//!
//! A daemon handed one opened device and no list — every test that builds a
//! `Mixer` alone — has a single stand-in output under the player's name, so
//! a controller's view of it is the one sink it always was.
//!
//! Outputs come and go while the daemon runs (applications/audio.md#reaching-the-hardware,
//! "Hotplug"): a rescan adds each new one under an index never used before and drops each one gone,
//! remembering its level by key against its return. The human's choices are kept as a preference
//! list of keys, most recent first, which orders a fallback and brings a chosen output back when it
//! reappears.

use crate::device::{Output, Playback};
use crate::mixer::{VOLUME_MAX, VOLUME_NORM};
use crate::session::{SINK_DESCRIPTION, SINK_INDEX, SINK_NAME};
use std::borrow::Cow;
use std::io;

/// What `@DEFAULT_SINK@` names: the active output.
pub const DEFAULT_SINK: &str = "@DEFAULT_SINK@";

/// The most outputs offered, and the most keys remembered: the seat's
/// playback-node cap.
pub const MAX_OUTPUTS: usize = 64;

/// One output as a controller sees it.
#[derive(Debug)]
pub struct Entry {
    /// The sink index a controller addresses it by. Never another
    /// output's in the daemon's life.
    pub index: u32,
    /// The Pulse sink name, e.g. `pch-0`.
    pub name: Cow<'static, str>,
    /// What follows the card across plugs, e.g. `PCH:0`; empty for the
    /// stand-in.
    pub key: Cow<'static, str>,
    /// Moved to the remembered level when this device disappears.
    remember_key: String,
    /// What opening it opens; `None` for the stand-in.
    pub playback: Option<Playback>,
    /// Its level, in protocol volume units, and its mute: a flag beside the
    /// level, so unmuting restores what was set.
    pub volume: u32,
    pub muted: bool,
    /// Its ports as its card's jacks last said, while it plays
    /// (applications/audio.md#reaching-the-hardware, "Ports"); not kept across restarts.
    pub ports: Option<crate::sink::Ports>,
}

impl Entry {
    pub fn description(&self) -> &str {
        self.playback
            .as_ref()
            .map_or(SINK_DESCRIPTION, |pcm| pcm.name.as_str())
    }
}

/// A departed output's level, kept by key against its return.
#[derive(Debug)]
struct Remembered {
    key: String,
    volume: u32,
    muted: bool,
}

/// What a rescan changed.
#[derive(Debug, Default)]
pub struct Rescan {
    /// The outputs gone, out of the set.
    pub removed: Vec<Entry>,
    /// The indices of the outputs new to the set, in its order.
    pub added: Vec<u32>,
    /// The active output is no longer listed. It stays in the set until
    /// the caller has moved off it and removes it.
    pub active_gone: bool,
    /// Outputs listed but not offered: past `MAX_OUTPUTS`, out of indices,
    /// or under a name another output holds.
    pub refused: usize,
}

pub(crate) enum Choice {
    Unchanged,
    Promote(usize),
    New(String),
}

/// Every output, in discovery order, which one plays, and what the human
/// chose.
#[derive(Debug)]
pub struct OutputSet {
    stand_in: Entry,
    discovered: Vec<Entry>,
    active: usize,
    /// The index the next new output takes; none is used twice.
    next_index: u32,
    /// Keys the human chose, most recent first.
    preference: Vec<String>,
    remembered: Vec<Remembered>,
    /// Counts each change to what is kept across restarts: a choice, a
    /// level, a mute (`crate::state`).
    generation: u64,
}

impl Default for OutputSet {
    fn default() -> Self {
        Self {
            stand_in: Entry {
                index: SINK_INDEX,
                name: Cow::Borrowed(SINK_NAME),
                key: Cow::Borrowed(""),
                remember_key: String::new(),
                playback: None,
                volume: VOLUME_NORM,
                muted: false,
                ports: None,
            },
            discovered: Vec::new(),
            active: 0,
            next_index: 0,
            preference: Vec::new(),
            remembered: Vec::new(),
            generation: 0,
        }
    }
}

impl OutputSet {
    /// The outputs discovery found, preferred first, with `active` the one
    /// opened. Each is indexed by its place, at unity and unmuted.
    pub fn discovered(
        admission: &impl crate::allocation::Reservations,
        outputs: Vec<Output>,
        active: usize,
    ) -> io::Result<Self> {
        if active >= outputs.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the active output is not one of the outputs",
            ));
        }
        let refused = |_| io::Error::from(io::ErrorKind::OutOfMemory);
        // Room for every output a rescan may add, so adding never grows it.
        let mut discovered =
            crate::allocation::with_capacity_in(admission, outputs.len().max(MAX_OUTPUTS))
                .map_err(refused)?;
        let next_index = u32::try_from(outputs.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "more outputs than indices")
        })?;
        for (position, output) in outputs.into_iter().enumerate() {
            let index = u32::try_from(position).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "more outputs than indices")
            })?;
            let remember_key =
                crate::allocation::string_in(admission, &output.key).map_err(refused)?;
            crate::allocation::push_in(
                admission,
                &mut discovered,
                Entry {
                    index,
                    name: Cow::Owned(output.name),
                    key: Cow::Owned(output.key),
                    remember_key,
                    playback: Some(output.playback),
                    volume: VOLUME_NORM,
                    muted: false,
                    ports: None,
                },
            )
            .map_err(refused)?;
        }
        Ok(Self {
            discovered,
            active,
            next_index,
            preference: crate::allocation::with_capacity_in(admission, MAX_OUTPUTS)
                .map_err(refused)?,
            remembered: crate::allocation::with_capacity_in(admission, MAX_OUTPUTS)
                .map_err(refused)?,
            ..Self::default()
        })
    }

    /// Take a rescan's outputs: drop each output no longer listed but the
    /// active one, remembering its level, and add each newly listed one
    /// under the next index, at the level it had when it left. A daemon
    /// with the stand-in alone has no discovery to follow and changes
    /// nothing.
    pub fn rescan(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        found: Vec<Output>,
    ) -> Result<Rescan, crate::allocation::Error> {
        if self.discovered.is_empty() {
            return Ok(Rescan::default());
        }
        let mut departed = Vec::new();
        let mut change = Rescan::default();
        for (position, entry) in self.discovered.iter().enumerate() {
            if !found.iter().any(|output| same(entry, output)) {
                if position == self.active {
                    change.active_gone = true;
                } else {
                    crate::allocation::push_in(admission, &mut departed, position)?;
                }
            }
        }
        let kept = self.discovered.len() - departed.len();
        let heir = change.active_gone.then(|| self.active());
        let retained = |position: usize| departed.binary_search(&position).is_err();
        let mut additions: Vec<Entry> = Vec::new();
        let mut next_index = self.next_index;
        for output in found {
            if self
                .discovered
                .iter()
                .chain(&additions)
                .any(|entry| same(entry, &output))
            {
                continue;
            }
            let Some(next) = next_index
                .checked_add(1)
                .filter(|_| kept + additions.len() < MAX_OUTPUTS)
            else {
                change.refused += 1;
                continue;
            };
            let taken = |name: &str| {
                self.discovered.iter().enumerate().any(|(position, entry)| {
                    retained(position)
                        && !(change.active_gone && position == self.active)
                        && entry.name == name
                }) || additions.iter().any(|entry| entry.name == name)
            };
            let name = if taken(&output.name) {
                let alternative = crate::allocation::format_in(
                    admission,
                    format_args!("{}.{}", output.name, output.playback.card),
                )
                .map_err(|_| crate::allocation::Error)?;
                if taken(&alternative) {
                    change.refused += 1;
                    continue;
                }
                alternative
            } else {
                output.name
            };
            let known = self.remembered.iter().find(|entry| entry.key == output.key);
            // Claim each remembered key once, after every reservation succeeds.
            let remember_key =
                if known.is_some() && !additions.iter().any(|entry| *entry.key == output.key) {
                    String::new()
                } else {
                    crate::allocation::string_in(admission, &output.key)?
                };
            let level = heir
                .filter(|entry| *entry.key == output.key)
                .or_else(|| {
                    departed
                        .iter()
                        .filter_map(|&position| self.discovered.get(position))
                        .find(|entry| *entry.key == output.key)
                })
                .map(|entry| (entry.volume, entry.muted))
                .or_else(|| known.map(|entry| (entry.volume, entry.muted)))
                .unwrap_or((VOLUME_NORM, false));
            crate::allocation::push_in(
                admission,
                &mut additions,
                Entry {
                    index: next_index,
                    name: Cow::Owned(name),
                    key: Cow::Owned(output.key),
                    remember_key,
                    playback: Some(output.playback),
                    volume: level.0,
                    muted: level.1,
                    ports: None,
                },
            )?;
            next_index = next;
        }
        crate::allocation::reserve_vec(admission, &mut change.removed, departed.len())?;
        crate::allocation::reserve_vec(admission, &mut change.added, additions.len())?;
        // From here every destination has capacity. Claim returning keys before
        // recording newly departed outputs can evict older remembered levels.
        for entry in &mut additions {
            if let Some(at) = self
                .remembered
                .iter()
                .position(|known| known.key == *entry.key)
            {
                entry.remember_key = self.remembered.remove(at).key;
            }
        }
        for position in departed.into_iter().rev() {
            if let Some(entry) = self.remove(admission, position) {
                crate::allocation::push_in(admission, &mut change.removed, entry)?;
            }
        }
        for entry in additions {
            if let Some(at) = self
                .remembered
                .iter()
                .position(|known| known.key == *entry.key)
            {
                self.remembered.remove(at);
            }
            crate::allocation::push_in(admission, &mut change.added, entry.index)?;
            crate::allocation::push_in(admission, &mut self.discovered, entry)?;
        }
        self.next_index = next_index;
        Ok(change)
    }

    /// Take the output at `position` out of the set, remembering its level
    /// by key; never the active one, which must be moved off first.
    pub fn remove(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        position: usize,
    ) -> Option<Entry> {
        if position == self.active || position >= self.discovered.len() {
            return None;
        }
        let mut entry = self.discovered.remove(position);
        if position < self.active {
            self.active -= 1;
        }
        match self
            .remembered
            .iter_mut()
            .find(|known| known.key == *entry.key)
        {
            Some(known) => (known.volume, known.muted) = (entry.volume, entry.muted),
            None => {
                if self.remembered.len() >= MAX_OUTPUTS {
                    self.remembered.remove(0);
                }
                let _ = crate::allocation::push_in(
                    admission,
                    &mut self.remembered,
                    Remembered {
                        key: std::mem::take(&mut entry.remember_key),
                        volume: entry.volume,
                        muted: entry.muted,
                    },
                );
            }
        }
        Some(entry)
    }

    pub(crate) fn prepare_choice(
        &self,
        admission: &impl crate::allocation::Reservations,
        position: usize,
    ) -> Result<Choice, crate::allocation::Error> {
        let Some(entry) = self.discovered.get(position) else {
            return Ok(Choice::Unchanged);
        };
        match self.preference.iter().position(|key| *key == *entry.key) {
            Some(0) => Ok(Choice::Unchanged),
            Some(at) => Ok(Choice::Promote(at)),
            None => crate::allocation::string_in(admission, &entry.key).map(Choice::New),
        }
    }

    /// Commit a prepared choice only after the new output opens.
    pub(crate) fn remember_choice(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        choice: Choice,
    ) -> Result<(), crate::allocation::Error> {
        match choice {
            Choice::Unchanged => return Ok(()),
            Choice::Promote(at) => {
                if let Some(earlier) = self.preference.get_mut(..=at) {
                    earlier.rotate_right(1);
                }
            }
            Choice::New(key) => {
                if self.preference.len() >= MAX_OUTPUTS {
                    self.preference.pop();
                }
                // Discovery reserved MAX_OUTPUTS slots, including for this choice.
                crate::allocation::push_in(admission, &mut self.preference, key)?;
                self.preference.rotate_right(1);
            }
        }
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    #[cfg(test)]
    pub fn chosen(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        position: usize,
    ) -> Result<(), crate::allocation::Error> {
        let choice = self.prepare_choice(admission, position)?;
        self.remember_choice(admission, choice)
    }

    /// Which change to what is kept the set is at; another value means
    /// there is something to write.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// What is kept across restarts, as the state file's text: the
    /// preference list, then each output's level by key, those present
    /// first, at most `MAX_OUTPUTS` and each key once.
    pub fn state_text(
        &self,
        admission: &impl crate::allocation::Reservations,
    ) -> Result<String, crate::allocation::Error> {
        let present = self
            .discovered
            .iter()
            .map(|entry| (&*entry.key, entry.volume, entry.muted));
        let departed = self
            .remembered
            .iter()
            .map(|known| (known.key.as_str(), known.volume, known.muted));
        let all = present.chain(departed);
        let first = |at: usize, key: &str| {
            !self
                .discovered
                .iter()
                .map(|entry| &*entry.key)
                .chain(self.remembered.iter().map(|known| known.key.as_str()))
                .take(at)
                .any(|earlier| earlier == key)
        };
        let levels = all
            .enumerate()
            .filter(move |(at, (key, _, _))| first(*at, key))
            .map(|(_, level)| level)
            .take(MAX_OUTPUTS);
        crate::state::render(
            admission,
            self.preference.iter().map(String::as_str).take(MAX_OUTPUTS),
            levels,
        )
    }

    /// Take what was kept: the preference list, and each level, on the
    /// output present under its key or remembered against its return.
    /// Nothing to write follows from it.
    pub fn restore(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        saved: crate::state::Saved,
    ) {
        if self.discovered.is_empty() {
            return;
        }
        self.preference.clear();
        for key in saved.preference.into_iter().take(MAX_OUTPUTS) {
            let _ = crate::allocation::push_in(admission, &mut self.preference, key);
        }
        for level in saved.levels {
            let mut present = false;
            for entry in &mut self.discovered {
                if *entry.key == *level.key {
                    (entry.volume, entry.muted) = (level.volume.min(VOLUME_MAX), level.muted);
                    present = true;
                }
            }
            if !present && self.remembered.len() < MAX_OUTPUTS {
                let _ = crate::allocation::push_in(
                    admission,
                    &mut self.remembered,
                    Remembered {
                        key: level.key,
                        volume: level.volume.min(VOLUME_MAX),
                        muted: level.muted,
                    },
                );
            }
        }
    }

    /// The `n`th output to fall back to: those the human chose, most recent
    /// first, then the rest in discovery order.
    pub fn preferred(&self, n: usize) -> Option<usize> {
        let rank = |position: usize, entry: &Entry| {
            let chosen = self.preference.iter().position(|key| *key == *entry.key);
            (chosen.unwrap_or(MAX_OUTPUTS), position)
        };
        let entries = self.entries();
        entries
            .iter()
            .enumerate()
            .find(|(position, entry)| {
                let own = rank(*position, entry);
                let before = entries
                    .iter()
                    .enumerate()
                    .filter(|(other, entry)| rank(*other, entry) < own)
                    .count();
                before == n
            })
            .map(|(position, _)| position)
    }

    /// The output to bring back: going down the human's choices, the
    /// first present output that is `fresh` (newly listed, or awaiting a
    /// retry), unless one chosen more recently plays. A chosen output that
    /// is listed but neither, such as one whose device failed, is passed
    /// over.
    pub fn returning(&self, fresh: impl Fn(u32) -> bool) -> Option<usize> {
        for key in &self.preference {
            let Some(position) = self
                .discovered
                .iter()
                .position(|entry| entry.key == key.as_str())
            else {
                continue;
            };
            if position == self.active {
                return None;
            }
            if self
                .discovered
                .get(position)
                .is_some_and(|entry| fresh(entry.index))
            {
                return Some(position);
            }
        }
        None
    }

    /// Where the output with sink index `index` is.
    pub fn position_of(&self, index: u32) -> Option<usize> {
        self.by_index(index)
    }

    /// Every output, preferred first.
    pub fn entries(&self) -> &[Entry] {
        if self.discovered.is_empty() {
            std::slice::from_ref(&self.stand_in)
        } else {
            &self.discovered
        }
    }

    fn entries_mut(&mut self) -> &mut [Entry] {
        if self.discovered.is_empty() {
            std::slice::from_mut(&mut self.stand_in)
        } else {
            &mut self.discovered
        }
    }

    /// Where the active output is in `entries`.
    pub fn active_position(&self) -> usize {
        self.active
    }

    /// The output that plays.
    pub fn active(&self) -> &Entry {
        self.entries().get(self.active).unwrap_or(&self.stand_in)
    }

    /// Make the output at `position` the one that plays. Its level is the
    /// mixer's from the next mixed period.
    pub fn set_active(&mut self, position: usize) -> bool {
        if position < self.entries().len() {
            self.active = position;
            true
        } else {
            false
        }
    }

    /// The output a controller's selector names, by its place in `entries`.
    /// The forms are Pulse's: an index and no name, or the invalid index and
    /// a name, where the name is a sink's, `@DEFAULT_SINK@` or the player's
    /// `td-audio` for the active one, or a decimal index, which `pactl`
    /// sends for a numbered sink.
    pub fn resolve(&self, index: u32, name: Option<&str>) -> Option<usize> {
        match (index, name) {
            (crate::tag::INVALID_INDEX, Some(name)) => {
                if name == DEFAULT_SINK || name == SINK_NAME {
                    return Some(self.active);
                }
                if let Some(position) = self.entries().iter().position(|entry| entry.name == name) {
                    return Some(position);
                }
                // Plain decimal digits: upstream refuses a sign, and so does
                // this, where `parse` would take one.
                if !name.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                let index = name.parse::<u32>().ok()?;
                self.by_index(index)
            }
            (crate::tag::INVALID_INDEX, None) | (_, Some(_)) => None,
            (index, None) => self.by_index(index),
        }
    }

    fn by_index(&self, index: u32) -> Option<usize> {
        self.entries().iter().position(|entry| entry.index == index)
    }

    /// Set an output's level; whether it changed.
    pub fn set_volume(&mut self, position: usize, volume: u32) -> bool {
        let Some(entry) = self.entries_mut().get_mut(position) else {
            return false;
        };
        let volume = volume.min(VOLUME_MAX);
        let changed = entry.volume != volume;
        entry.volume = volume;
        if changed {
            self.generation = self.generation.wrapping_add(1);
        }
        changed
    }

    /// Set an output's mute; whether it changed.
    pub fn set_muted(&mut self, position: usize, muted: bool) -> bool {
        let Some(entry) = self.entries_mut().get_mut(position) else {
            return false;
        };
        let changed = entry.muted != muted;
        entry.muted = muted;
        if changed {
            self.generation = self.generation.wrapping_add(1);
        }
        changed
    }

    /// Record the ports the output at `position` reported; whether that
    /// changed them. Not a change to what is kept.
    pub fn set_ports(&mut self, position: usize, ports: Option<crate::sink::Ports>) -> bool {
        let Some(entry) = self.entries_mut().get_mut(position) else {
            return false;
        };
        let changed = entry.ports != ports;
        entry.ports = ports;
        changed
    }
}

/// Whether a listed output is this entry: the same key on the same PCM. A
/// card plugged back in under another number is a new output.
fn same(entry: &Entry, output: &Output) -> bool {
    entry.key == output.key.as_str()
        && entry.playback.as_ref().is_some_and(|playback| {
            (playback.card, playback.device) == (output.playback.card, output.playback.device)
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::tag::INVALID_INDEX;

    /// An output whose PCM line names it `description`; its id differs, so
    /// the description is shown to come from the name.
    fn output(card: u32, device: u32, key: &str, name: &str, description: &str) -> Output {
        Output {
            playback: Playback {
                card,
                device,
                id: key.to_owned(),
                name: description.to_owned(),
                subdevices: 1,
                capture_subdevices: 0,
            },
            key: key.to_owned(),
            name: name.to_owned(),
        }
    }

    fn pair() -> OutputSet {
        OutputSet::discovered(
            &crate::UNLIMITED,
            vec![
                output(0, 0, "PCH:0", "pch-0", "ALC892 Analog"),
                output(1, 0, "Device:0", "device-0", "USB Audio"),
            ],
            0,
        )
        .unwrap()
    }

    #[test]
    fn output_discovery_choices_and_replug_spend_the_callers_allowance() {
        let pch = || output(0, 0, "PCH:0", "pch-0", "Analog");
        let usb = || output(1, 0, "Device:0", "device-0", "USB");
        {
            for attempts in 0..5 {
                let result = OutputSet::discovered(
                    &crate::allocation::Alloc::new(attempts),
                    vec![pch(), usb()],
                    0,
                );
                assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::OutOfMemory);
            }
            let startup = crate::allocation::Alloc::new(6);
            let mut set = OutputSet::discovered(&startup, vec![pch(), usb()], 0).unwrap();
            set.chosen(&startup, 1).unwrap();
            let generation = set.generation();
            assert!(set.chosen(&startup, 0).is_err());
            assert_eq!(set.generation(), generation);
            set.set_volume(1, 123);
            set.set_muted(1, true);
            assert!(set
                .rescan(&crate::allocation::Alloc::new(1), vec![pch()])
                .is_err());
            assert_eq!(set.entries().len(), 2);
            let change = set
                .rescan(&crate::allocation::Alloc::new(2), vec![pch()])
                .unwrap();
            assert_eq!(change.removed[0].key, "Device:0");
            assert_eq!(change.removed[0].description(), "USB");
            assert!(set
                .rescan(&crate::allocation::Alloc::new(1), vec![pch(), usb()])
                .is_err());
            let change = set
                .rescan(&crate::allocation::Alloc::new(2), vec![pch(), usb()])
                .unwrap();
            assert_eq!(change.added, [2]);
            let entry = &set.entries()[1];
            assert_eq!((entry.volume, entry.muted), (123, true));
            assert_eq!(set.preferred(0), Some(1));
        }
    }

    #[test]
    fn failed_rescan_preserves_departures_names_and_indices_until_retry() {
        (|| {
            for attempts in 0..32 {
                let mut set = pair();
                let before = levels(&set)
                    .into_iter()
                    .map(|(i, name, v, m)| (i, name.to_owned(), v, m))
                    .collect::<Vec<_>>();
                let found = vec![
                    output(0, 0, "PCH:0", "pch-0", "Analog"),
                    output(3, 0, "Second:0", "pch-0", "Headset"),
                ];
                match set.rescan(&crate::allocation::Alloc::new(attempts), found) {
                    Ok(change) => {
                        assert_eq!(change.added, [2]);
                        assert_eq!(change.removed[0].index, 1);
                        assert_eq!(set.entries()[1].name, "pch-0.3");
                        return;
                    }
                    Err(_) => {
                        assert_eq!(
                            levels(&set)
                                .into_iter()
                                .map(|(i, name, v, m)| (i, name.to_owned(), v, m))
                                .collect::<Vec<_>>(),
                            before
                        );
                        assert_eq!(set.next_index, 2);
                        assert!(set.remembered.is_empty());
                    }
                }
            }
            panic!("no rescan succeeded");
        })();
    }

    #[test]
    fn restore_moves_keys_into_the_reserved_set() {
        let mut set = pair();
        let saved = crate::state::Saved {
            preference: vec!["Away:0".into()],
            levels: vec![crate::state::Level {
                key: "Away:0".into(),
                volume: 123,
                muted: true,
            }],
        };
        set.restore(&crate::allocation::Alloc::new(0), saved);
        assert_eq!(set.preference, ["Away:0"]);
        assert_eq!(
            (
                set.remembered[0].key.as_str(),
                set.remembered[0].volume,
                set.remembered[0].muted
            ),
            ("Away:0", 123, true)
        );
    }

    /// Without discovery there is one output, the sink a player sees.
    #[test]
    fn the_stand_in_is_the_players_one_sink() {
        let set = OutputSet::default();
        assert_eq!(set.entries().len(), 1);
        let active = set.active();
        assert_eq!(
            (active.index, &*active.name, active.description()),
            (SINK_INDEX, SINK_NAME, SINK_DESCRIPTION)
        );
        assert_eq!((active.volume, active.muted), (VOLUME_NORM, false));
    }

    /// Discovered outputs are indexed by place, described by their PCM,
    /// and start at unity with the named one active.
    #[test]
    fn discovered_outputs_are_indexed_and_described() {
        let set = pair();
        let shown: Vec<_> = set
            .entries()
            .iter()
            .map(|entry| (entry.index, &*entry.name, entry.description()))
            .collect();
        assert_eq!(
            shown,
            [(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")]
        );
        assert_eq!(set.active().name, "pch-0");
        assert!(OutputSet::discovered(&crate::UNLIMITED, Vec::new(), 0).is_err());
        assert!(OutputSet::discovered(
            &crate::UNLIMITED,
            vec![output(0, 0, "PCH:0", "pch-0", "x")],
            1
        )
        .is_err());
    }

    /// Every selector form Pulse sends finds its output; anything else
    /// finds none.
    #[test]
    fn selectors_resolve_as_pulse_names_them() {
        let mut set = pair();
        assert_eq!(set.resolve(1, None), Some(1));
        assert_eq!(set.resolve(INVALID_INDEX, Some("device-0")), Some(1));
        assert_eq!(set.resolve(INVALID_INDEX, Some("1")), Some(1));
        assert_eq!(set.resolve(INVALID_INDEX, Some("+1")), None, "a sign");
        assert_eq!(set.resolve(INVALID_INDEX, Some(" 1")), None, "a space");
        assert_eq!(set.resolve(INVALID_INDEX, Some("01")), Some(1));
        assert_eq!(set.resolve(INVALID_INDEX, Some(DEFAULT_SINK)), Some(0));
        assert_eq!(set.resolve(INVALID_INDEX, Some(SINK_NAME)), Some(0));
        assert!(set.set_active(1));
        assert_eq!(set.resolve(INVALID_INDEX, Some(DEFAULT_SINK)), Some(1));
        assert_eq!(set.resolve(INVALID_INDEX, Some(SINK_NAME)), Some(1));
        for (index, name) in [
            (2, None),
            (INVALID_INDEX, Some("hdmi-3")),
            (INVALID_INDEX, Some("7")),
            (INVALID_INDEX, None),
            (0, Some("pch-0")),
        ] {
            assert_eq!(set.resolve(index, name), None, "{index} {name:?}");
        }
        assert!(!set.set_active(2));
        assert_eq!(set.active_position(), 1);
    }

    /// Each output keeps its own level and mute, a write that changes
    /// nothing says so, and nothing rises above unity.
    #[test]
    fn each_output_keeps_its_own_level() {
        let mut set = pair();
        assert!(set.set_volume(1, VOLUME_NORM / 2));
        assert!(!set.set_volume(1, VOLUME_NORM / 2));
        assert!(set.set_muted(0, true));
        assert!(!set.set_muted(0, true));
        assert!(!set.set_volume(0, VOLUME_NORM * 3), "capped at unity");
        assert_eq!(
            (set.entries()[0].volume, set.entries()[0].muted),
            (VOLUME_NORM, true)
        );
        assert_eq!(
            (set.entries()[1].volume, set.entries()[1].muted),
            (VOLUME_NORM / 2, false)
        );
        assert!(!set.set_volume(5, 0));
        assert!(!set.set_muted(5, true));
    }

    fn levels(set: &OutputSet) -> Vec<(u32, &str, u32, bool)> {
        set.entries()
            .iter()
            .map(|entry| (entry.index, &*entry.name, entry.volume, entry.muted))
            .collect()
    }

    /// A rescan drops each output gone but the active one, adds each new
    /// one under an index never used before, and gives a returning output
    /// the level it left with.
    #[test]
    fn a_rescan_follows_outputs_and_remembers_their_levels() {
        let mut set = pair();
        let pch = || output(0, 0, "PCH:0", "pch-0", "ALC892 Analog");
        let usb = |card| output(card, 0, "Device:0", "device-0", "USB Audio");
        assert!(set.set_volume(1, VOLUME_NORM / 2));
        assert!(set.set_muted(1, true));
        let change = set.rescan(&crate::UNLIMITED, vec![pch()]).unwrap();
        let removed: Vec<_> = change.removed.iter().map(|entry| entry.index).collect();
        assert_eq!(
            (removed, change.added, change.active_gone),
            (vec![1], vec![], false)
        );
        assert_eq!(levels(&set), [(0, "pch-0", VOLUME_NORM, false)]);
        // Back under another card number: the same key, a new index, the
        // level it left with.
        let change = set.rescan(&crate::UNLIMITED, vec![pch(), usb(3)]).unwrap();
        assert_eq!((change.added, change.removed.len()), (vec![2], 0));
        assert_eq!(
            levels(&set),
            [
                (0, "pch-0", VOLUME_NORM, false),
                (2, "device-0", VOLUME_NORM / 2, true)
            ]
        );
        // The same key on another PCM is another output.
        let change = set.rescan(&crate::UNLIMITED, vec![pch(), usb(4)]).unwrap();
        assert_eq!(change.added, [3]);
        assert_eq!(change.removed.len(), 1);
        // The playing output gone and its card back under another number
        // in the same table: the new output takes its name and level.
        assert!(set.set_active(1));
        assert!(set.set_muted(1, false));
        assert!(set.set_volume(1, VOLUME_NORM / 4));
        let change = set.rescan(&crate::UNLIMITED, vec![pch(), usb(5)]).unwrap();
        assert!(change.active_gone);
        assert_eq!(change.added, [4]);
        assert_eq!(
            levels(&set)[2],
            (4, "device-0", VOLUME_NORM / 4, false),
            "its name, not device-0.5, and its level"
        );
        assert!(set.set_active(2));
        assert_eq!(
            set.remove(&crate::UNLIMITED, 1).map(|entry| entry.index),
            Some(3)
        );
        // The active output gone stays until the caller moves off it.
        assert!(set.set_active(1));
        let change = set.rescan(&crate::UNLIMITED, vec![pch()]).unwrap();
        assert!(change.active_gone && change.removed.is_empty());
        assert_eq!(set.active().index, 4);
        assert!(set.set_active(0));
        assert_eq!(
            set.remove(&crate::UNLIMITED, 1).map(|entry| entry.index),
            Some(4)
        );
        assert!(
            set.remove(&crate::UNLIMITED, 0).is_none(),
            "never the active one"
        );
        assert_eq!(levels(&set).len(), 1);
        // The stand-in has no discovery to follow.
        let mut stand_in = OutputSet::default();
        let change = stand_in
            .rescan(&crate::allocation::Alloc::new(0), vec![pch()])
            .unwrap();
        assert!(change.added.is_empty() && !change.active_gone);
        assert_eq!(stand_in.entries().len(), 1);
    }

    /// A new output whose name another holds takes its card's number, as
    /// discovery names one; one that still collides, and any past the cap,
    /// is not offered.
    #[test]
    fn a_rescan_refuses_a_taken_name_and_outputs_past_the_cap() {
        let mut set = pair();
        let mut found = vec![
            output(0, 0, "PCH:0", "pch-0", "a"),
            output(1, 0, "Device:0", "device-0", "b"),
            output(3, 0, "pch:0", "pch-0", "c"),
            output(3, 1, "pch:1", "pch-0", "d"),
        ];
        let change = set.rescan(&crate::UNLIMITED, found.clone()).unwrap();
        assert_eq!((change.added, change.refused), (vec![2], 1));
        assert_eq!(set.entries()[2].name, "pch-0.3");
        for card in 10..10 + MAX_OUTPUTS as u32 {
            found.push(output(
                card,
                0,
                &format!("C{card}:0"),
                &format!("c{card}-0"),
                "e",
            ));
        }
        let change = set.rescan(&crate::UNLIMITED, found).unwrap();
        assert_eq!(set.entries().len(), MAX_OUTPUTS);
        assert_eq!(change.added.len(), MAX_OUTPUTS - 3);
        assert_eq!(change.refused, 4);
    }

    /// The human's choices order a fallback, most recent first, then the
    /// rest in discovery order; the latest chosen of those present returns
    /// when it is not the one playing.
    #[test]
    fn choices_order_the_fallback_and_bring_an_output_back() {
        let mut set = OutputSet::discovered(
            &crate::UNLIMITED,
            vec![
                output(0, 0, "A:0", "a-0", "a"),
                output(1, 0, "B:0", "b-0", "b"),
                output(2, 0, "C:0", "c-0", "c"),
            ],
            0,
        )
        .unwrap();
        let order = |set: &OutputSet| (0..4).map(|n| set.preferred(n)).collect::<Vec<_>>();
        assert_eq!(order(&set), [Some(0), Some(1), Some(2), None]);
        let any = |_| true;
        assert_eq!(set.returning(any), None, "nothing chosen");
        set.chosen(&crate::UNLIMITED, 2).unwrap();
        set.chosen(&crate::UNLIMITED, 1).unwrap();
        assert_eq!(order(&set), [Some(1), Some(2), Some(0), None]);
        assert_eq!(set.returning(any), Some(1));
        // B, chosen last, is listed but not fresh, a device that failed:
        // C, chosen before and fresh, returns past it.
        assert_eq!(set.returning(|index| index == 2), Some(2));
        assert_eq!(set.returning(|_| false), None);
        set.chosen(&crate::UNLIMITED, 2).unwrap();
        assert_eq!(order(&set), [Some(2), Some(1), Some(0), None]);
        assert!(set.set_active(2));
        assert_eq!(set.returning(any), None, "it plays");
        assert!(set.set_active(0));
        set.chosen(&crate::UNLIMITED, 1).unwrap();
        assert!(set.set_active(1));
        assert_eq!(
            set.returning(|index| index == 2),
            None,
            "B, chosen later, plays: C fresh does not take over"
        );
        set.chosen(&crate::UNLIMITED, 2).unwrap();
        assert!(set.set_active(2));
        // Gone, the next chosen is the one to return; removal shifts the
        // active place with it.
        assert_eq!(
            set.remove(&crate::UNLIMITED, 1).map(|entry| entry.index),
            Some(1)
        );
        assert_eq!(set.active().index, 2);
        assert!(set.set_active(0));
        assert_eq!(set.returning(any), Some(1), "C, now at 1");
        assert_eq!(order(&set), [Some(1), Some(0), None, None]);
        // The list holds the latest `MAX_OUTPUTS` keys.
        for card in 0..MAX_OUTPUTS as u32 + 1 {
            set.preference.push(format!("X{card}:0"));
        }
        set.preference.truncate(MAX_OUTPUTS);
        set.chosen(&crate::UNLIMITED, 0).unwrap();
        assert_eq!(set.preference.len(), MAX_OUTPUTS);
        assert_eq!(set.preference[0], "A:0");
        assert!(
            set.chosen(&crate::UNLIMITED, 9).is_ok(),
            "no output there, nothing chosen"
        );
    }

    /// A choice, a level or a mute is a change to keep; a write that
    /// changes nothing, a rescan, or choosing what leads already, is not.
    /// The state renders the choices and every level by key, those present
    /// first, and restoring it puts each level back where its key is.
    #[test]
    fn what_is_kept_renders_and_restores_by_key() {
        let mut set = pair();
        let start = set.generation();
        assert!(!set.set_volume(0, VOLUME_NORM));
        assert!(!set.set_muted(0, false));
        set.rescan(&crate::UNLIMITED, vec![output(0, 0, "PCH:0", "pch-0", "a")])
            .unwrap();
        assert_eq!(set.generation(), start, "nothing to keep yet");
        set.rescan(
            &crate::UNLIMITED,
            vec![
                output(0, 0, "PCH:0", "pch-0", "a"),
                output(1, 0, "Device:0", "device-0", "b"),
            ],
        )
        .unwrap();
        assert!(set.set_volume(1, VOLUME_NORM / 2));
        set.chosen(&crate::UNLIMITED, 1).unwrap();
        let after = set.generation();
        assert_eq!(after, start + 2);
        set.chosen(&crate::UNLIMITED, 1).unwrap();
        assert_eq!(set.generation(), after, "it leads already");
        assert!(set.set_muted(0, true));
        set.chosen(&crate::UNLIMITED, 0).unwrap();
        assert_eq!(set.generation(), after + 2);
        // Gone, its level is still kept, after those present.
        set.rescan(&crate::UNLIMITED, vec![output(0, 0, "PCH:0", "pch-0", "a")])
            .unwrap();
        let text = set.state_text(&crate::UNLIMITED).unwrap();
        assert_eq!(
            text,
            "td-audio-state 1\nprefer\tPCH:0\nprefer\tDevice:0\n\
             level\tPCH:0\t65536\t1\nlevel\tDevice:0\t32768\t0\n"
        );
        // A daemon started afresh, with Device back: each level is where
        // its key is, the choices lead in their order, and nothing is new
        // to write.
        let mut fresh = pair();
        let generation = fresh.generation();
        fresh.restore(
            &crate::UNLIMITED,
            crate::state::parse(&crate::UNLIMITED, &text).unwrap(),
        );
        assert_eq!(fresh.generation(), generation);
        assert_eq!(
            levels(&fresh),
            [
                (0, "pch-0", VOLUME_NORM, true),
                (1, "device-0", VOLUME_NORM / 2, false)
            ]
        );
        assert_eq!(fresh.preferred(0), Some(0));
        assert_eq!(fresh.state_text(&crate::UNLIMITED).unwrap(), text);
        // Without Device, its level waits for it.
        let mut alone = OutputSet::discovered(
            &crate::UNLIMITED,
            vec![output(0, 0, "PCH:0", "pch-0", "a")],
            0,
        )
        .unwrap();
        alone.restore(
            &crate::UNLIMITED,
            crate::state::parse(&crate::UNLIMITED, &text).unwrap(),
        );
        let change = alone
            .rescan(
                &crate::UNLIMITED,
                vec![
                    output(0, 0, "PCH:0", "pch-0", "a"),
                    output(1, 0, "Device:0", "device-0", "b"),
                ],
            )
            .unwrap();
        assert_eq!(change.added, [1]);
        assert_eq!(levels(&alone)[1], (1, "device-0", VOLUME_NORM / 2, false));
        // The stand-in keeps nothing.
        let mut stand_in = OutputSet::default();
        stand_in.restore(
            &crate::UNLIMITED,
            crate::state::parse(&crate::UNLIMITED, &text).unwrap(),
        );
        assert_eq!(stand_in.preferred(0), Some(0));
        assert_eq!(
            stand_in.state_text(&crate::UNLIMITED).unwrap(),
            "td-audio-state 1\n"
        );
    }
}
