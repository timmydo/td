#![forbid(unsafe_code)]
mod audio;
mod avi;
mod container;
mod media;
mod player;

use media::{Movie, Target};
use player::Player;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::ExitCode;
use std::sync::{Condvar, Mutex};
use td_alloc::Budget;
use td_ui::picture::Fitted;
use td_ui::raster::{Raster, Surface};
use td_ui::window::{Clipboard, Flow, Handler, Input};

const USAGE: &str = "td-video FILE
  Play local VP8 (WebM, MKV or IVF), Motion JPEG (AVI or MKV) or YUV4MPEG2.
  AVI and MKV support 16-bit PCM sound. Press m to mute or unmute.
  Click the picture or press Space to pause or resume.
  Drag the timeline, use the arrows to seek or , and . to step.
  F1 lists the keys. Press q to close.
td-video --decode-bgra FILE
  Write every video frame at source size as tightly packed BGRA to stdout.
td-video --preview FRAME FILE
  Write the paused player at a zero-based frame as a binary PPM.
td-video --font-license
  Print the embedded font notices.";

const KEYS: &[(&str, &str)] = &[
    ("Space/k", "pause, resume or replay"),
    ("m", "mute or unmute the soundtrack"),
    ("Left/Right", "seek five seconds"),
    ("Home/End", "go to the first or last frame"),
    (",/.", "pause and step one frame"),
    ("q/Escape", "close the player"),
];

// One request in flight. Swap the old front buffer back to the worker.
enum Slot {
    Idle(Fitted),
    Request(Target, Fitted),
    Working,
    Ready(Target, Fitted, Result<(), &'static str>),
    Stop,
}

struct Worker {
    slot: Mutex<Slot>,
    wake: Condvar,
}

impl Worker {
    fn run(&self, mut file: File, mut movie: Movie, budget: &Budget) {
        let mut raw = Vec::new();
        while let Ok(slot) = self.slot.lock() {
            let Ok(mut slot) = self
                .wake
                .wait_while(slot, |s| !matches!(s, Slot::Request(..) | Slot::Stop))
            else {
                return;
            };
            let Slot::Request(target, mut out) = std::mem::replace(&mut *slot, Slot::Working)
            else {
                return;
            };
            drop(slot);
            let result = movie.render(&mut file, target, &mut raw, &mut out, budget);
            let Ok(mut slot) = self.slot.lock() else {
                return;
            };
            if matches!(*slot, Slot::Stop) {
                return;
            }
            *slot = Slot::Ready(target, out, result);
        }
    }
}

struct Window<'a> {
    player: Player,
    budget: &'a Budget,
    worker: &'a Worker,
    interrupted: bool,
}

impl Drop for Window<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.worker.slot.lock() {
            *slot = Slot::Stop;
        }
        self.worker.wake.notify_one();
    }
}

impl Handler for Window<'_> {
    fn app_id(&self) -> &str {
        "td-video"
    }
    fn title(&self) -> &str {
        "Video"
    }
    fn input(&mut self, input: Input<'_>, _: &mut dyn Clipboard) -> Flow {
        if matches!(
            input,
            Input::Close
                | Input::Key {
                    chord: "q" | "Escape" | "C-q",
                    ..
                }
        ) {
            return Flow::Quit;
        }
        if self.player.event(input) {
            self.interrupted = true;
        }
        Flow::Continue
    }
    fn poll(&mut self, now: u64) -> Flow {
        let p = &mut self.player;
        p.advance(now);
        let want = p.target();
        let Ok(mut slot) = self.worker.slot.lock() else {
            return Flow::Quit;
        };
        if matches!(*slot, Slot::Ready(..)) {
            if let Slot::Ready(target, mut buffer, result) =
                std::mem::replace(&mut *slot, Slot::Working)
            {
                if !self.interrupted || target == want {
                    if let Err(error) = result {
                        p.error = Some(error);
                        p.sound = None;
                    } else {
                        std::mem::swap(&mut p.picture, &mut buffer);
                        p.shown = Some(target);
                        p.advance(now);
                    }
                    p.dirty = true;
                }
                *slot = Slot::Idle(buffer);
            }
        }
        if p.shown != Some(want) && p.error.is_none() && matches!(*slot, Slot::Idle(_)) {
            if let Slot::Idle(buffer) = std::mem::replace(&mut *slot, Slot::Working) {
                self.interrupted = false;
                *slot = Slot::Request(want, buffer);
                self.worker.wake.notify_one();
            }
        }
        Flow::Continue
    }

    fn wait_ms(&self, _now: u64) -> u64 {
        self.player.wait()
    }
    fn needs_redraw(&self) -> bool {
        self.player.dirty
    }
    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.player.surface = surface;
        self.player.dirty = false;
        raster
            .paint(&self.player, surface.bounds())
            .map_err(|e| td_alloc::format_in(self.budget, format_args!("{e}")).unwrap_or_default())
    }

    fn keys(&self) -> Vec<td_ui::keys::Section> {
        let mut sections = Vec::new();
        if let Ok(section) = td_ui::keys::Section::new_in(self.budget, "Playback", KEYS) {
            let _ = td_alloc::push_in(self.budget, &mut sections, section);
        }
        sections
    }
}

enum Error {
    Message(&'static str),
    Window(String),
}

impl From<&'static str> for Error {
    fn from(message: &'static str) -> Self {
        Self::Message(message)
    }
}
impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::Window(message)
    }
}

fn run() -> Result<(), Error> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().ok_or(USAGE)?;
    let write = |_| Error::Message("Cannot write output");
    let dump = first == "--decode-bgra";
    let (preview, path) = match first.to_str() {
        Some("--decode-bgra") => (None, args.next().ok_or(USAGE)?),
        Some("-h" | "--help") => {
            return writeln!(std::io::stdout().lock(), "{USAGE}").map_err(write)
        }
        Some("--font-license") => {
            use td_ui::notices::{FONT_COPYING, FONT_LICENSE, FONT_PROVENANCE, OUTLINE_FACE};
            return writeln!(
                std::io::stdout().lock(),
                "{FONT_PROVENANCE}\n{FONT_COPYING}\n{FONT_LICENSE}\n{OUTLINE_FACE}"
            )
            .map_err(write);
        }
        Some("--preview") => {
            let frame = args
                .next()
                .and_then(|a| a.to_str()?.parse::<u64>().ok())
                .ok_or(USAGE)?;
            (Some(frame), args.next().ok_or(USAGE)?)
        }
        _ => (None, first),
    };
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let budget = Budget::new(40 << 20).map_err(|_| "Cannot allocate video index")?;
    const O_NONBLOCK: i32 = 0o4000;
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
        return Err("Expected a local regular video file".into());
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .map_err(|_| "Cannot open video")?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err("Expected a regular video file".into());
    }
    let mut movie = Movie::open(&mut file, &budget)?;
    if dump {
        let mut raw = Vec::new();
        let mut picture = player::empty();
        let mut sink = std::io::stdout().lock();
        let media::Info {
            width,
            height,
            frames,
            ..
        } = movie.info;
        for frame in 0..frames {
            movie.render(
                &mut file,
                Target {
                    frame,
                    width,
                    height,
                },
                &mut raw,
                &mut picture,
                &budget,
            )?;
            sink.write_all(&picture.bgra).map_err(write)?;
        }
        return sink.flush().map_err(write);
    }
    let surface = Surface::new(800, 600, Default::default()).map_err(|_| "Invalid window size")?;
    let mut player = Player::new(surface, movie.info);
    if let Some(frame) = preview {
        if frame >= movie.info.frames {
            return Err("Frame past the end of the video".into());
        }
        player.pause_at(frame);
        let target = player.target();
        movie.render(
            &mut file,
            target,
            &mut Vec::new(),
            &mut player.picture,
            &budget,
        )?;
        player.shown = Some(target);
        let ppm = td_ui::driven::paint_in(&budget, &player)
            .and_then(|frame| frame.into_ppm_in(&budget))
            .map_err(|_| "Cannot render preview")?;
        return std::io::stdout().lock().write_all(&ppm).map_err(write);
    }

    if let Some(track) = movie.audio.take() {
        player.attach(track, &file, &budget);
    }
    let endpoint = td_ui::wayland::endpoint(
        std::env::var_os("WAYLAND_SOCKET"),
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )?;
    let stream = td_ui::wayland::connect(endpoint)?;
    let face = td_ui::pinned_face::load_or_note(
        "td-video",
        std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
    );
    let worker = Worker {
        slot: Mutex::new(Slot::Idle(player::empty())),
        wake: Condvar::new(),
    };
    std::thread::scope(|scope| {
        let mut window = Window {
            player,
            worker: &worker,
            budget: &budget,
            interrupted: false,
        };
        let handle = std::thread::Builder::new()
            .spawn_scoped(scope, || worker.run(file, movie, &budget))
            .map_err(|_| "Cannot start video decoder")?;
        let mut renderer = td_ui::window::image_renderer(
            || Some(td_gpu_linux::RenderNode::discover()?.device()),
            td_gpu_linux::MixedImage::supports,
            td_gpu_linux::MixedImage::draw,
        );
        let result = td_ui::window::run_with_renderer(
            &mut window,
            stream,
            std::env::temp_dir(),
            face,
            None,
            Some(&mut renderer),
        );
        let error = window.player.error;
        drop(window);
        std::thread::ScopedJoinHandle::join(handle).map_err(|_| "Video decoder stopped")?;
        result?;
        if let Some(error) = error {
            return Err(error.into());
        }
        Ok(())
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let message = match &error {
                Error::Message(msg) => msg,
                Error::Window(msg) if msg.is_empty() => "Out of memory",
                Error::Window(msg) => msg.as_str(),
            };
            let _ = writeln!(std::io::stderr(), "td-video: {message}");
            ExitCode::FAILURE
        }
    }
}
