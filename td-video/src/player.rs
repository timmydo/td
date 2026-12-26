use crate::media::{Info, Target};
use td_ui::picture::Fitted;
use td_ui::raster::{self, Composition, Draw, GlyphStyle, Primitive, Rect, Surface};
use td_ui::window::{Input, PointerPhase};

pub fn empty() -> Fitted {
    Fitted {
        width: 0,
        height: 0,
        bgra: Vec::new(),
    }
}

const PANEL: u32 = 0x131921;
const TRACK: u32 = 0x3d4655;
const MINT: u32 = 0x71e5c0;
const TEXT: u32 = 0xf1f4f8;
const MUTED: u32 = 0xa5b1c1;

pub struct Player {
    pub surface: Surface,
    info: Info,
    pub sound: Option<crate::audio::Output>,
    pub picture: Fitted,
    pub shown: Option<Target>,
    // One frame is denominator * 1000 ticks. Never round an interval to ms.
    position: u64,
    last: Option<u64>,
    playing: bool,
    dragging: bool,
    pub dirty: bool,
    pub error: Option<&'static str>,
}

impl Player {
    pub fn new(surface: Surface, info: Info) -> Self {
        Self {
            surface,
            info,
            sound: None,
            picture: empty(),
            shown: None,
            position: 0,
            last: None,
            playing: true,
            dragging: false,
            dirty: true,
            error: None,
        }
    }

    pub fn attach(
        &mut self,
        track: crate::audio::Pcm,
        file: &std::fs::File,
        budget: &td_alloc::Budget,
    ) {
        let end = (u128::from(self.end()) * 48).div_ceil(u128::from(self.info.numerator)) as u64;
        self.sound = Some(crate::audio::Output::start(track, file, budget, end));
    }

    fn frame_len(&self) -> u64 {
        self.info.denominator * 1000
    }
    fn end(&self) -> u64 {
        self.info.frames * self.frame_len()
    }
    fn frame(&self) -> u64 {
        (self.position / self.frame_len()).min(self.info.frames - 1)
    }

    fn advancing(&self) -> bool {
        self.playing && !self.dragging && self.shown.is_some() && self.error.is_none()
    }

    pub fn advance(&mut self, now: u64) {
        if !self.advancing() {
            self.last = None;
            return;
        }
        let rate = u128::from(self.info.numerator);
        let audio = self.sound.as_mut().and_then(|sound| {
            let label = sound.label();
            let sample = sound.clock((u128::from(self.position) * 48 / rate) as u64);
            self.dirty |= label != sound.label();
            sample
        });
        let previous = Option::replace(&mut self.last, now);
        if let Some(sample) = audio {
            let ticks = (u128::from(sample) * rate).div_ceil(48) as u64;
            self.position = ticks.max(self.position).min(self.end());
        } else if let Some(previous) = previous {
            let elapsed = now.saturating_sub(previous);
            self.position = self
                .position
                .saturating_add(elapsed.saturating_mul(self.info.numerator))
                .min(self.end());
        }
        if self.position == self.end() {
            self.playing = false;
            self.dirty = true;
        }
    }

    pub fn request(&self) -> Option<Target> {
        if self.error.is_some() {
            return None;
        }
        let current = self.target();
        if self.shown != Some(current) {
            return Some(current);
        }
        let frame = current.frame + 1;
        (self.advancing() && frame < self.info.frames).then_some(Target { frame, ..current })
    }

    pub fn wait(&self) -> u64 {
        if self.error.is_some() {
            return 1000;
        }
        if self.shown != Some(self.target()) {
            return 4;
        }
        if !self.advancing() {
            return 1000;
        }
        let wait =
            (self.frame_len() - self.position % self.frame_len()).div_ceil(self.info.numerator);
        if self.sound.is_some() {
            wait.min(8)
        } else {
            wait
        }
    }

    pub fn pause_at(&mut self, frame: u64) {
        self.playing = false;
        self.seek(frame);
    }

    fn seek(&mut self, frame: u64) {
        self.position = frame.min(self.info.frames - 1) * self.frame_len();
        self.last = None;
        self.dirty = true;
    }

    fn toggle(&mut self) {
        if self.position == self.end() {
            self.seek(0);
        }
        self.playing = !self.playing;
        self.last = None;
    }

    fn step(&mut self, forward: bool) {
        self.pause_at(if forward {
            self.frame() + 1
        } else {
            self.frame().saturating_sub(1)
        });
    }

    fn scrub(&mut self, x: i64) {
        let (x0, span) = self.track();
        let at = (x.clamp(x0, x0 + span) - x0) as u64;
        let span = span.max(1) as u64;
        self.seek((at * (self.info.frames - 1) + span / 2) / span);
    }

    pub fn event(&mut self, event: Input<'_>) -> bool {
        match event {
            Input::Resize(surface) => {
                self.surface = surface;
                self.dragging = false;
                self.dirty = true;
                return true;
            }
            Input::Key {
                chord: "m",
                repeat: false,
            } => {
                let Some(sound) = self.sound.as_mut() else {
                    return false;
                };
                sound.toggle();
            }
            Input::Key {
                chord: " " | "k",
                repeat: false,
            } => self.toggle(),
            Input::Key { chord: "Home", .. } => self.seek(0),
            Input::Key { chord: "End", .. } => {
                self.pause_at(self.info.frames - 1);
            }
            Input::Key { chord: "Left", .. } => {
                self.position = self.position.saturating_sub(5000 * self.info.numerator);
                self.last = None;
            }
            Input::Key { chord: "Right", .. } => {
                self.position = (self.position + 5000 * self.info.numerator)
                    .min(self.end() - self.frame_len())
                    .max(self.position);
                self.last = None;
            }
            Input::Key { chord: ",", .. } => self.step(false),
            Input::Key { chord: ".", .. } => self.step(true),
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                ..
            } => {
                let panel = self.panel();
                let dy = y.saturating_sub(panel.y);
                let scale = self.surface.scale.value() as i64;
                if dy < 0 || self.button().contains(x, y) {
                    self.toggle();
                } else if dy < 24 * scale && panel.contains(x, y) {
                    self.dragging = true;
                    self.scrub(x);
                } else {
                    return false;
                }
            }
            Input::Pointer { phase, x, .. } if self.dragging => {
                self.scrub(x);
                if phase == PointerPhase::Release {
                    self.dragging = false;
                }
            }
            Input::CancelPointer | Input::Focus(false) if self.dragging => self.dragging = false,
            _ => return false,
        }
        if let Some(sound) = self.sound.as_ref() {
            sound.reset();
        }
        self.dirty = true;
        true
    }

    fn panel(&self) -> Rect {
        let bounds = self.surface.bounds();
        let height = (64 * self.surface.scale.value() as u32).min(bounds.height.saturating_sub(1));
        Rect {
            y: i64::from(bounds.height - height),
            height,
            ..bounds
        }
    }

    fn button(&self) -> Rect {
        let s = self.surface.scale.value() as u32;
        Rect {
            x: i64::from(16 * s),
            y: self.panel().y + i64::from(26 * s),
            width: 80 * s,
            height: 28 * s,
        }
    }

    fn track(&self) -> (i64, i64) {
        let width = self.surface.width as i64;
        let start = (16 * self.surface.scale.value() as i64).min(width / 2);
        (start, width - 2 * start)
    }

    pub fn target(&self) -> Target {
        let (w, h) = (self.surface.width, self.panel().y as usize);
        let width = w.min(h * self.info.width / self.info.height).max(1);
        let height = h.min(w * self.info.height / self.info.width).max(1);
        Target {
            frame: self.frame(),
            width,
            height,
        }
    }
}

struct Timestamp(u64);
impl std::fmt::Display for Timestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:02}:{:02}.{:01}",
            self.0 / 60000,
            self.0 / 1000 % 60,
            self.0 / 100 % 10
        )
    }
}

impl Composition for Player {
    fn surface(&self) -> Surface {
        self.surface
    }

    fn picture(&self, _id: u64, with: &mut dyn FnMut(&Fitted)) {
        with(&self.picture)
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let surface = self.surface;
        let bounds = surface.bounds();
        let panel = self.panel();
        let s = surface.scale.value() as i64;
        raster::fill(bounds, 0x06090e, damage, sink);
        if let Some(t) = self.shown {
            let rect = Rect {
                x: (surface.width as i64 - t.width as i64) / 2,
                y: (panel.y - t.height as i64) / 2,
                width: t.width as u32,
                height: t.height as u32,
            };
            if let Some(clip) = rect.intersection(damage) {
                sink(Draw {
                    clip,
                    primitive: Primitive::Image { id: 0, rect },
                });
            }
        }
        raster::fill(panel, PANEL, damage, sink);
        let (x, span) = self.track();
        let at = ((self.frame() * span as u64) / (self.info.frames - 1).max(1)) as u32;
        let line = Rect {
            x,
            y: panel.y + 10 * s,
            width: span as u32,
            height: (4 * s) as u32,
        };
        raster::fill(line, TRACK, damage, sink);
        raster::fill(Rect { width: at, ..line }, MINT, damage, sink);
        raster::fill(
            Rect {
                x: x + i64::from(at) - 4 * s,
                y: panel.y + 6 * s,
                width: (8 * s) as u32,
                height: (12 * s) as u32,
            },
            MINT,
            damage,
            sink,
        );
        let button = self.button();
        let label = if self.error.is_some() {
            "Error"
        } else if self.playing {
            "Pause"
        } else if self.position == self.end() {
            "Replay"
        } else {
            "Play"
        };
        raster::fill(button, MINT, damage, sink);
        let baseline = button.y + 6 * s;
        let mut text = |label: &str, x, fg, bg| {
            raster::text_run(
                surface.scale,
                label.chars(),
                (x, baseline),
                panel,
                GlyphStyle::medium(fg, bg),
                damage,
                sink,
            );
        };
        text(
            label,
            button.x + (40 - 4 * label.len() as i64) * s,
            PANEL,
            MINT,
        );
        if let Some(error) = self.error {
            text(error, 112 * s, TEXT, PANEL);
            return;
        }
        let mut buf = [0; 100];
        let elapsed = Timestamp(self.position / self.info.numerator);
        let duration = Timestamp(self.end() / self.info.numerator);
        let time =
            td_alloc::format_into(&mut buf, format_args!("{elapsed} / {duration}")).unwrap_or("");
        text(time, 112 * s, TEXT, PANEL);
        let info = self.info;
        let detail = td_alloc::format_into(
            &mut buf,
            format_args!(
                "{}   {}x{}   {:.2} fps   {}   F1 Keys",
                info.format,
                info.width,
                info.height,
                info.numerator as f64 / info.denominator as f64,
                self.sound.as_ref().map_or("Silent", |s| s.label())
            ),
        )
        .unwrap_or("");
        let x = surface.width as i64 - (16 + detail.len() as i64 * 8) * s;
        if x >= 352 * s {
            text(detail, x, MUTED, PANEL);
        } else if let Some(sound) = &self.sound {
            let label = sound.label();
            let x = surface.width as i64 - (16 + label.len() as i64 * 8) * s;
            if x >= 352 * s {
                text(label, x, MUTED, PANEL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn player() -> Player {
        let surface = Surface::new(800, 600, Default::default()).unwrap();
        let mut player = Player::new(
            surface,
            Info {
                width: 1920,
                height: 1080,
                numerator: 30000,
                denominator: 1001,
                frames: 30001,
                format: "Y4M",
            },
        );
        player.shown = Some(player.target());
        player
    }
    fn key(chord: &str) -> Input<'_> {
        Input::Key {
            chord,
            repeat: false,
        }
    }

    #[test]
    fn rational_clock_skips_late_frames_and_stops_then_replays() {
        let mut player = player();
        player.advance(700);
        assert_eq!(player.wait(), 34);
        player.advance(733);
        assert_eq!(player.frame(), 0);
        player.advance(734);
        assert_eq!(player.frame(), 1);
        player.advance(1001699);
        assert_eq!(player.frame(), 29999);
        player.advance(1001700);
        assert_eq!(player.frame(), 30000);
        assert!(player.playing);
        player.advance(u64::MAX);
        assert!(!player.playing);
        player.event(key(" "));
        assert_eq!(player.frame(), 0);
        assert!(player.playing);
        player.event(key("Right"));
        assert_eq!(player.frame(), 149);
        player.event(key("."));
        assert_eq!(player.frame(), 150);
        player.advance(1001800);
        player.advance(1002800);
        assert_eq!(player.frame(), 150);
        player.event(key(","));
        assert_eq!(player.frame(), 149);
        player.event(key("Left"));
        assert_eq!(player.frame(), 0);
    }

    #[test]
    fn drag_seeks_and_pauses_until_release_and_tiny_windows_still_render() {
        let mut p = player();
        assert_eq!(
            p.target(),
            Target {
                frame: 0,
                width: 800,
                height: 450
            }
        );
        let pointer = |phase, x| Input::Pointer {
            phase,
            x,
            y: 550,
            extend: false,
            follow: false,
        };
        p.event(pointer(PointerPhase::Press, 400));
        assert_eq!(p.frame(), 15000);
        p.advance(10);
        p.advance(1000);
        assert_eq!(p.frame(), 15000);
        p.event(pointer(PointerPhase::Move, i64::MAX));
        assert_eq!(p.frame(), 30000);
        p.event(pointer(PointerPhase::Release, i64::MIN));
        assert_eq!(p.frame(), 0);
        assert!(p.advancing());
        p.shown = None;
        p.event(Input::Resize(
            Surface::new(1, 1, Default::default()).unwrap(),
        ));
        assert_eq!(
            p.target(),
            Target {
                frame: 0,
                width: 1,
                height: 1
            }
        );
        let admission = td_alloc::Alloc::UNLIMITED;
        assert!(td_ui::driven::paint_in(&admission, &p).is_ok());
        let section = td_ui::keys::Section::new("Playback", crate::KEYS);
        assert_eq!(td_ui::keys::check(&[section]), Vec::<String>::new());
    }
}
