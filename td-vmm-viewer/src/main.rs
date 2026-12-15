//! A host Wayland window and interactive launcher for td-vmm.
mod input;
mod launch;
mod screen;

use input::Input;
use std::{env, io, path::Path, process::ExitCode, time::Duration};
use td_alloc::{Alloc, Budget};
use td_fs::SocketPath;
use td_ui::{
    client::{self, App, Client, Handled, KeyboardEvent},
    wayland::{self, Result},
    wire::Message,
};
use td_widgets::client::{keyboard_message, KeyboardMessage};

const APP_ID: &str = "td-vmm-viewer";
const USAGE: &str = "usage: td-vmm-viewer SCREEN KEYBOARD POINTER";
static DIAGNOSTICS: Alloc = Alloc::UNLIMITED;

fn diagnostic(text: &str) -> String {
    td_alloc::string_in(&DIAGNOSTICS, text).unwrap_or_default()
}

fn error(operation: &str, e: io::Error) -> String {
    td_alloc::format_in(&DIAGNOSTICS, format_args!("{operation}: {:?}", e.kind()))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Object {}
impl client::Tag for Object {
    fn retired(self) -> bool {
        match self {}
    }
}

fn window_titles(instance: Option<&str>) -> Result<(String, String)> {
    let name = instance.filter(|name| {
        !name.is_empty()
            && !name.starts_with('-')
            && name.len() <= 32
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    let title = match name {
        Some(name) => td_alloc::format_in(&DIAGNOSTICS, format_args!("td-vm: {name}")),
        None => td_alloc::format_in(&DIAGNOSTICS, format_args!("td-vmm")),
    }
    .map_err(|_| String::new())?;
    let waiting = td_alloc::format_in(&DIAGNOSTICS, format_args!("{title} — waiting for display"))
        .map_err(|_| String::new())?;
    Ok((title, waiting))
}

struct Viewer {
    title: String,
    waiting: String,
    client: Client<Object>,
    window: (usize, usize),
    shown: Option<screen::View>,
    resizing: bool,
    screen: screen::Shared,
    input: Input,
    now: u64,
}

impl App for Viewer {
    type Tag = Object;
    fn client(&mut self) -> &mut Client<Object> {
        &mut self.client
    }
    fn needs_descriptor(&self, _: &Message) -> Result<bool> {
        Ok(false)
    }
    fn descriptor_wait(&mut self) {}
    fn tick(&mut self, now: u64) -> Result<()> {
        self.now = now;
        Ok(())
    }

    fn event(&mut self, message: Message) -> Result<()> {
        let live = self.client.keyboard() == Some(message.object);
        let handled = self.client.handle(&message, self.now)?;
        // Translated strokes alone omit modifier presses and all breaks.
        if live && self.client.input().focused && message.opcode == 3 {
            if let KeyboardMessage::Key(_, key, pressed) = keyboard_message(&DIAGNOSTICS, &message)?
            {
                if (!pressed || self.shown.is_some()) && self.input.key(key, pressed)? {
                    if let Handled::Keyboard(KeyboardEvent::Key { stroke, .. }) = &handled {
                        if stroke.repeat {
                            self.input.repeating = Some(key);
                            self.client.arm(key, self.now);
                        }
                    }
                }
            }
        }
        match handled {
            Handled::Bound => {
                self.client.set_title(&self.waiting)?;
                self.client.set_app_id(APP_ID)?;
                self.client.commit()?;
            }
            Handled::Configure { size, serial } => {
                if let Some((width, height)) = size {
                    let mut next = self.window;
                    if width > 0 {
                        next.0 = width as usize;
                    }
                    if height > 0 {
                        next.1 = height as usize;
                    }
                    if next != self.window {
                        self.window = next;
                        self.resizing = true;
                        self.screen
                            .lock()
                            .map_err(|_| diagnostic("screen reader stopped"))?
                            .dirty = true;
                    }
                }
                self.client.acknowledge(serial)?;
            }
            Handled::CloseRequested => self.client.close(),
            Handled::Keyboard(KeyboardEvent::Focus(false)) => self.input.release()?,
            Handled::SeatRemoved => {
                self.input.release()?;
                self.input.leave()?;
            }
            Handled::Capabilities { keyboard, pointer } => {
                if !keyboard {
                    self.input.release()?;
                }
                if !pointer {
                    self.input.leave()?;
                }
            }
            Handled::Pointer(event) => self
                .input
                .pointer(event, self.shown.filter(|_| !self.resizing))?,
            Handled::GlobalRemoved { required: true, .. } => {
                return Err(diagnostic("required Wayland global removed"))
            }
            _ => {}
        }
        Ok(())
    }

    fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        if let Some(ended) = self
            .screen
            .lock()
            .map_err(|_| diagnostic("screen reader stopped"))?
            .ended
            .take()
        {
            self.client.close();
            return ended;
        }
        if !self.client.closed()
            && idle
            && self.shown.is_some()
            && Client::repeat(&mut self.client, now)?.is_some()
        {
            self.input.send_repeat()?;
        }
        let wait = self.client.wait_ms(now);
        self.client
            .connection()
            .set_wait(Duration::from_millis(wait));
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        if !self.client.can_present() {
            return Ok(());
        }
        let mut screen = self
            .screen
            .lock()
            .map_err(|_| diagnostic("screen reader stopped"))?;
        if !screen.dirty {
            return Ok(());
        }
        let mut next = None;
        let (width, height) = self.window;
        if self.client.present(width, height, &mut |pixels| {
            next = screen.paint((width, height), pixels)?;
            Ok(())
        })? {
            screen.dirty = false;
            drop(screen);
            if self.shown.is_some() != next.is_some() {
                if next.is_some() {
                    self.client.set_title(&self.title)?;
                } else {
                    self.client.set_title(&self.waiting)?;
                    self.client.cancel_repeat();
                    self.input.release()?;
                }
            }
            self.shown = next;
            self.resizing = false;
        }
        Ok(())
    }
}

fn paths(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<[SocketPath; 3]> {
    let mut next = || {
        let name = args.next().ok_or_else(|| diagnostic(USAGE))?;
        SocketPath::new(Path::new(&name)).map_err(|_| diagnostic(USAGE))
    };
    let [screen, keys, tablet] = [next()?, next()?, next()?];
    if args.next().is_some() || screen == keys || keys == tablet || screen == tablet {
        return Err(diagnostic(USAGE));
    }
    Ok([screen, keys, tablet])
}

fn run() -> Result<()> {
    if env::args_os().nth(1).is_some_and(|arg| arg == "--launch") {
        return launch::run(env::args_os().skip(2));
    }
    let [screen, keys, tablet] = paths(env::args_os().skip(1))?;
    let input = Input::new(keys, tablet)?;
    let endpoint = wayland::endpoint(
        env::var_os("WAYLAND_SOCKET"),
        env::var_os("WAYLAND_DISPLAY"),
        env::var_os("XDG_RUNTIME_DIR"),
    )?;
    let mut client = Client::new(wayland::connect(endpoint)?, env::temp_dir())?;
    let budget = Budget::new(7 << 20).map_err(|_| String::new())?;
    let screen = screen::start(&budget, screen, client.connection().waker()?)?;
    let (title, waiting) = window_titles(env::var("TD_VM_INSTANCE").ok().as_deref())?;
    let mut viewer = Viewer {
        title,
        waiting,
        client,
        window: (1280, 800),
        shown: None,
        resizing: false,
        screen,
        input,
        now: 0,
    };
    let result = client::run(&mut viewer);
    // The monitor may already have closed both input endpoints.
    let _ = viewer.input.release();
    result
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!(
                "{APP_ID}: {}",
                if why.is_empty() {
                    "storage refused"
                } else {
                    &why
                }
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_only_identify_valid_managed_instances() -> std::result::Result<(), String> {
        let default = window_titles(None)?;
        for bad in ["", "-desk", "a\nb", &"x".repeat(33)] {
            assert_eq!(window_titles(Some(bad))?, default);
        }
        let (title, waiting) = window_titles(Some("desk-1"))?;
        assert_eq!(title, "td-vm: desk-1");
        assert!(waiting.starts_with(&title));
        Ok(())
    }
}
