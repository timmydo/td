//! Prepare a whole volume change before showing it to the user.
use crate::{Job, Level, Snapshot, Target};
use td_alloc::Reservations;
use td_pulse_protocol::client::MAX_PERCENT;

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
    // The microphone has only a mute switch. A step must never unmute it.
    if matches!(target, Target::Microphone) {
        return None;
    }
    let unmute = if was_muted {
        Some(Job::Mute(copy(admission, &target)?, false))
    } else {
        None
    };
    Some((Job::Level(target, percent.min(MAX_PERCENT)), unmute))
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
        Job::Mute(Target::Microphone, muted) => {
            if snapshot.microphone.is_some() {
                snapshot.microphone = Some(*muted);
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
        Target::Microphone => None,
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
    fn microphone_has_no_level_gesture() {
        assert!(set_level(&td_alloc::Alloc::UNLIMITED, Target::Microphone, 0, true).is_none());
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
