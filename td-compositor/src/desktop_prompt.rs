//! Seat adapter for the desktop prompt. Privileged effects run here only
//! after checking the current seat, destination and live task.
use super::*;
use crate::screenshot::{CommandSight, COMMAND_ARMS};

fn valid_field(field: &[u8]) -> bool {
    let text = field.split(|b| *b == 0).next().unwrap_or_default();
    text.iter().all(|b| (32..=126).contains(b))
        && text.iter().any(u8::is_ascii_graphic)
        && field.iter().skip(text.len()).all(|b| *b == 0)
}

fn valid_history(history: &td_agent_prompt::History) -> bool {
    history.iter().all(|turn| {
        let (q, a) = turn.split_at(td_agent_prompt::QUESTION);
        turn.iter().all(|b| *b == 0) || (valid_field(q) && valid_field(a))
    })
}

/// Lays a command out for a display, and whether that is another than
/// before. None when it cannot be shown there. A viewer's keys do not say
/// what it showed when they were pressed, so there a command has one page
/// or none.
fn lay_out(
    approval: &mut td_agent_prompt::Approval,
    size: crate::output::OutputDimensions,
    viewer: bool,
) -> Option<bool> {
    approval
        .count(size.width, size.height)
        .filter(|pages| !viewer || *pages == 1)?;
    approval.lay_out(size.width, size.height)
}

impl Runtime {
    fn copy_prompt(&mut self) -> Result<(), String> {
        self.revalidate_prompt();
        let size = self.desktop_dimensions();
        let Some(p) = self
            .desktop
            .prompt
            .as_ref()
            .or(self.scene.screenshot.prompt.as_ref())
            .filter(|p| p.card.success && p.pending.is_none() && !p.card.paused)
        else {
            return Ok(());
        };
        let (text, target) = if let Some(draft) = &p.card.draft {
            if !draft.fits(size.width, size.height) {
                return Ok(());
            }
            let Some(target) = draft.target else {
                return Ok(());
            };
            (draft.text(), Some(target.surface.key))
        } else {
            (p.card.answer(), None)
        };
        if !text.iter().any(u8::is_ascii_graphic) || self.clipboard_writer.is_none() {
            return Ok(());
        }
        let Ok(bytes) = crate::allocation::copy_vec(&self.admission, text) else {
            return Ok(());
        };
        // A change of client offers the new selection on keyboard enter.
        let focused = self
            .keyboard_target()
            .map(|k| k.client)
            .filter(|client| target.is_none_or(|key| key.client == *client));
        if self
            .own_selection(
                bytes,
                OwnedKind::Text,
                &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"],
                focused,
            )
            .is_ok()
        {
            if let Some(p) = self.prompt_mut() {
                p.card.copied = Some(true);
                p.card.handed_off = target.is_some();
                p.card.paused = target.is_some();
                p.card.draft = None;
            }
            if let Some(key) = target {
                self.desktop.draining_handoff = self.desktop.attached;
                self.focus_surface(key)?;
            }
        }
        Ok(())
    }

    pub(super) fn voice_destination(&self) -> Result<Option<crate::commit::Target>, ()> {
        let Some(key) = self
            .scene
            .focused()
            .filter(|&k| self.scene.app_id(k) == Some("td-desktop"))
        else {
            return Ok(None);
        };
        if self.voice_delivery.is_some() {
            return Err(());
        }
        self.client_resources
            .get(&key.client)
            .and_then(|r| r.2.as_ref())
            .ok_or(())?;
        Ok(Some(crate::commit::Target {
            key,
            generation: self.surface_generation(key),
        }))
    }

    fn begin_voice(&mut self) {
        self.poll_voice_delivery();
        if self.prompt_mut().is_none_or(|p| {
            p.pending.is_some()
                || p.task.is_some()
                || p.apps.is_some()
                || p.card.draft.is_some()
                || p.card.question != [0; td_agent_prompt::QUESTION]
        }) {
            return;
        }
        let destination = self.voice_destination();
        let mut recording = destination
            .ok()
            .and_then(|viewer| crate::screenshot::Recording::start(&self.admission, viewer));
        if let Some(r) = recording.as_mut() {
            r.as_text = self.voice_as_text;
        }
        if let Some(p) = self.prompt_mut() {
            p.local_mic = true;
            p.viewer = destination;
            p.finish(if destination.is_ok() && recording.is_none() {
                b"Microphone unavailable. Check td-audio."
            } else {
                b""
            });
            p.recording = recording;
        }
    }

    pub(crate) fn attach_voice(&mut self, stream: std::os::unix::net::UnixStream) {
        if !self.agent_scene_available() || self.desktop.attached {
            return;
        }
        let queued = self.provider_waiting();
        let target = self.voice_destination();
        if let Some(hands) = self
            .scene
            .screenshot
            .prompt
            .as_mut()
            .filter(|p| target.is_ok() && p.viewer == target && !p.card.paused)
            .and_then(|p| p.hands_free.as_mut())
        {
            let _ = hands.attach(stream, queued);
        }
    }

    pub(super) fn advance_hands_free(&mut self) -> bool {
        let Some(p) = self
            .scene
            .screenshot
            .prompt
            .as_ref()
            .filter(|p| p.hands_free.is_some())
        else {
            return false;
        };
        if p.recording.is_none()
            && (!p.card.success
                || p.card.answer().is_empty()
                || p.card.question != [0; td_agent_prompt::QUESTION]
                || p.task.is_some()
                || p.pending.is_some())
        {
            return false;
        }
        let valid = !p.card.paused
            && self.agent_scene_available()
            && p.viewer.is_ok()
            && p.viewer == self.voice_destination();
        let Some(p) = self.scene.screenshot.prompt.as_mut() else {
            return false;
        };
        let Some(hands) = &mut p.hands_free else {
            return false;
        };
        if valid {
            match hands.sample(p.recording.as_ref()) {
                Ok(None) => return false,
                Ok(Some(b'P')) if p.recording.is_none() => self.restart_voice(true),
                Ok(Some(b'I')) if p.recording.is_some() => return p.speech.take().is_some(),
                Ok(Some(b'S')) if p.recording.is_some() => {
                    p.speech = None;
                    if let Some(r) = &mut p.recording {
                        r.stop();
                    }
                }
                Ok(Some(b'R')) if p.recording.as_ref().is_some_and(|r| r.held.is_some()) => {
                    self.restart_voice(false);
                }
                _ => {
                    p.hands_free = None;
                    p.speech = None;
                }
            }
            return true;
        }
        p.hands_free = None;
        p.speech = None;
        p.recording = None;
        true
    }

    fn restart_voice(&mut self, play: bool) {
        let Some(viewer) = self.scene.screenshot.prompt.as_ref().map(|p| p.viewer) else {
            return;
        };
        let mut mic = viewer.ok().and_then(|v| {
            #[cfg(test)]
            if let Some(stream) = self.next_mic.take() {
                return crate::screenshot::Recording::begin(&self.admission, v, move || {
                    Some(stream)
                });
            }
            crate::screenshot::Recording::start(&self.admission, v)
        });
        if let Some(r) = &mut mic {
            r.as_text = self.voice_as_text;
        }
        let speech = if play && mic.is_some() {
            self.agent_serial
                .checked_add(1)
                .filter(|_| self.wake_agent())
                .map(|id| {
                    self.agent_serial = id;
                    crate::screenshot::Speech {
                        id,
                        pending: true,
                        until: Instant::now() + Duration::from_secs(45),
                    }
                })
        } else {
            None
        };
        if let Some(p) = self.prompt_mut() {
            if mic.is_none() {
                p.hands_free = None;
            }
            if play {
                p.speech_failed = speech.is_none();
                p.speech = speech;
            }
            p.recording = mic;
        }
    }

    pub(crate) fn take_speech(&mut self) -> Option<(u64, [u8; 512])> {
        self.live_speech().filter(|s| s.pending)?;
        let p = self.scene.screenshot.prompt.as_mut()?;
        let mut text = [0; 512];
        td_agent_prompt::display(&mut text, p.card.answer());
        let s = p.speech.as_mut()?;
        s.pending = false;
        Some((s.id, text))
    }

    pub(crate) fn speech_finished(&mut self, id: u64, ok: bool) {
        if let Some(p) = self
            .scene
            .screenshot
            .prompt
            .as_mut()
            .filter(|p| p.speech.as_ref().is_some_and(|s| s.id == id && !s.pending))
        {
            p.speech = None;
            p.speech_failed = !ok;
            self.repaint();
        }
    }
    pub(super) fn poll_voice_delivery(&mut self) -> bool {
        if let Some(rx) = &self.voice_delivery {
            use std::sync::mpsc::TryRecvError;
            match rx.try_recv() {
                Ok(()) => self.voice_delivery = None,
                Err(TryRecvError::Disconnected) => {
                    self.voice_delivery = None;
                    return !self.session_locked()
                        && crate::allocation::string_in(
                            &self.admission,
                            "Viewer prompt delivery failed",
                        )
                        .is_ok_and(|message| self.notice(message));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        false
    }

    pub(crate) fn voice_tick(&mut self) -> bool {
        let deferred = self
            .prompt_mut()
            .and_then(|p| p.task.as_ref())
            .is_some_and(|t| t.follow_up.is_some());
        if self.scene.screenshot.memo.is_none()
            && !deferred
            && !self.scene.screenshot.prompt.as_ref().is_some_and(|p| {
                p.recording.is_some()
                    || p.remote.is_some()
                    || p.speech.is_some()
                    || p.hands_free.is_some()
            })
        {
            return false;
        }
        if self.advance_voice() | self.advance_desktop_task(Instant::now()) {
            self.repaint();
        }
        true
    }

    fn viewer_answer(&mut self) -> bool {
        if self.voice_delivery.is_some() {
            return false;
        }
        let Some(p) = self
            .scene
            .screenshot
            .prompt
            .as_mut()
            .filter(|p| p.remote.is_some())
        else {
            return false;
        };
        let viewer = p.viewer;
        let result = p.remote.as_mut().ok_or(()).and_then(|r| r.poll());
        if matches!(result, Ok(None)) {
            return false;
        }
        let valid = self.agent_scene_available() && self.voice_destination() == viewer;
        if let Some(p) = self.scene.screenshot.prompt.as_mut() {
            if let Some(answer) = result.ok().flatten().filter(|_| valid) {
                p.complete(&answer);
            } else {
                p.hands_free = None;
                p.finish(b"Remote voice unavailable. Check viewer and host or use F7.");
            }
        }
        true
    }
    pub(super) fn advance_voice(&mut self) -> bool {
        if self.scene.screenshot.memo.is_some() {
            return self.poll_memo() | self.poll_voice_delivery();
        }
        let mut changed = false;
        if let Some(p) = self.scene.screenshot.prompt.as_mut() {
            if let Some(s) = &p.speech {
                if Instant::now() >= s.until {
                    p.speech_failed = true;
                    p.speech = None;
                    changed = true;
                }
            }
        }
        changed
            | self.poll_voice_delivery()
            | self.viewer_answer()
            | self.poll_recording()
            | self.advance_hands_free()
            | self.queue_caption()
    }

    fn queue_caption(&mut self) -> bool {
        if self.scene.screenshot.prompt.as_ref().is_some_and(|p| {
            p.hands_free.is_some() && p.recording.as_ref().is_some_and(|r| r.held.is_some())
        }) {
            return false;
        }
        if self
            .scene
            .screenshot
            .prompt
            .as_ref()
            .and_then(|p| p.speech.as_ref())
            .is_some_and(|s| s.pending)
        {
            return false;
        }
        let Some(r) = self
            .scene
            .screenshot
            .prompt
            .as_mut()
            .and_then(|p| p.recording.as_mut())
        else {
            return false;
        };
        let Some(pcm) = r.latest(&self.admission, Instant::now()) else {
            return false;
        };
        let Some(id) = self.agent_serial.checked_add(1) else {
            return false;
        };
        self.agent_serial = id;
        if !self.wake_agent() {
            return false;
        }
        if let Some(r) = self.prompt_mut().and_then(|p| p.recording.as_mut()) {
            r.sent();
            r.caption = Some(crate::screenshot::Caption {
                id,
                until: Instant::now() + Duration::from_secs(10),
                pcm: Some(pcm),
            });
        }
        true
    }

    pub(crate) fn caption(&mut self) -> Option<&mut crate::screenshot::Caption> {
        if !self.agent_scene_available() {
            return None;
        }
        let target = self.voice_destination().ok()?;
        let r = self.scene.screenshot.prompt.as_mut()?.recording.as_mut()?;
        if (r.submitting && !r.transcribing) || r.viewer != target {
            return None;
        }
        r.caption.as_mut().filter(|c| Instant::now() < c.until)
    }

    pub(crate) fn take_caption(&mut self) -> Option<(u64, Vec<u8>)> {
        let c = self.caption()?;
        Some((c.id, c.pcm.take()?))
    }

    fn poll_recording(&mut self) -> bool {
        let Some(r) = self
            .scene
            .screenshot
            .prompt
            .as_mut()
            .and_then(|p| p.recording.as_mut())
        else {
            return false;
        };
        let viewer = r.viewer;
        let wave_changed = r.update_wave();
        let expired =
            r.transcribing && r.caption.as_ref().is_none_or(|c| Instant::now() >= c.until);
        let held = r.held.is_some();
        let valid = self.agent_scene_available() && self.voice_destination() == Ok(viewer);
        let Some(p) = self.prompt_mut() else {
            return false;
        };
        if expired {
            p.finish(b"Transcription timed out. Enter to record again.");
            return true;
        }
        let result = if valid {
            p.recording.as_mut().ok_or(()).and_then(|r| r.poll())
        } else {
            Err(())
        };
        let pcm = match result {
            Ok(None) => {
                return wave_changed
                    || (!held && p.recording.as_ref().is_some_and(|r| r.held.is_some()))
            }
            Err(()) => {
                if p.hands_free.is_some() && p.card.success {
                    p.hands_free = None;
                    p.recording = None;
                    p.speech = None;
                } else {
                    p.finish(b"Recording unavailable. Type a prompt or check the microphone.");
                }
                return true;
            }
            Ok(Some(clip)) => clip,
        };
        if crate::screenshot::quiet_clip(&pcm) {
            p.finish(b"Very quiet recording. Check microphone and press Enter to retry.");
            return true;
        }
        if p.recording.as_ref().is_some_and(|r| r.as_text) {
            let id = self
                .agent_serial
                .checked_add(1)
                .filter(|_| self.wake_agent());
            if let Some(id) = id {
                self.agent_serial = id;
                if let Some(r) = self.prompt_mut().and_then(|p| p.recording.as_mut()) {
                    r.transcribing = true;
                    r.words.fill(0);
                    r.caption = Some(crate::screenshot::Caption {
                        id,
                        until: Instant::now() + Duration::from_secs(45),
                        pcm: Some(pcm),
                    });
                }
            } else if let Some(p) = self.prompt_mut() {
                p.finish(b"Could not start transcription. Type or press Enter to retry.");
            }
            return true;
        }
        let spoken = p
            .recording
            .take()
            .map(|r| r.words)
            .filter(|words| crate::desktop_wire::valid_caption(words));
        if let Some(target) = viewer {
            self.forward_prompt(target, 1, pcm, spoken);
        } else if self.submit_voice(pcm, spoken).is_err() {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Voice submission failed.");
            }
        }
        true
    }

    pub(super) fn forward_prompt(
        &mut self,
        target: crate::commit::Target,
        mode: u8,
        pcm: Vec<u8>,
        spoken: Option<[u8; td_agent_prompt::QUESTION]>,
    ) {
        let hands = self
            .scene
            .screenshot
            .prompt
            .as_ref()
            .is_some_and(|p| p.hands_free.is_some());
        let mut response = None;
        let (delivered, result) = std::sync::mpsc::sync_channel(1);
        let sent = self
            .client_resources
            .get_mut(&target.key.client)
            .and_then(|r| r.2.take())
            .is_some_and(|mut stream| {
                if hands {
                    let Ok(socket) = stream.try_clone() else {
                        return false;
                    };
                    response = Some(crate::screenshot::ViewerAnswer {
                        socket,
                        used: 0,
                        bytes: [0; 512],
                        until: Instant::now() + Duration::from_secs(3610),
                    });
                }
                std::thread::Builder::new()
                    .spawn(move || {
                        use std::io::Write;
                        stream
                            .set_write_timeout(Some(Duration::from_secs(3)))
                            .ok()?;
                        let label = spoken
                            .as_ref()
                            .map_or(&[] as &[u8], |words| words.as_slice());
                        let mode = if spoken.is_some() { 3 } else { mode };
                        stream
                            .write_all(&[if hands { mode | 128 } else { mode }])
                            .ok()?;
                        stream
                            .write_all(&((pcm.len() + label.len()) as u32).to_be_bytes())
                            .ok()?;
                        stream.write_all(label).ok()?;
                        stream.write_all(&pcm).ok()?;
                        delivered.send(()).ok()
                    })
                    .is_ok()
            });
        if sent {
            self.voice_delivery = Some(result);
            if hands {
                if let Some(p) = self.prompt_mut() {
                    p.finish(&[]);
                    p.card
                        .preview(b"Waiting for remote td-agent... Esc to cancel.");
                    p.remote = response;
                }
                return;
            }
            self.scene.screenshot.close();
            let _ = self.chooser_closed();
        } else if let Some(p) = self.prompt_mut() {
            p.finish(b"Viewer unavailable.");
        }
    }

    pub(super) fn submit_voice(
        &mut self,
        pcm: Vec<u8>,
        spoken: Option<[u8; td_agent_prompt::QUESTION]>,
    ) -> Result<(), String> {
        let p = self.prompt_mut().ok_or_else(String::new)?;
        p.finish(&[]);
        p.audio = pcm;
        p.card.voice_request(spoken);
        self.submit_prompt(false)
    }

    pub(crate) fn agent_audio(&self) -> Result<Vec<u8>, String> {
        let p = self
            .desktop
            .prompt
            .as_ref()
            .or(self.scene.screenshot.prompt.as_ref())
            .ok_or_else(String::new)?;
        crate::allocation::copy_vec(&self.admission, &p.audio).map_err(|_| String::new())
    }

    /// Gives round `id` `seconds` for what the agent does itself, never past
    /// its task: the seconds the task has left, 0 when it has ended.
    pub(crate) fn command_time(&mut self, id: u64, seconds: u32) -> u32 {
        let now = Instant::now();
        if !self.agent_live(id) {
            return 0;
        }
        let Some(p) = self.prompt_mut() else {
            return 0;
        };
        p.lengthen(now + Duration::from_secs(seconds.into()));
        let left = p.task.as_ref().map_or(Duration::ZERO, |task| {
            task.until.saturating_duration_since(now)
        });
        u32::try_from(left.as_secs()).unwrap_or(u32::MAX)
    }

    fn command_live(&mut self, id: u64) -> bool {
        self.agent_live(id)
            && self.agent_scene_available()
            && self.prompt_mut().is_some_and(|p| {
                !p.card.paused
                    && p.lease.is_none()
                    && p.task
                        .as_ref()
                        .is_some_and(|t| !t.summarizing && t.can_continue())
            })
    }

    /// Shows a command and why the person is asked, for as long as the task
    /// has. The answer is one byte on `stream`, and nothing else but the
    /// person's key sends `Run`. A closed stream answers no.
    pub(crate) fn ask_command(
        &mut self,
        id: u64,
        field: &[u8],
        mut stream: std::os::unix::net::UnixStream,
    ) {
        use std::io::Write;
        use td_agent_prompt::{Approval, Verdict};
        if self.prompt_mut().is_some_and(|p| p.command.is_some()) {
            return;
        }
        if self.agent_live(id) && self.prompt_mut().is_some_and(|p| p.lease.is_some()) {
            let _ = stream.write_all(&[Verdict::Unattended.byte()]);
            return;
        }
        if !self.command_live(id) || stream.set_nonblocking(true).is_err() {
            return;
        }
        let (size, viewer) = (self.desktop_dimensions(), self.desktop.prompt.is_some());
        let Some(approval) = field
            .split_at_checked(td_agent_prompt::COMMAND)
            .and_then(|(command, why)| Approval::new(command, why))
            .and_then(|mut approval| lay_out(&mut approval, size, viewer).map(|_| approval))
        else {
            let _ = stream.write_all(&[Verdict::Hidden.byte()]);
            return;
        };
        let Some(sight) = self.command_sight() else {
            return;
        };
        if let Some(p) = self.prompt_mut() {
            if let Some(until) = p.task.as_ref().map(|task| task.until) {
                p.lengthen(until);
            }
            p.command = Some(crate::screenshot::CommandRequest {
                id,
                approval,
                sight,
                stream,
            });
        }
        if self.asking() {
            self.repaint();
        }
    }

    /// How a page set now will be known to have appeared.
    fn command_sight(&self) -> Option<CommandSight> {
        if self.desktop.prompt.is_some() {
            return Some(CommandSight::Viewer(Instant::now() + COMMAND_ARMS));
        }
        let epoch = self.next_epoch().ok()?;
        Some(CommandSight::Glass(self.presented.notice(epoch)))
    }

    /// Lays the open command out for the display as it is now, from its
    /// first page when that is another, and ends one that cannot be shown.
    pub(super) fn lay_out_command(&mut self) {
        let (size, viewer) = (self.desktop_dimensions(), self.desktop.prompt.is_some());
        let Some(request) = self.prompt_mut().and_then(|p| p.command.as_mut()) else {
            return;
        };
        match lay_out(&mut request.approval, size, viewer) {
            Some(true) => self.renew_sight(),
            Some(false) => {}
            None => self.settle_command(td_agent_prompt::Verdict::Hidden),
        }
    }

    fn renew_sight(&mut self) {
        let sight = self.command_sight();
        if let Some(p) = self.prompt_mut() {
            match (sight, p.command.as_mut()) {
                (Some(sight), Some(request)) => request.sight = sight,
                _ => p.command = None,
            }
        }
    }

    /// Whether the key, pressed at `at` as the physical seat's keyboard
    /// says, was the open command's to take.
    fn command_key(&mut self, key: td_agent_prompt::Key, at: Option<u128>) -> bool {
        use td_agent_prompt::{Answer, Verdict};
        if self.prompt_mut().is_none_or(|p| p.command.is_none()) {
            return false;
        }
        // The display can change under an open card.
        self.lay_out_command();
        let Some(request) = self.prompt_mut().and_then(|p| p.command.as_mut()) else {
            return true;
        };
        let pressed = request.sight.pressed(at);
        let id = request.id;
        let Some(answer) = request.approval.answer(key, pressed) else {
            return false;
        };
        match answer {
            Answer::Nothing => {}
            Answer::Turned => self.renew_sight(),
            Answer::Verdict(Verdict::Run) if !self.command_live(id) => {
                if let Some(p) = self.prompt_mut() {
                    p.command = None;
                }
            }
            Answer::Verdict(verdict) => self.settle_command(verdict),
        }
        true
    }

    fn settle_command(&mut self, verdict: td_agent_prompt::Verdict) {
        use std::io::Write;
        if let Some(p) = self.prompt_mut() {
            if let Some(mut request) = p.command.take() {
                let _ = request.stream.write_all(&[verdict.byte()]);
            }
        }
    }

    pub(super) fn prompt_action(&mut self, action: ScreenshotAction) -> Result<(), String> {
        self.prompt_press(action, None)
    }

    /// `prompt_action` for a key pressed at `at`.
    fn prompt_press(&mut self, action: ScreenshotAction, at: Option<u128>) -> Result<(), String> {
        use td_agent_prompt::{Action, Input, Key, Stop};

        let local = !self.desktop.attached;
        let Some(key) = action.prompt_key() else {
            return Ok(());
        };
        if self.command_key(key, at) {
            return Ok(());
        }
        let Some(p) = self.prompt_mut().filter(|p| p.remote.is_none()) else {
            return Ok(());
        };
        let plan = p.card.plan(
            key,
            Input {
                local,
                connected: p.viewer.is_ok(),
                busy: p.choices.is_some() || p.apps.is_some() || p.task.is_some(),
                pending: p.pending.is_some(),
                page: p.page.is_some(),
                recording: p.recording.is_some(),
                submitting: p.recording.as_ref().is_some_and(|r| r.submitting),
            },
        );
        if plan.stop_voice {
            p.hands_free = None;
            p.speech = None;
        }
        if let Some(stop) = plan.stop {
            let restore =
                (stop == Stop::RestoreQuestion && p.audio.is_empty()).then_some(p.card.question);
            p.finish(stop.message());
            if let Some(q) = restore {
                p.card.question = q;
            }
        }
        match plan.action {
            Action::None => Ok(()),
            Action::ToggleHandsFree => self.toggle_hands_free(),
            Action::ToggleVoiceMode => {
                if let Some(r) = p.recording.as_mut() {
                    r.as_text = !r.as_text;
                    self.voice_as_text = r.as_text;
                }
                Ok(())
            }
            Action::Listen => {
                let viewer = p.viewer;
                if self.voice_destination() == viewer {
                    self.begin_voice();
                } else if let Some(p) = self.prompt_mut() {
                    p.finish(b"Destination changed. Reopen the prompt.");
                }
                Ok(())
            }
            Action::SendVoice => {
                p.speech = None;
                if let Some(r) = p.recording.as_mut() {
                    r.stop();
                }
                Ok(())
            }
            Action::Pause => {
                p.card.pause();
                Ok(())
            }
            Action::Copy => {
                p.card.copied = Some(false);
                self.copy_prompt()
            }
            Action::Review => {
                if key == Key::Review && p.card.draft.take().is_some() {
                    p.card.copied = None;
                } else {
                    self.review_terminal();
                }
                Ok(())
            }
            Action::Edit(key) => {
                if p.page.take().is_some() {
                    p.card.preview(&[]);
                }
                if p.card.edit(key) {
                    self.send_prompt()
                } else {
                    Ok(())
                }
            }
        }
    }

    fn toggle_hands_free(&mut self) -> Result<(), String> {
        let destination = self.voice_destination();
        if !self.desktop.attached && destination.is_ok() && self.agent_scene_available() {
            if let Some(p) = self.prompt_mut().filter(|p| p.viewer == destination) {
                if p.hands_free.take().is_some() {
                    p.speech = None;
                } else if self.wake_agent() {
                    if let Some(p) = self.prompt_mut() {
                        p.hands_free = Some(crate::screenshot::HandsFree::start());
                        p.speech_failed = false;
                        if p.recording.is_none() {
                            self.begin_voice();
                        }
                    }
                } else if let Some(p) = self.prompt_mut() {
                    p.finish(b"Could not start td-agent.");
                }
            }
        }

        Ok(())
    }

    fn review_terminal(&mut self) {
        let current = self
            .prompt_mut()
            .and_then(|p| p.card.draft.as_ref()?.target);
        let next = {
            let mut targets = self.prompt_tiles().filter(|t| t.app == "td-term");
            let first = targets.next();
            if let Some(current) = current {
                let mut all = first.into_iter().chain(targets);
                all.find(|t| *t == current)
                    .and_then(|_| all.next())
                    .or(first)
            } else {
                first
            }
        };

        if let Some(p) = self.prompt_mut() {
            p.review(next);
        }
    }

    fn send_prompt(&mut self) -> Result<(), String> {
        if !self.desktop.attached {
            let Some(p) = self.prompt_mut() else {
                return Ok(());
            };
            let viewer = p.viewer;
            let question = p.card.question;
            if viewer.is_err() {
                return Ok(());
            }
            if self.voice_destination() != viewer || !self.agent_scene_available() {
                if let Some(p) = self.prompt_mut() {
                    p.card.preview(b"Destination changed. Reopen the prompt.");
                }
                return Ok(());
            }
            if let Ok(Some(target)) = viewer {
                let text = question.split(|b| *b == 0).next().unwrap_or_default();
                let bytes = crate::allocation::copy_vec(&self.admission, text)
                    .map_err(|_| String::new())?;
                let mode = if td_agent_prompt::history_command(&question).is_some() {
                    4
                } else {
                    2
                };
                self.forward_prompt(target, mode, bytes, None);
                return Ok(());
            }
        }
        self.submit_prompt(false)
    }

    pub(super) fn submit_prompt(&mut self, observe: bool) -> Result<(), String> {
        self.request_view(observe, None, false)
    }

    pub(super) fn wake_agent(&mut self) -> bool {
        // A new submission can reuse an unclaimed wake after Escape.
        let waking = self
            .agent_launch
            .is_some_and(|start| start.elapsed() < Duration::from_secs(10));
        let launched = waking
            || self
                .desktop
                .authority
                .as_ref()
                .is_some_and(|queue| queue.start(crate::authority::Program::Agent));
        if launched && !waking {
            self.agent_launch = Some(Instant::now());
        }
        launched
    }

    // A canceled submission can still have a fixed launch in flight.
    pub(crate) fn agent_launch(&mut self) -> u8 {
        if self
            .agent_launch
            .take()
            .is_none_or(|start| start.elapsed() >= Duration::from_secs(10))
        {
            0
        } else if self.agent_waiting() {
            1
        } else {
            2
        }
    }

    pub(super) fn agent_waiting(&mut self) -> bool {
        if self
            .scene
            .screenshot
            .prompt
            .as_ref()
            .and_then(|p| p.hands_free.as_ref())
            .is_some_and(|h| h.waiting())
        {
            return true;
        }
        self.provider_waiting()
    }

    fn provider_waiting(&mut self) -> bool {
        if self.live_speech().is_some_and(|s| s.pending) {
            return true;
        }
        if self.caption().is_some_and(|c| c.pcm.is_some()) {
            return true;
        }
        self.agent_capture_allowed()
            && self
                .prompt_mut()
                .and_then(|p| p.pending.as_ref())
                .is_some_and(|(_, until, pixels)| Instant::now() < *until && pixels.is_some())
    }

    pub(crate) fn history_request(&mut self) -> Option<(u64, [u8; td_agent_prompt::QUESTION])> {
        if !self.agent_scene_available() {
            return None;
        }
        let p = self.prompt_mut()?;
        let (serial, until, Some(_)) = p.pending.as_ref()? else {
            return None;
        };
        (Instant::now() < *until && p.history_command()).then_some((*serial, p.card.question))
    }

    pub(crate) fn show_history(
        &mut self,
        serial: u64,
        success: bool,
        session: [u8; 32],
        turns: td_agent_prompt::History,
        notice: &[u8; 512],
    ) -> Result<(), String> {
        if self.history_request().is_none_or(|(id, _)| id != serial) {
            return Ok(());
        }
        let p = self.prompt_mut().ok_or_else(String::new)?;
        if !valid_field(notice)
            || (session != [0; 32]
                && (!session.iter().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
                    || !valid_history(&turns)))
        {
            p.finish(b"Invalid desktop history.");
        } else {
            p.finish(notice);
            if success && session != [0; 32] {
                p.card.session = Some(session);
                p.card.history = turns;
            }
            p.card.success = success;
        }
        if self.asking() {
            self.repaint();
        }
        Ok(())
    }

    pub(crate) fn watch_desktop(
        &mut self,
        proposed: [u8; 32],
        mut stream: std::os::unix::net::UnixStream,
        [rounds, hi, lo]: [u8; 3],
    ) {
        use std::io::Write;
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let available = self.agent_scene_available();
        let seconds = u16::from_be_bytes([hi, lo]);
        let Some(p) = self
            .desktop
            .prompt
            .as_mut()
            .or(self.scene.screenshot.prompt.as_mut())
            .filter(|p| {
                (2..=96).contains(&rounds)
                    && (30..=3600).contains(&seconds)
                    && available
                    && p.task.is_some()
                    && p.pending.is_some()
                    && p.receipt.is_none()
                    && !p.history_command()
            })
        else {
            let _ = stream.write_all(&[0]);
            return;
        };
        if let (Some(task), Some((_, until, Some(_)))) = (&mut p.task, &mut p.pending) {
            if task.steps == 0 {
                task.limit = usize::from(rounds);
                task.until = task.started + Duration::from_secs(seconds.into());
                *until = (*until).min(task.until);
                let original = std::mem::take(&mut p.context);
                let windows = original
                    .split_once("\nResult ok 0\n")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                if crate::allocation::write_fmt_in(
                    &self.admission,
                    &mut p.context,
                    format_args!("Navigation choices\nRound 1/{rounds}\nResult ok 0\n{windows}"),
                )
                .is_err()
                {
                    p.finish(b"Could not apply desktop limits.");
                    let _ = stream.write_all(&[0]);
                    if self.asking() {
                        self.repaint();
                    }
                    return;
                }
            }
        }
        let Some(first) = p.first_serial() else {
            let _ = stream.write_all(&[0]);
            return;
        };
        if stream
            .write_all(&[1])
            .and_then(|()| stream.write_all(&first.to_be_bytes()))
            .and_then(|()| stream.write_all(&p.card.session.unwrap_or(proposed)))
            .is_ok()
        {
            p.receipt = Some((proposed, stream));
            if self.asking() {
                self.repaint();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn resume_desktop(
        &mut self,
        session: [u8; 32],
        question: [u8; td_agent_prompt::QUESTION],
        history: [[u8; td_agent_prompt::TURN]; 3],
    ) -> Result<bool, String> {
        self.start_desktop(session, question, history, None)
    }
    pub(crate) fn start_desktop(
        &mut self,
        session: [u8; 32],
        question: [u8; td_agent_prompt::QUESTION],
        history: [[u8; td_agent_prompt::TURN]; 3],
        lease: Option<std::os::unix::net::UnixStream>,
    ) -> Result<bool, String> {
        let open_only = question == [0; td_agent_prompt::QUESTION];
        let managed = lease.is_some();
        if managed && (open_only || self.prompt_mut().is_some()) {
            return Ok(false);
        }
        if (!open_only && !valid_field(&question))
            || !valid_history(&history)
            || !self.agent_capture_enabled
            || self.dragging.is_some()
            || self.scene.portal_modal().is_some()
            || self.prompt_mut().is_some_and(|p| {
                !p.card.paused
                    || p.card.session != Some(session)
                    || p.recording.is_some()
                    || p.task.is_some()
                    || p.pending.is_some()
                    || p.apps.is_some()
                    || p.card.draft.is_some()
                    || p.card.question != [0; td_agent_prompt::QUESTION]
            })
        {
            return Ok(false);
        }
        let remote = self.desktop.attached;
        let mut prompt = crate::screenshot::Prompt::new();
        prompt.lease = lease;
        prompt.card.session = Some(session);
        prompt.local_mic = !remote;
        prompt.card.history = history;
        prompt.card.question = question;
        let prior = if remote {
            if !self.desktop_available()
                || self.desktop.launcher.is_some()
                || self.desktop.draining_handoff
            {
                return Ok(false);
            }
            core::mem::replace(&mut self.desktop.prompt, Some(prompt))
        } else {
            if !self.agent_scene_available() || self.scene.modal() {
                return Ok(false);
            }
            core::mem::replace(&mut self.scene.screenshot.prompt, Some(prompt))
        };
        let submit = if open_only {
            Ok(())
        } else if managed {
            self.request_view(false, None, true)
        } else {
            self.submit_prompt(false)
        };
        let result = submit.and_then(|()| {
            if !open_only && !self.prompt_mut().is_some_and(|p| p.pending.is_some()) {
                return Ok(false);
            }
            if remote {
                self.claim_viewer_prompt()?;
            } else {
                self.repaint();
                self.refresh_focus()?;
            }
            Ok(true)
        });
        if !matches!(result, Ok(true)) {
            if remote {
                self.desktop.prompt = prior;
            } else {
                self.scene.screenshot.prompt = prior;
            }
        }
        result
    }

    #[cfg(test)]
    pub(crate) fn take_agent_capture(
        &mut self,
    ) -> Option<(
        u64,
        [u8; td_agent_prompt::QUESTION],
        Capture,
        [[u8; td_agent_prompt::TURN]; 3],
        String,
    )> {
        self.collect_agent_capture(None)
    }

    pub(crate) fn agent_targets(&mut self) -> Result<td_agent_prompt::ActionTargets, String> {
        self.prompt_mut()
            .and_then(|p| p.action_targets())
            .ok_or_else(String::new)
    }

    pub(crate) fn collect_agent_capture(
        &mut self,
        first: Option<u64>,
    ) -> Option<(
        u64,
        [u8; td_agent_prompt::QUESTION],
        Capture,
        [[u8; td_agent_prompt::TURN]; 3],
        String,
    )> {
        if !self.agent_waiting() {
            return None;
        }
        let p = self.prompt_mut()?;
        if p.history_command()
            || p.subscriber_lost()
            || p.receipt.is_some() != first.is_some()
            || first.is_some() && p.first_serial() != first
        {
            return None;
        }
        let (id, _, pixels) = p.pending.as_mut()?;
        let capture = (
            *id,
            p.card.question,
            pixels.take()?,
            p.card.history,
            std::mem::take(&mut p.context),
        );
        if self.asking() {
            self.repaint();
        }
        Some(capture)
    }

    fn live_speech(&self) -> Option<&crate::screenshot::Speech> {
        let p = self.scene.screenshot.prompt.as_ref()?;
        let speech = p.speech.as_ref()?;
        (p.hands_free.is_some()
            && !p.card.paused
            && Instant::now() < speech.until
            && p.viewer.is_ok()
            && self.agent_scene_available()
            && self.voice_destination() == p.viewer)
            .then_some(speech)
    }
    pub(crate) fn playback_live(&self, id: u64) -> bool {
        self.live_speech().is_some_and(|s| s.id == id && !s.pending)
    }
    pub(crate) fn agent_live(&mut self, id: u64) -> bool {
        if self
            .prompt_mut()
            .is_some_and(|p| p.lease_ended() || p.subscriber_lost())
        {
            return false;
        }
        if self
            .caption()
            .is_some_and(|c| c.id == id && c.pcm.is_none())
        {
            return true;
        }
        self.agent_capture_allowed()
            && self
                .prompt_mut()
                .and_then(|p| p.pending.as_ref())
                .is_some_and(|(request, until, pixels)| {
                    *request == id && Instant::now() < *until && pixels.is_none()
                })
    }

    pub(crate) fn preview_agent(&mut self, id: u64, answer: &[u8]) -> Result<bool, String> {
        if !self.agent_live(id) {
            return Ok(false);
        }
        if let Some(p) = self.prompt_mut() {
            if let Some(r) = &mut p.recording {
                if r.transcribing {
                    td_agent_prompt::display(&mut r.words, answer);
                } else {
                    r.transcript(answer, false);
                }
            } else {
                p.card.preview(answer);
            }
            if self.asking() {
                self.repaint();
            }
        }
        Ok(true)
    }

    pub(crate) fn answer_agent(
        &mut self,
        id: u64,
        answer: &[u8],
        success: bool,
    ) -> Result<(), String> {
        if !self.agent_live(id) {
            return Ok(());
        }
        if let Some(p) = self.prompt_mut() {
            if p.recording.as_ref().is_some_and(|r| r.transcribing) {
                let text = answer
                    .split(|&b| b == 0)
                    .next()
                    .unwrap_or_default()
                    .trim_ascii();
                if !success {
                    p.finish(if text.is_empty() {
                        b"Could not transcribe audio."
                    } else {
                        text
                    });
                } else if !crate::desktop_wire::valid_prompt(text) {
                    p.finish(b"Transcript empty or too long. Try a shorter request.");
                } else {
                    p.finish(&[]);
                    if let Some(start) = p.card.question.get_mut(..text.len()) {
                        start.copy_from_slice(text);
                    }
                    self.prompt_action(ScreenshotAction::Submit)?;
                }
            } else if let Some(r) = &mut p.recording {
                r.caption = None;
                r.failed |= !success;
                r.transcript(if success { answer } else { b"" }, true);
            } else if success {
                p.complete(answer);
            } else {
                p.finish(answer);
            }
        }
        if self.scene.screenshot.prompt.is_some() {
            self.repaint();
        }
        Ok(())
    }

    pub(crate) fn asking(&self) -> bool {
        self.scene
            .screenshot
            .prompt
            .as_ref()
            .is_some_and(|p| !p.card.paused)
    }

    pub(super) fn ask_local(
        &mut self,
        action: ScreenshotAction,
        at: Option<u128>,
    ) -> Result<bool, String> {
        if action == ScreenshotAction::Ask {
            if self.scene.modal()
                || self.scene.portal_modal().is_some()
                || !self.agent_capture_allowed()
                || self.desktop.attached
            {
                self.input_notice("DESKTOP SHARING UNAVAILABLE")?;
                return Ok(false);
            }
            self.scene
                .screenshot
                .prompt
                .get_or_insert_with(crate::screenshot::Prompt::new)
                .resume();
            self.cancel_drag_under_overlay();
            if self
                .prompt_mut()
                .is_some_and(|p| !p.card.success && p.card.answer().is_empty())
            {
                self.begin_voice();
            }
        } else if action == ScreenshotAction::Cancel
            || (matches!(action, ScreenshotAction::Pause | ScreenshotAction::Tab)
                && self
                    .scene
                    .screenshot
                    .prompt
                    .as_ref()
                    .is_some_and(|p| p.viewer.is_err()))
        {
            self.scene.screenshot.close();
            self.chooser_closed()?;
            return Ok(false);
        } else if self.scene.screenshot.prompt.is_some() {
            let focused = self.scene.focused();
            if let Err(e) = self.prompt_press(action, at) {
                self.scene.screenshot.close();
                return Err(e);
            }
            if self.scene.focused() != focused {
                // focus_surface already settled the new overlay and seat.
                return Ok(self.scene.chooser_visible());
            }
        }
        self.repaint();
        if let Err(e) = self.refresh_focus() {
            self.scene.screenshot.close();
            return Err(e);
        }
        Ok(self.scene.chooser_visible())
    }
}
