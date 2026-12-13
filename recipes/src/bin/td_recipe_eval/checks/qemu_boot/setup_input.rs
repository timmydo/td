//! Drives the live installer wizard with physical keys: once the live
//! session says the wizard is ready, each step waits until td-setup's boot
//! evidence says it showed a page state with every one of the step's
//! fields, after every state it acted on, and then acts through the
//! guest keyboard. Return on the settled review confirms installation.
//! The guest learns nothing from the host but keys.

use super::recovery_screen::{KeyGlyphs, DIGITS};
use super::update::ppm;
use super::ConsoleEvidence;
use super::{native_console, native_input};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use std::{fs::File, os::unix::net::UnixDatagram, time::SystemTime};
use td_engine::allocation::Alloc;

/// How long a state may take to follow its key, or the ready marker, under
/// TCG: a review reads the medium's deployment, the rest is one frame.
pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a consented installation may take under TCG, until the
/// compositor says it finished.
pub(crate) const INSTALL_TIMEOUT: Duration = Duration::from_secs(1800);

/// How long the recovery-key page may take to show a key the oracle reads,
/// once td-setup said it showed it, and how often it is captured.
const KEY_SHOWN_TIMEOUT: Duration = Duration::from_secs(60);
/// How long one keystroke or capture may take on td-vmm's sockets.
const INPUT_TIMEOUT: Duration = Duration::from_secs(30);
const KEY_SHOWN_INTERVAL: Duration = Duration::from_millis(500);

/// The recovery key as the oracle read it from the display, its digits
/// zeroed on drop. Only `Act::ReadKey` fills it, and the host's later
/// legs use it: the wizard never has any of it typed.
#[derive(Default)]
pub(crate) struct ReadKey {
    digits: Option<Box<[u8; DIGITS]>>,
}

impl Drop for ReadKey {
    fn drop(&mut self) {
        if let Some(digits) = self.digits.as_mut() {
            digits.fill(0);
            std::hint::black_box(&digits);
        }
    }
}

impl ReadKey {
    /// The digits read, moved out.
    pub(crate) fn take(&mut self) -> Option<Box<[u8; DIGITS]>> {
        self.digits.take()
    }
}

/// Where the read key is kept between the steps that read and type it.
pub(crate) type KeyCell = Rc<RefCell<ReadKey>>;

pub(crate) enum Act {
    /// Press each key alone, in turn.
    Keys(Vec<&'static str>),
    /// Read the recovery key from the display with these references into
    /// the cell, then press Return to go on to say it is kept.
    ReadKey(Rc<KeyGlyphs>, KeyCell),
}

/// Once td-setup says it showed a state holding every space-separated
/// field of `shown`, within `within` of the previous step's act, act.
pub(crate) struct SetupStep {
    pub(crate) shown: String,
    pub(crate) act: Act,
    /// The target must have taken no write when the state is shown.
    pub(crate) untouched: bool,
    pub(crate) within: Duration,
}

impl SetupStep {
    pub(crate) fn press(shown: String, key: &'static str) -> Self {
        Self {
            shown,
            act: Act::Keys(vec![key]),
            untouched: false,
            within: STEP_TIMEOUT,
        }
    }
}

const LETTERS: [&str; 26] = [
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s",
    "t", "u", "v", "w", "x", "y", "z",
];

/// The keys that type `text` on td's US keymap: lower-case letters, `-`
/// and `/`, the closed set the wizard's oracle needs.
pub(crate) fn typed(text: &str) -> Result<Vec<&'static str>, String> {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' => LETTERS
                .get(usize::from(byte - b'a'))
                .copied()
                .ok_or_else(|| "letter outside the alphabet".to_string()),
            b'-' => Ok("minus"),
            b'/' => Ok("slash"),
            _ => Err(format!("{text:?} escapes the wizard oracle's typed set")),
        })
        .collect()
}

/// Whether `state` holds every field of `wanted`, each whole.
pub(super) fn matches(state: &str, wanted: &str) -> bool {
    let fields: Vec<&str> = state.split(' ').collect();
    wanted.split(' ').all(|field| fields.contains(&field))
}

/// How long the guest may take, once the wizard's restart is asked for,
/// to tear down in order and exit td-vmm.
pub(super) const RESTART_TIMEOUT: Duration = Duration::from_secs(600);

/// After the script's last key: td-setup saying its restart was refused or
/// can no longer be asked for, a lost evidence line, or a guest still up
/// past `RESTART_TIMEOUT`, fails the boot.
pub(super) fn restart_progress(
    evidence: &ConsoleEvidence,
    asked: Instant,
    now: Instant,
) -> Result<(), String> {
    if let Some(lost) = &evidence.td_setup_lost {
        return Err(lost.clone());
    }
    if let Some((_, state)) = evidence.td_setup_shown.iter().find(|(_, shown)| {
        matches(shown, "page=complete end=refused")
            || matches(shown, "page=complete end=unavailable")
    }) {
        return Err(format!("td-setup showed {state:?}"));
    }
    if now.saturating_duration_since(asked) > RESTART_TIMEOUT {
        return Err(format!(
            "the guest did not restart within {}s",
            RESTART_TIMEOUT.as_secs()
        ));
    }
    Ok(())
}

const DIGIT_KEYS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];

/// The key that types `byte` at a console on td's US keymap: a digit, a
/// lower-case letter, a hyphen or a space.
pub(super) fn console_key(byte: u8) -> Option<&'static str> {
    match byte {
        b'0'..=b'9' => DIGIT_KEYS.get(usize::from(byte - b'0')).copied(),
        b'a'..=b'z' => LETTERS.get(usize::from(byte - b'a')).copied(),
        b'-' => Some("minus"),
        b' ' => Some("spc"),
        _ => None,
    }
}

fn after(now: Instant, wait: Duration) -> Result<Instant, String> {
    now.checked_add(wait)
        .ok_or_else(|| "wizard drive deadline overflow".to_string())
}

/// The decision one capture makes in `attention`, at `now`.
pub(super) struct SetupInputController<'a> {
    controls: Controls<'a>,
    script: &'a [SetupStep],
    step: usize,
    /// Evidence lines already acted on; a step matches only a later one.
    consumed: usize,
    /// When the state awaited became due: the ready marker, or an act.
    since: Option<Instant>,
}

/// td-vmm's keyboard and screen sockets and the installer's target disk.
struct Controls<'a> {
    tx: UnixDatagram,
    keyboard: &'a std::path::Path,
    screen: &'a std::path::Path,
    target: File,
}

impl<'a> SetupInputController<'a> {
    pub(super) fn native(
        admission: &Alloc,
        keyboard: &'a std::path::Path,
        screen: &'a std::path::Path,
        target: File,
        script: &'a [SetupStep],
    ) -> Result<Self, String> {
        // Every accepted write to this regular-file backing updates its mtime,
        // including a write of identical bytes. Wind it back before boot.
        target.set_modified(SystemTime::UNIX_EPOCH).map_err(|e| {
            native_console::error(admission, "set installer disk write baseline", e)
        })?;
        let tx = UnixDatagram::unbound()
            .map_err(|e| native_console::error(admission, "create keyboard sender", e))?;
        Ok(Self::with_controls(
            Controls {
                tx,
                keyboard,
                screen,
                target,
            },
            script,
        ))
    }
    fn with_controls(controls: Controls<'a>, script: &'a [SetupStep]) -> Self {
        Self {
            controls,
            script,
            step: 0,
            consumed: 0,
            since: None,
        }
    }

    /// Acts on every step whose state td-setup has since said; true once
    /// the whole script has run.
    pub(super) fn progress(
        &mut self,
        admission: &Alloc,
        evidence: &ConsoleEvidence,
    ) -> Result<bool, String> {
        self.progress_at(admission, evidence, Instant::now())
    }

    pub(super) fn progress_at(
        &mut self,
        admission: &Alloc,
        evidence: &ConsoleEvidence,
        now: Instant,
    ) -> Result<bool, String> {
        if let Some(lost) = &evidence.td_setup_lost {
            return Err(lost.clone());
        }
        if !evidence.target {
            return Ok(false);
        }
        self.since.get_or_insert(now);
        // No script waits on a failed or unknown installation.
        if let Some((_, state)) = evidence
            .td_setup_shown
            .iter()
            .skip(self.consumed)
            .find(|(_, shown)| matches(shown, "page=failed") || matches(shown, "page=unknown"))
        {
            return Err(format!("td-setup showed {state:?}"));
        }
        while let Some(step) = self.script.get(self.step) {
            let Some(found) = evidence
                .td_setup_shown
                .iter()
                .skip(self.consumed)
                .position(|(_, shown)| matches(shown, &step.shown))
            else {
                // A key that never showed its state, taken by another
                // window or lost, fails here rather than at the ceiling.
                let since = self.since.unwrap_or(now);
                if now.saturating_duration_since(since) > step.within {
                    return Err(format!(
                        "td-setup did not show {:?} within {}s",
                        step.shown,
                        step.within.as_secs()
                    ));
                }
                return Ok(false);
            };
            self.consumed = self
                .consumed
                .checked_add(found)
                .and_then(|index| index.checked_add(1))
                .ok_or("setup evidence index overflow")?;
            if step.untouched && self.target_written(admission)? {
                return Err(native_console::error(
                    admission,
                    "installer disk",
                    "written before wizard consent",
                ));
            }
            match &step.act {
                Act::Keys(keys) if keys.is_empty() => {}
                Act::Keys(keys) => {
                    // Both consent pages reject Return during their 500 ms
                    // display-settle interval, including key acknowledgement.
                    if (step.shown.starts_with("page=review ")
                        || step.shown == "page=recovery step=kept")
                        && keys.contains(&"ret")
                    {
                        std::thread::sleep(Duration::from_millis(600));
                    }
                    let deadline = after(Instant::now(), INPUT_TIMEOUT)?;
                    for key in keys {
                        self.press_until(admission, key, deadline)?;
                    }
                }
                Act::ReadKey(glyphs, cell) => {
                    let digits = self.read_key(admission, glyphs)?;
                    cell.borrow_mut().digits = Some(digits);
                    self.press(admission, "ret")?;
                }
            }
            self.step = self.step.saturating_add(1);
            self.since = Some(now);
        }
        Ok(true)
    }

    fn press_until(
        &mut self,
        admission: &Alloc,
        key: &str,
        deadline: Instant,
    ) -> Result<(), String> {
        let Controls { tx, keyboard, .. } = &self.controls;
        native_input::key(admission, tx, keyboard, &[key], deadline)
    }
    fn press(&mut self, admission: &Alloc, key: &str) -> Result<(), String> {
        self.press_until(admission, key, after(Instant::now(), INPUT_TIMEOUT)?)
    }

    /// The recovery key the display shows, read with `glyphs` from
    /// captures until one shows it: a misread fails at once.
    fn read_key(
        &mut self,
        admission: &Alloc,
        glyphs: &KeyGlyphs,
    ) -> Result<Box<[u8; DIGITS]>, String> {
        let until = after(Instant::now(), KEY_SHOWN_TIMEOUT)?;
        let mut capture = Vec::new();
        loop {
            self.screen(admission, &mut capture)?;
            if let Some(digits) = glyphs.read(ppm(&capture)?)? {
                return Ok(Box::new(digits));
            }
            if Instant::now() > until {
                return Err(format!(
                    "the recovery-key page showed no key the oracle could read within {}s",
                    KEY_SHOWN_TIMEOUT.as_secs()
                ));
            }
            std::thread::sleep(KEY_SHOWN_INTERVAL);
        }
    }

    /// The display as td-vmm scans it out now.
    fn screen(&mut self, admission: &Alloc, bytes: &mut Vec<u8>) -> Result<(), String> {
        let deadline = after(Instant::now(), INPUT_TIMEOUT)?;
        native_console::screen(admission, self.controls.screen, deadline, bytes)
    }

    fn target_written(&mut self, admission: &Alloc) -> Result<bool, String> {
        self.controls
            .target
            .metadata()
            .and_then(|m| m.modified())
            .map(|mtime| mtime != SystemTime::UNIX_EPOCH)
            .map_err(|e| native_console::error(admission, "stat installer disk", e))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn setup_steps_match_only_states_said_after_the_last_acted_on(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let step = |shown: &str| SetupStep {
            shown: shown.into(),
            act: Act::Keys(Vec::new()),
            untouched: false,
            within: STEP_TIMEOUT,
        };
        let script = [step("page=a"), step("page=b")];
        let dir = super::super::release_delivery::fixture_temp::TempDir::new("td-setup-steps")?;
        let disk = File::create_new(dir.path().join("disk"))?;
        let admission = Alloc::UNLIMITED;
        let controller = || {
            SetupInputController::native(
                &admission,
                dir.path(),
                dir.path(),
                disk.try_clone().unwrap(),
                &script,
            )
            .unwrap()
        };
        let mut first = controller();
        let mut evidence = ConsoleEvidence::default();
        evidence.td_setup_shown = vec![(1, "page=a".into())];
        // Nothing is driven before the live session says it is ready.
        assert_eq!(first.progress(&admission, &evidence), Ok(false));
        assert_eq!(
            first.script.get(first.step).map(|s| s.shown.as_str()),
            Some("page=a")
        );
        evidence.target = true;
        evidence.td_setup_shown.clear();
        assert_eq!(first.progress(&admission, &evidence), Ok(false));
        // `b` said before `a` does not answer the step after `a`.
        evidence.td_setup_shown = vec![(1, "page=b".into()), (2, "page=a".into())];
        assert_eq!(first.progress(&admission, &evidence), Ok(false));
        assert_eq!(
            first.script.get(first.step).map(|s| s.shown.as_str()),
            Some("page=b")
        );
        evidence.td_setup_shown.push((3, "page=b extra=1".into()));
        assert_eq!(first.progress(&admission, &evidence), Ok(true));
        assert_eq!(first.script.get(first.step).map(|s| s.shown.as_str()), None);
        // A state that does not follow within the step timeout fails.
        let mut later = controller();
        let mut waiting = ConsoleEvidence::default();
        waiting.target = true;
        let start = Instant::now();
        assert_eq!(later.progress_at(&admission, &waiting, start), Ok(false));
        assert_eq!(
            later.progress_at(&admission, &waiting, start + Duration::from_secs(300)),
            Ok(false)
        );
        assert!(later
            .progress_at(&admission, &waiting, start + Duration::from_secs(301))
            .unwrap_err()
            .contains("did not show \"page=a\" within 300s"));
        // A failed or unknown installation fails the drive at once; the
        // states before it do not.
        for state in ["page=failed", "page=unknown"] {
            let mut later = controller();
            let mut failed = ConsoleEvidence::default();
            failed.target = true;
            failed.td_setup_shown = vec![(1, "page=a".into()), (2, state.into())];
            assert!(later
                .progress(&admission, &failed)
                .unwrap_err()
                .contains(state));
            let mut later = controller();
            failed.td_setup_shown = vec![(1, "page=a".into())];
            assert_eq!(later.progress(&admission, &failed), Ok(false));
        }
        // A lost line fails the drive at once.
        let mut later = controller();
        evidence.td_setup_lost = Some("lost".into());
        assert!(later.progress(&admission, &evidence).is_err());
        // A step's every token must be the state's.
        assert!(matches("page=a x=1 y=2", "page=a y=2"));
        assert!(!matches("page=a x=1", "page=a x=12"));
        assert!(!matches("page=ab", "page=a"));
        Ok(())
    }

    /// The console's keys are a closed set td-vmm's keyboard can type.
    #[test]
    fn console_keys_are_a_closed_set() {
        assert_eq!(console_key(b'0'), Some("0"));
        assert_eq!(console_key(b'9'), Some("9"));
        assert_eq!(console_key(b'r'), Some("r"));
        assert_eq!(console_key(b'-'), Some("minus"));
        assert_eq!(console_key(b' '), Some("spc"));
        for byte in [b'A', b'\n', b'/', b'_', 0x80] {
            assert_eq!(console_key(byte), None, "{byte}");
        }
        for byte in (b'0'..=b'9').chain(b'a'..=b'z').chain([b'-', b' ']) {
            let key = console_key(byte).unwrap();
            assert!(native_input::scan(key).is_some(), "{key}");
        }
    }
    #[test]
    fn native_disk_witness_detects_a_write_of_identical_bytes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::FileExt;
        let dir = super::super::release_delivery::fixture_temp::TempDir::new("td-setup-disk")?;
        let path = dir.path().join("disk");
        let disk = File::create_new(&path)?;
        disk.write_all_at(&[0x5a], 0)?;
        let mut controls = SetupInputController::native(
            &Alloc::UNLIMITED,
            dir.path(),
            dir.path(),
            disk.try_clone()?,
            &[],
        )?;
        assert!(!controls.target_written(&Alloc::UNLIMITED)?);
        let mut byte = [0];
        disk.read_exact_at(&mut byte, 0)?;
        assert!(!controls.target_written(&Alloc::UNLIMITED)?);
        disk.write_all_at(&byte, 0)?;
        assert!(controls.target_written(&Alloc::UNLIMITED)?);
        Ok(())
    }

    #[test]
    fn a_restart_asked_for_fails_on_refusal_loss_or_its_bound() {
        let asked = Instant::now();
        let shown = |extra: Option<String>| {
            let mut evidence = ConsoleEvidence::default();
            evidence
                .td_setup_shown
                .push((1, "page=complete choice=restart end=offered".into()));
            evidence
                .td_setup_shown
                .push((2, "page=complete choice=restart end=asked-restart".into()));
            evidence
                .td_setup_shown
                .extend(extra.map(|state| (3, state)));
            evidence
        };
        let evidence = shown(None);
        assert_eq!(restart_progress(&evidence, asked, asked), Ok(()));
        let late = asked + RESTART_TIMEOUT + Duration::from_secs(1);
        assert!(restart_progress(&evidence, asked, late)
            .unwrap_err()
            .contains("did not restart"));
        for (choice, ended) in [
            ("restart", "refused"),
            ("poweroff", "refused"),
            ("restart", "unavailable"),
            ("poweroff", "unavailable"),
        ] {
            let evidence = shown(Some(format!("page=complete choice={choice} end={ended}")));
            assert!(restart_progress(&evidence, asked, asked)
                .unwrap_err()
                .contains(ended));
        }
        let mut lost = shown(None);
        lost.td_setup_lost = Some("td-setup's evidence line 3 was lost".into());
        assert!(restart_progress(&lost, asked, asked).is_err());
    }
}
