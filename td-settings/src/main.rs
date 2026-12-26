//! The desktop Settings shell. A section owns its controls and storage backend.
#![forbid(unsafe_code)]

mod desktop;
mod services;
mod worker;

use std::io::{self, Write};
use std::process::ExitCode;
use td_ui::chrome::{Status, Strip};
use td_ui::keys;
use td_ui::raster::{fill, Composition, Draw, Raster, Rect, Scale, Surface, PAPER};
use td_ui::wayland;
use td_ui::window::{self, Clipboard, Flow, Handler, Input};

const ID: &str = "td-settings";
const USAGE: &[u8] =
    b"usage: td-settings [--help]\nOpen Settings for this system, app themes, clock, Wi-Fi, updates and Forge Builder.\n";

// Window close waits until a write finishes or a client starts. The
// client's consent prompt and readback may outlive the window.
struct Handoff(td_alloc::BudgetShared<std::sync::OnceLock<()>>);
struct Launch(td_alloc::BudgetShared<std::sync::OnceLock<()>>);

impl Handoff {
    fn pair() -> Option<(Launch, Self)> {
        let budget = td_alloc::Budget::new(4096).ok()?;
        let gate = td_alloc::BudgetShared::new(&budget, std::sync::OnceLock::new()).ok()?;
        Some((Launch(gate.try_clone().ok()?), Self(gate)))
    }
}

impl Drop for Handoff {
    fn drop(&mut self) {
        self.0.wait();
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        let _ = self.0.set(());
    }
}

trait Section {
    const NAME: &'static str;
    const SHORTCUTS: &'static [(&'static str, &'static str)];

    fn header(&self, surface: Surface, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        if let Some(strip) = Strip::new(surface, 0, 0, 1) {
            strip
                .with_close_buttons(false)
                .emit([(Self::NAME, false)], damage, sink);
        }
    }
    fn builder_keys(&self) -> bool {
        false
    }

    fn input(&mut self, input: Input<'_>, surface: Surface);
    fn back(&mut self) -> bool;
    fn paste(&mut self, clipboard: &mut dyn Clipboard);
    fn paste_failed(&mut self) -> bool {
        false
    }
    fn poll(&mut self, now: u64) -> bool;
    fn wait_ms(&self, now: u64) -> u64;
    fn submitted(&mut self, surface: Surface);
    fn status(&self, surface: Surface, columns: usize) -> &'static str;
    fn emit(&self, surface: Surface, damage: Rect, sink: &mut dyn FnMut(Draw));
}

struct Settings<S> {
    surface: Surface,
    page: S,
    dirty: bool,
}

impl<S: Section> Composition for Settings<S> {
    fn surface(&self) -> Surface {
        self.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        fill(self.surface.bounds(), PAPER, damage, sink);
        self.page.header(self.surface, damage, sink);
        self.page.emit(self.surface, damage, sink);
        let status = Status::new(self.surface);
        status.emit(
            self.page.status(self.surface, status.columns()).chars(),
            damage,
            sink,
        );
    }
}

impl<S: Section> Handler for Settings<S> {
    fn app_id(&self) -> &str {
        ID
    }

    fn title(&self) -> &str {
        "Settings"
    }

    fn input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> Flow {
        match input {
            Input::Close => return Flow::Quit,
            Input::Key {
                chord: "Escape",
                repeat: false,
            } => {
                if !self.page.back() {
                    return Flow::Quit;
                }
            }
            Input::Key {
                chord: "C-v",
                repeat: false,
            } => self.page.paste(clipboard),
            _ => {
                if let Input::Resize(surface) = input {
                    self.surface = surface;
                }
                self.page.input(input, self.surface);
            }
        }
        self.dirty = true;
        Flow::Continue
    }

    fn notice(&mut self, message: &str) {
        // td-ui delivers failed and cancelled transfers here instead of Input::Paste.
        if message.starts_with("paste ") {
            self.dirty |= self.page.paste_failed();
        }
    }

    fn poll(&mut self, now: u64) -> Flow {
        self.dirty |= self.page.poll(now);
        Flow::Continue
    }

    fn wait_ms(&self, now: u64) -> u64 {
        self.page.wait_ms(now)
    }

    fn needs_redraw(&self) -> bool {
        self.dirty
    }

    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.surface = surface;
        raster.paint(self, surface.bounds()).map_err(|e| {
            let admission = td_alloc::Alloc::UNLIMITED;
            td_alloc::format_in(&admission, format_args!("{e}")).unwrap_or_default()
        })?;
        self.dirty = false;
        Ok(())
    }

    fn frame_submitted(&mut self, surface: Surface) {
        self.page.submitted(surface);
    }

    fn keys(&self) -> Vec<keys::Section> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut sections = Vec::new();
        if let Ok(section) = keys::Section::new_in(&admission, S::NAME, S::SHORTCUTS) {
            let _ = td_alloc::push_in(&admission, &mut sections, section);
        }
        if self.page.builder_keys() {
            if let Ok(section) = keys::Section::new_in(
                &admission,
                services::Services::NAME,
                services::Services::SHORTCUTS,
            ) {
                let _ = td_alloc::push_in(&admission, &mut sections, section);
            }
        }
        sections
    }
}

fn open(section: impl Section) -> io::Result<()> {
    let endpoint = wayland::endpoint(
        std::env::var_os("WAYLAND_SOCKET"),
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )
    .map_err(io::Error::other)?;
    let stream = wayland::connect(endpoint).map_err(io::Error::other)?;
    let surface = Scale::new(1)
        .and_then(|scale| Surface::new(window::DEFAULT_WIDTH, window::DEFAULT_HEIGHT, scale))
        .map_err(|_| io::Error::other("invalid window geometry"))?;
    let mut settings = Settings {
        surface,
        page: section,
        dirty: true,
    };
    let face = td_ui::pinned_face::load_styled_or_note(
        ID,
        std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
    );
    window::run(&mut settings, stream, std::env::temp_dir(), face).map_err(io::Error::other)
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let result = match (args.next().as_deref(), args.next()) {
        (None, None) => open(desktop::Desktop::new()),
        (Some(arg), None) if arg == "--help" || arg == "-h" => io::stdout().lock().write_all(USAGE),
        _ => {
            let _ = io::stderr().lock().write_all(USAGE);
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "{ID}: {e}");
            ExitCode::FAILURE
        }
    }
}
