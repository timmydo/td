//! Prepare a whole volume change before showing it to the user.
use crate::{Job, Level, Snapshot, Target};
use td_alloc::Reservations;
use td_pulse_protocol::client::{MAX_MIC_PERCENT, MAX_PERCENT};

use crate::rows::Row;

pub(crate) fn max_percent(microphone: bool) -> u32 {
    if microphone {
        MAX_MIC_PERCENT
    } else {
        MAX_PERCENT
    }
}

/// One step of a level, in whole percent.
pub const STEP: u32 = 5;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Action {
    Step(bool),
    Toggle,
    Activate,
}

impl Row<'_> {
    /// The pending switch still shows the old master's level. A step from
    /// that level would apply to the newly chosen output.
    pub fn adjustable(
        &self,
        admission: &impl Reservations,
        choosing: bool,
    ) -> Result<Option<(Target, Level)>, td_alloc::Error> {
        if choosing && matches!(self, Self::Master(_)) {
            return Ok(None);
        }
        let Some(level) = self.level() else {
            return Ok(None);
        };
        Ok(Some((
            self.target(admission).ok_or(td_alloc::Error)?,
            level,
        )))
    }

    /// Prepare every job before showing any part of the gesture.
    pub fn prepare(
        &self,
        admission: &impl Reservations,
        choosing: bool,
        action: Action,
    ) -> Result<Option<(Job, Option<Job>)>, td_alloc::Error> {
        match self {
            Self::Output(output) if action == Action::Activate && !output.playing => {
                let name = td_alloc::string_in(admission, &output.name)?;
                return Ok(Some((Job::Choose(name), None)));
            }
            _ => {}
        }
        let Some((target, level)) = self.adjustable(admission, choosing)? else {
            return Ok(None);
        };
        let jobs = match action {
            Action::Step(up) => set_level(
                admission,
                target,
                crate::step(level.percent, up, STEP, self.max_percent()),
                level.muted,
            )
            .ok_or(td_alloc::Error)?,
            Action::Toggle | Action::Activate => (Job::Mute(target, !level.muted), None),
        };
        Ok(Some(jobs))
    }
}

impl Job {
    pub fn copy_in(&self, admission: &impl Reservations) -> Option<Self> {
        Some(match self {
            Job::Choose(name) => Job::Choose(td_alloc::string_in(admission, name).ok()?),
            Job::Level(target, percent) => Job::Level(copy(admission, target)?, *percent),
            Job::Mute(target, muted) => Job::Mute(copy(admission, target)?, *muted),
        })
    }
}

fn copy(admission: &impl Reservations, target: &Target) -> Option<Target> {
    Some(match target {
        Target::Master => Target::Master,
        Target::Microphone => Target::Microphone,
        Target::App(name) => Target::App(td_alloc::string_in(admission, name).ok()?),
    })
}

/// Set the new level before unmuting so the old volume is never heard.
pub fn set_level(
    admission: &impl Reservations,
    target: Target,
    percent: u32,
    was_muted: bool,
) -> Option<(Job, Option<Job>)> {
    // A gain change must never enable a muted microphone.
    let microphone = matches!(target, Target::Microphone);
    let unmute = if was_muted && !microphone {
        Some(Job::Mute(copy(admission, &target)?, false))
    } else {
        None
    };
    Some((
        Job::Level(target, percent.min(max_percent(microphone))),
        unmute,
    ))
}

/// `job` as the snapshot will show it once the daemon has applied it.
pub fn show(snapshot: &mut Snapshot, job: &Job) {
    match job {
        Job::Choose(name) => {
            for output in &mut snapshot.outputs {
                output.playing = &output.name == name;
            }
        }
        Job::Level(target, percent) => {
            if let Some(level) = level_of(snapshot, target) {
                level.percent = *percent;
            }
        }
        Job::Mute(target, muted) => {
            if let Some(level) = level_of(snapshot, target) {
                level.muted = *muted;
            }
        }
    }
}

fn level_of<'a>(snapshot: &'a mut Snapshot, target: &Target) -> Option<&'a mut Level> {
    match target {
        Target::Master => snapshot.master.as_mut(),
        Target::Microphone => snapshot.microphone.as_mut(),
        Target::App(name) => snapshot
            .apps
            .iter_mut()
            .find(|app| &app.name == name)
            .map(|app| &mut app.level),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_switch_blocks_only_the_master() {
        let a = &td_alloc::Alloc::new(0);
        let master = Row::Master(Level {
            percent: 25,
            muted: false,
        });
        for action in [Action::Step(true), Action::Toggle, Action::Activate] {
            assert_eq!(master.prepare(a, true, action), Ok(None));
        }
        assert_eq!(
            Row::Microphone(Level {
                percent: 100,
                muted: true
            })
            .prepare(a, true, Action::Activate),
            Ok(Some((Job::Mute(Target::Microphone, false), None)))
        );
        let output = crate::Output {
            name: "usb".into(),
            label: "".into(),
            playing: false,
        };
        let row = Row::Output(&output);
        assert_eq!(row.prepare(a, true, Action::Toggle), Ok(None));
        assert_eq!(row.prepare(a, true, Action::Activate), Err(td_alloc::Error));
        for allowance in [1, usize::MAX] {
            assert_eq!(
                row.prepare(&td_alloc::Alloc::new(allowance), true, Action::Activate),
                Ok(Some((Job::Choose("usb".into()), None)))
            );
        }
    }

    #[test]
    fn muted_app_step_needs_both_targets() {
        let app = crate::AppLevel {
            name: "radio".into(),
            label: "".into(),
            level: Level {
                percent: 10,
                muted: true,
            },
        };
        for allowance in [0, 1, 2, usize::MAX] {
            let jobs =
                Row::App(&app).prepare(&td_alloc::Alloc::new(allowance), true, Action::Step(true));
            if allowance < 2 {
                assert_eq!(jobs, Err(td_alloc::Error));
            } else {
                assert_eq!(
                    jobs,
                    Ok(Some((
                        Job::Level(Target::App("radio".into()), 15),
                        Some(Job::Mute(Target::App("radio".into()), false))
                    )))
                );
            }
        }
    }

    #[test]
    fn adjusting_a_muted_microphone_never_unmutes_it() {
        let admission = td_alloc::Alloc::UNLIMITED;
        for (percent, expected) in [(0, 0), (105, 105), (u32::MAX, 150)] {
            assert_eq!(
                set_level(&admission, Target::Microphone, percent, true),
                Some((Job::Level(Target::Microphone, expected), None))
            );
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_muted_step_is_bounded_before_the_unmute() {
        let mut snapshot = Snapshot {
            master: Some(Level {
                percent: 10,
                muted: true,
            }),
            ..Snapshot::default()
        };
        let result = set_level(&td_alloc::Alloc::UNLIMITED, Target::Master, u32::MAX, true);
        let (level, unmute) = result.unwrap();
        show(&mut snapshot, &level);
        assert_eq!(
            snapshot.master,
            Some(Level {
                percent: MAX_PERCENT,
                muted: true
            })
        );
        show(&mut snapshot, &unmute.unwrap());
        assert_eq!(
            snapshot.master,
            Some(Level {
                percent: MAX_PERCENT,
                muted: false
            })
        );
    }
}
