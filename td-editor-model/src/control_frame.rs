//! Native input/redraw generations and immutable submitted/callback snapshots.

use crate::{Error, Result};
use td_widgets::editor::Controller;
use td_widgets::editor_render::Geometry;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stamp {
    generation: u64,
    controller: u64,
    tab: u64,
    revision: u64,
    geometry: Geometry,
}

impl Stamp {
    pub fn generation(self) -> u64 {
        self.generation
    }
}

/// An absent wire value is a single dash.
pub struct Optional<T>(pub Option<T>);

impl<T: core::fmt::Display> core::fmt::Display for Optional<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match &self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("-"),
        }
    }
}

impl core::fmt::Display for Stamp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (width, height) = self.geometry.dimensions();
        write!(
            f,
            "{},{},{},{},{width},{height},{}",
            self.generation,
            self.controller,
            self.tab,
            self.revision,
            self.geometry.scale().value(),
        )
    }
}

pub struct Frames {
    requested: Option<u64>,
    input: Option<u64>,
    submitted: Option<Stamp>,
    completed: Option<Stamp>,
    dirty: bool,
}

impl Default for Frames {
    fn default() -> Self {
        Self::new(core::num::NonZeroU64::MIN)
    }
}

impl Frames {
    /// Start both fences at the same nonzero generation before the first draw.
    pub fn new(initial: core::num::NonZeroU64) -> Self {
        Self {
            requested: Some(initial.get()),
            input: Some(initial.get()),
            submitted: None,
            completed: None,
            dirty: true,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Overflow poisons the window; the adapter must exit, never wrap a fence.
    pub fn invalidate(&mut self, changed: bool) {
        if changed {
            self.input = self.input.and_then(|n| n.checked_add(1));
        }
        self.invalidate_caret(changed);
    }

    /// Only the controller's clock-only caret transition may skip input fencing.
    pub fn invalidate_caret(&mut self, changed: bool) {
        if changed {
            self.requested = self.requested.and_then(|n| n.checked_add(1));
            self.dirty = true;
        }
    }

    /// Either counter's exhaustion stops input and presentation progress.
    pub fn generation(&self) -> Result<u64> {
        self.input.ok_or(Error::Exhausted)?;
        self.requested.ok_or(Error::Exhausted)
    }

    pub fn input_generation(&self) -> Result<u64> {
        self.requested.ok_or(Error::Exhausted)?;
        self.input.ok_or(Error::Exhausted)
    }

    pub fn capture(&self, ui: &Controller) -> Result<Stamp> {
        let generation = self.generation()?;
        let tab = ui.editor().active().unwrap_or(0);
        let revision = if tab == 0 {
            0
        } else {
            ui.editor().document(tab)?.revision()
        };
        Ok(Stamp {
            generation,
            controller: ui.generation(),
            tab,
            revision,
            geometry: ui.geometry(),
        })
    }

    pub fn submit(&mut self, stamp: Stamp) -> Result<()> {
        if stamp.generation() != self.generation()? {
            return Err(Error::StaleRevision);
        }
        self.submitted = Some(stamp);
        self.dirty = false;
        Ok(())
    }

    /// Called only for the outstanding main-surface callback, not a release.
    pub fn complete(&mut self) -> Result<()> {
        self.generation()?;
        self.completed = Some(self.submitted.ok_or(Error::Protocol)?);
        Ok(())
    }

    pub fn wait(&self, target: u64) -> Result<Option<Stamp>> {
        if target == 0 || target > self.generation()? {
            return Err(Error::InvalidArgument);
        }
        Ok(self.completed.filter(|stamp| stamp.generation >= target))
    }

    pub fn write_fields(&self, fields: &mut td_widgets::control::Reply<'_>) -> Result<()> {
        write!(
            fields,
            "input-generation={}\twindow-generation={}\tframe-submitted={}\tframe-completed={}",
            self.input_generation()?,
            self.generation()?,
            Optional(self.submitted),
            Optional(self.completed),
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn fields(&self) -> Result<String> {
        let mut out = String::new();
        self.write_fields(&mut td_widgets::control::Reply::new(&mut out))?;
        Ok(out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_widgets::editor::Event;
    use td_widgets::editor_model::Command;

    #[test]
    fn callbacks_retain_rendered_revision_not_the_newer_controller() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(b"a")).unwrap();
        let mut frames = Frames::default();
        let old = frames.capture(&ui).unwrap();
        frames.submit(old).unwrap();
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Insert("b".into()),
        })
        .unwrap();
        frames.invalidate(true);
        assert_eq!(frames.wait(1), Ok(None));
        frames.complete().unwrap();
        assert_eq!(frames.wait(1), Ok(Some(old)));
        assert_eq!(frames.wait(2), Ok(None));
        assert_eq!(old.revision, 0);
        let new = frames.capture(&ui).unwrap();
        assert_eq!(new.revision, 1);
        frames.submit(new).unwrap();
        assert_eq!(frames.wait(2), Ok(None));
        frames.complete().unwrap();
        assert_eq!(frames.wait(2), Ok(Some(new)));
        assert_eq!(frames.wait(1), Ok(Some(new)));
    }

    #[test]
    fn snapshot_fields_are_fixed_and_empty_documents_are_explicit() {
        let ui = Controller::default();
        let mut frames = Frames::default();
        assert_eq!(
            frames.fields().unwrap(),
            "input-generation=1\twindow-generation=1\tframe-submitted=-\tframe-completed=-"
        );
        let stamp = frames.capture(&ui).unwrap();
        assert_eq!(stamp.to_string(), "1,0,0,0,800,600,1");
        frames.submit(stamp).unwrap();
        assert_eq!(
            frames.fields().unwrap(),
            "input-generation=1\twindow-generation=1\tframe-submitted=1,0,0,0,800,600,1\tframe-completed=-"
        );
        frames.complete().unwrap();
        assert_eq!(frames.fields().unwrap(), "input-generation=1\twindow-generation=1\tframe-submitted=1,0,0,0,800,600,1\tframe-completed=1,0,0,0,800,600,1");
    }

    #[test]
    fn caret_only_damage_preserves_input_but_not_frame_fences() {
        let ui = Controller::default();
        let mut frames = Frames::default();
        let stamp = frames.capture(&ui).unwrap();
        frames.submit(stamp).unwrap();
        frames.invalidate_caret(false);
        assert!(!frames.is_dirty());
        for generation in 2..=8 {
            frames.invalidate_caret(true);
            assert_eq!(frames.input_generation(), Ok(1));
            assert_eq!(frames.generation(), Ok(generation));
            assert!(frames.is_dirty());
        }
        assert_eq!(frames.submit(stamp), Err(Error::StaleRevision));
        frames.complete().unwrap();
        assert_eq!(frames.wait(1), Ok(Some(stamp)));
        assert_eq!(frames.wait(2), Ok(None));
        frames.invalidate(false);
        assert_eq!(frames.input_generation(), Ok(1));
        frames.invalidate(true);
        assert_eq!(frames.input_generation(), Ok(2));
        assert_eq!(frames.generation(), Ok(9));
    }

    #[test]
    fn either_counter_exhaustion_permanently_poisons_both_fences() {
        for input in [false, true] {
            let mut frames = Frames::default();
            if input {
                frames.input = Some(u64::MAX);
                frames.invalidate(true);
            } else {
                frames.requested = Some(u64::MAX);
                frames.invalidate_caret(true);
            }
            for _ in 0..2 {
                assert_eq!(frames.input_generation(), Err(Error::Exhausted));
                assert_eq!(frames.generation(), Err(Error::Exhausted));
                assert_eq!(frames.fields(), Err(Error::Exhausted));
                assert_eq!(
                    frames.capture(&Controller::default()),
                    Err(Error::Exhausted)
                );
                frames.invalidate(true);
                frames.invalidate_caret(true);
            }
        }
    }

    #[test]
    fn generations_do_not_wrap_and_native_only_damage_changes_the_fence() {
        let ui = Controller::default();
        let mut frames = Frames::default();
        assert_eq!(frames.wait(0), Err(Error::InvalidArgument));
        assert_eq!(frames.wait(2), Err(Error::InvalidArgument));
        assert_eq!(frames.complete(), Err(Error::Protocol));
        let before = frames.capture(&ui).unwrap();
        frames.invalidate(false);
        assert_eq!(frames.capture(&ui).unwrap(), before);
        frames.invalidate(true);
        let after = frames.capture(&ui).unwrap();
        assert_eq!(after.controller, before.controller);
        assert_eq!(after.generation, before.generation + 1);
        assert_eq!(frames.submit(before), Err(Error::StaleRevision));
        frames.requested = Some(u64::MAX);
        frames.invalidate(true);
        assert_eq!(frames.generation(), Err(Error::Exhausted));
        assert_eq!(frames.wait(1), Err(Error::Exhausted));
        assert_eq!(frames.capture(&ui), Err(Error::Exhausted));
        assert_eq!(frames.complete(), Err(Error::Exhausted));
        frames.invalidate(true);
        assert_eq!(frames.generation(), Err(Error::Exhausted));
    }
}
