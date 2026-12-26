//! Settings navigation, the system overview and the user-owned controls.
mod hub;
mod state;
mod view;

use self::state::{Field, State, APPS, FIELDS, TOOLS};
use self::view::Layout;
use crate::{services::Services, worker, Section};
use std::process::{Child, Command};
use std::thread::{self, JoinHandle};
use td_ui::entry_model::{Action, EntryModel};
use td_ui::raster::{Draw, Rect, Surface};
use td_ui::window::{Clipboard, Input, PointerPhase};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Page {
    System,
    Appearance,
    Clock,
    Forge,
    Wifi,
    Updates,
}
const PAGES: &[(Page, &str)] = &[
    (Page::System, "System"),
    (Page::Appearance, "Themes"),
    (Page::Clock, "Time"),
    (Page::Forge, "Forge"),
    (Page::Wifi, "Wi-Fi"),
    (Page::Updates, "Updates"),
];

impl Page {
    fn count(self) -> usize {
        match self {
            Self::System => TOOLS.len(),
            Self::Appearance => APPS.len(),
            Self::Clock => FIELDS.len(),
            Self::Forge | Self::Wifi | Self::Updates => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Tab(Page),
    Row(usize),
    Swatch(usize, usize),
    Send,
    Cancel,
    Refresh,
}

struct Edit {
    field: Field,
    value: EntryModel,
    pasting: bool,
}

pub(super) struct Desktop {
    page: Page,
    selected: usize,
    focused: bool,
    shown: Option<Surface>,
    pressed: Option<Target>,
    state: State,
    edit: Option<Edit>,
    pending: Option<JoinHandle<(State, &'static str)>>,
    handoff: Option<crate::Handoff>,
    tools: [Option<Child>; TOOLS.len()],
    message: &'static str,
    forge: Services,
    wifi: hub::Hub,
    updates: hub::Hub,
}

impl Desktop {
    pub(super) fn new() -> Self {
        Self {
            page: Page::System,
            selected: 0,
            focused: false,
            shown: None,
            pressed: None,
            state: State::default(),
            edit: None,
            pending: None,
            handoff: None,
            tools: [const { None }; TOOLS.len()],
            message: "",
            forge: Services::new(worker::update),
            wifi: hub::Hub::new(false),
            updates: hub::Hub::new(true),
        }
    }

    fn hub(&mut self) -> Option<&mut hub::Hub> {
        match self.page {
            Page::Wifi => Some(&mut self.wifi),
            Page::Updates => Some(&mut self.updates),
            _ => None,
        }
    }
    fn reset(&mut self) {
        self.shown = None;
        self.pressed = None;
        if let Some(edit) = &mut self.edit {
            edit.pasting = false;
        }
    }

    fn switch(&mut self, page: Page, surface: Surface) {
        if self.page == page {
            return;
        }
        if let Some(hub) = self.hub() {
            hub.cancel();
        }
        if self.page == Page::Forge {
            self.forge.input(Input::Focus(false), surface);
        }
        self.reset();
        self.edit = None;
        self.selected = 0;
        self.page = page;
        if let Some(hub) = self.hub() {
            hub.enter();
        }
        if self.pending.is_none() {
            self.message = "";
        }
        if page == Page::Forge {
            self.forge.input(Input::Resize(surface), surface);
            self.forge.input(Input::Focus(self.focused), surface);
        }
    }

    fn start(
        &mut self,
        message: &'static str,
        work: impl FnOnce(crate::Launch) -> &'static str + Send + 'static,
    ) {
        if self.pending.is_some() {
            return;
        }
        self.reset();
        let Some((launch, gate)) = crate::Handoff::pair() else {
            self.message = "Could not start. Press F5 to retry.";
            return;
        };
        self.handoff = Some(gate);
        self.pending = thread::Builder::new()
            .spawn(move || {
                let result = work(launch);
                (State::observe(), result)
            })
            .ok();
        self.message = if self.pending.is_some() {
            message
        } else {
            "Could not start. Press F5 to retry."
        };
    }

    fn refresh(&mut self) {
        self.start("Reading settings…", |_| "");
    }

    fn open(&mut self, index: usize) {
        let Some((tool, _, _)) = TOOLS.get(index) else {
            return;
        };
        let Some(slot) = self.tools.get_mut(index) else {
            return;
        };
        if slot
            .as_mut()
            .is_some_and(|child| !matches!(child.try_wait(), Ok(Some(_))))
        {
            self.message = "Already open. Switch to its window.";
            return;
        }
        *slot = tool.command().spawn().ok();
        self.message = if slot.is_some() {
            "Window started."
        } else {
            "Unable to open this tool."
        };
    }

    fn begin(&mut self, layout: Layout) {
        let Some((field, _)) = FIELDS.get(self.selected).copied() else {
            return;
        };
        let mut value = match EntryModel::new(64) {
            Ok(value) => value,
            Err(_) => {
                self.message = "No space for editing.";
                return;
            }
        };
        let current = self.state.current(field).unwrap_or_default();
        let initial = match (field, current) {
            (Field::Auto, "on") => "off",
            (Field::Auto, "off") => "on",
            (Field::Utc, _) => "",
            _ => current,
        };
        if value.set_text(initial).is_err() {
            self.message = "Value is too long.";
            return;
        }
        if let Some(entry) = layout.entry() {
            value.reveal(entry);
        }
        self.reset();
        self.edit = Some(Edit {
            field,
            value,
            pasting: false,
        });
        self.message = "";
    }

    fn send(&mut self) {
        let Some(edit) = &self.edit else { return };
        if edit.pasting {
            return;
        }
        let Some(command) = edit.field.request(edit.value.text()) else {
            self.message = "Check the format and try again.";
            return;
        };
        let field = edit.field;
        self.edit = None;
        self.start("Review with Ctrl+Alt+Escape, then H.", move |launch| {
            Self::request(command, field, launch)
        });
    }

    fn request(mut command: Command, field: Field, launch: crate::Launch) -> &'static str {
        let child = command.spawn();
        drop(launch);
        if !child.and_then(|mut c| c.wait()).is_ok_and(|s| s.success()) {
            "Unconfirmed. Check values before retry."
        } else if field == Field::Host {
            "Saved. Restart to use the new name."
        } else {
            "Time setting applied."
        }
    }

    fn enabled(&self, index: usize) -> bool {
        self.pending.is_none()
            && match self.page {
                Page::System => self.state.tools.get(index) == Some(&true),
                Page::Appearance => self.state.themes.get(index).is_some_and(Option::is_some),
                Page::Clock => {
                    self.state.intake
                        && FIELDS
                            .get(index)
                            .is_some_and(|&(field, _)| self.state.current(field).is_some())
                }
                Page::Forge | Page::Wifi | Page::Updates => false,
            }
    }

    fn choose_theme(&mut self, index: usize, choice: &'static td_ui::theme::Theme) {
        if self.page != Page::Appearance || !self.enabled(index) {
            return;
        }
        self.selected = index;
        self.start("Saving theme…", move |_launch| {
            if state::save(index, choice) {
                "Saved. Reopen the app for its new look."
            } else {
                "Could not save this app's theme."
            }
        });
    }

    fn activate(&mut self, target: Target, layout: Layout) {
        match target {
            Target::Tab(page) => self.switch(page, layout.0),
            Target::Swatch(index, slot) => {
                if let Some(theme) = td_ui::theme::THEMES.get(slot) {
                    self.choose_theme(index, theme);
                }
            }
            Target::Send => self.send(),
            Target::Cancel => {
                self.back();
            }
            Target::Refresh => self.refresh(),
            Target::Row(index) => {
                self.selected = index;
                if !self.enabled(index) {
                    return;
                }
                match self.page {
                    Page::System => self.open(index),
                    Page::Appearance => {
                        if let Some(Some(current)) = self.state.themes.get(index) {
                            self.choose_theme(index, current.next());
                        }
                    }
                    Page::Clock => self.begin(layout),
                    Page::Forge | Page::Wifi | Page::Updates => {}
                }
            }
        }
    }

    fn edit_input(&mut self, input: Input<'_>, layout: Layout) {
        let (Some(edit), Some(entry)) = (&mut self.edit, layout.entry()) else {
            return;
        };
        let change = match input {
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                extend,
                ..
            } if entry.rect().contains(x, y) => {
                edit.pasting = false;
                edit.value.place(entry, x, y, extend);
                edit.value.reveal(entry);
                return;
            }
            Input::Paste(value) if std::mem::take(&mut edit.pasting) => edit.value.paste(value),
            Input::Key { chord, .. } => {
                let Some(action) = Action::from_chord(chord) else {
                    return;
                };
                edit.pasting = false;
                edit.value.act(action)
            }
            _ => return,
        };
        self.shown = None;
        self.pressed = None;
        self.message = if change.is_err() {
            "Enter a single line of up to 64 bytes."
        } else {
            ""
        };
        edit.value.reveal(entry);
    }

    fn navigate(&mut self, by: isize) {
        let count = self.page.count();
        if count != 0 {
            self.selected =
                (self.selected as isize + by.clamp(-1, 1)).rem_euclid(count as isize) as usize;
            self.pressed = None;
        }
    }
}

impl Section for Desktop {
    const NAME: &'static str = "Settings";
    const SHORTCUTS: &'static [(&'static str, &'static str)] = &[
        ("C-1..C-6", "open a Settings page"),
        ("s/l", "scan Wi-Fi or list saved networks"),
        ("Up/Down", "select a row"),
        (
            "Return",
            "open a tool, cycle an app theme or edit a setting",
        ),
        ("C-v", "paste in an entry"),
        ("C-Return", "request a change for secure review"),
        ("F5", "read current settings"),
        ("Escape", "cancel editing or close Settings"),
    ];

    fn builder_keys(&self) -> bool {
        self.page == Page::Forge
    }

    fn input(&mut self, input: Input<'_>, surface: Surface) {
        let layout = Layout(surface);
        match input {
            Input::Focus(focused) => {
                let first = focused && !self.focused;
                self.focused = focused;
                if let Some(hub) = self.hub() {
                    if !focused {
                        hub.cancel();
                    }
                }
                self.reset();
                if first
                    && !matches!(self.page, Page::Forge | Page::Wifi | Page::Updates)
                    && self.edit.is_none()
                    && self.message.is_empty()
                {
                    self.refresh();
                }
            }
            Input::Resize(_) => {
                if let Some(hub) = self.hub() {
                    hub.cancel();
                }
                self.reset();
                if let (Some(edit), Some(entry)) = (&mut self.edit, layout.entry()) {
                    edit.value.reveal(entry);
                }
            }
            Input::CancelPointer => self.pressed = None,
            _ if !self.focused => return,
            _ => {}
        }
        if let Input::Key {
            chord,
            repeat: false,
        } = input
        {
            let key = match chord {
                "C-1" => Some(Page::System),
                "C-2" => Some(Page::Appearance),
                "C-3" => Some(Page::Clock),
                "C-4" => Some(Page::Forge),
                "C-5" => Some(Page::Wifi),
                "C-6" => Some(Page::Updates),
                _ => None,
            };
            if let Some(page) = key {
                self.switch(page, surface);
                return;
            }
        }
        if let Input::Pointer { phase, x, y, .. } = input {
            let target = layout.hit(self.page, self.edit.is_some(), x, y);
            if phase == PointerPhase::Press {
                self.pressed = target.filter(|_| self.shown == Some(surface));
            } else if phase == PointerPhase::Release {
                if let Some(chosen) = self
                    .pressed
                    .take()
                    .filter(|&t| Some(t) == target && self.shown == Some(surface))
                {
                    self.activate(chosen, layout);
                    return;
                }
            }
        }
        if self.page == Page::Forge {
            self.forge.input(input, surface);
            return;
        }
        if self.focused {
            if let Some(hub) = self.hub() {
                hub.input(input, layout);
                return;
            }
        }
        if !self.focused || !layout.fits() {
            return;
        }
        if self.edit.is_some() {
            if matches!(
                input,
                Input::Key {
                    chord: "C-Return",
                    repeat: false
                }
            ) && self.shown == Some(surface)
            {
                self.send();
            } else {
                self.edit_input(input, layout);
            }
            return;
        }
        match input {
            Input::Key {
                chord: "F5",
                repeat: false,
            } => self.refresh(),
            Input::Key {
                chord: "Up" | "S-Tab",
                ..
            } => self.navigate(-1),
            Input::Key {
                chord: "Down" | "Tab",
                ..
            } => self.navigate(1),
            Input::Wheel { rows, .. } if rows != 0 => self.navigate(rows),
            Input::Key {
                chord: "Return" | " ",
                repeat: false,
            } if self.shown == Some(surface) => self.activate(Target::Row(self.selected), layout),
            _ => {}
        }
    }

    fn back(&mut self) -> bool {
        if let Some(hub) = self.hub() {
            return hub.cancel();
        }
        if self.page == Page::Forge {
            return self.forge.back();
        }
        if self.edit.take().is_some() {
            self.reset();
            self.message = "";
            true
        } else {
            false
        }
    }

    fn paste(&mut self, clipboard: &mut dyn Clipboard) {
        if self.page == Page::Forge {
            self.forge.paste(clipboard);
        } else if self.focused && self.shown.is_some() {
            if let Some(edit) = &mut self.edit {
                if !edit.pasting {
                    edit.pasting = clipboard.paste().is_ok();
                    self.shown = None;
                    self.pressed = None;
                    self.message = if edit.pasting {
                        ""
                    } else {
                        "Clipboard text unavailable."
                    };
                }
            }
        }
    }

    fn paste_failed(&mut self) -> bool {
        if !self.edit.as_ref().is_some_and(|edit| edit.pasting) {
            return false;
        }
        self.reset();
        self.message = "Paste stopped. Entry unchanged.";
        true
    }

    fn poll(&mut self, now: u64) -> bool {
        let mut dirty = self.forge.poll(now) && self.page == Page::Forge;
        dirty |= self.wifi.poll() && self.page == Page::Wifi;
        dirty |= self.updates.poll() && self.page == Page::Updates;
        if self.pending.as_ref().is_some_and(JoinHandle::is_finished) {
            self.handoff = None;
            if let Some(Ok((state, message))) = self.pending.take().map(JoinHandle::join) {
                self.state = state;
                self.message = message;
            } else {
                self.message = "Settings unavailable. Refresh to retry.";
                self.state = State::default();
            }
            self.reset();
            dirty = true;
        }
        for child in &mut self.tools {
            if let Some(process) = child {
                let result = process.try_wait();
                if matches!(result, Ok(None)) {
                    continue;
                }
                if self.page == Page::System && self.pending.is_none() {
                    self.message = if matches!(result,Ok(Some(status)) if status.success()) {
                        ""
                    } else {
                        "Window ended with an error."
                    };
                }
                *child = None;
                dirty = true;
            }
        }
        dirty
    }

    fn wait_ms(&self, now: u64) -> u64 {
        let delay = if self.pending.is_some() {
            40
        } else if self.tools.iter().any(Option::is_some) {
            1000
        } else {
            u64::MAX
        };
        delay
            .min(self.forge.wait_ms(now))
            .min(self.wifi.wait())
            .min(self.updates.wait())
    }

    fn submitted(&mut self, surface: Surface) {
        self.shown = self.focused.then_some(surface);
        if self.focused {
            if let Some(hub) = self.hub() {
                hub.submitted(surface);
            }
        }
        if self.page == Page::Forge {
            self.forge.submitted(surface);
        }
    }

    fn status(&self, surface: Surface, columns: usize) -> &'static str {
        if self.page == Page::Wifi {
            return self.wifi.status();
        }
        if self.page == Page::Updates {
            return self.updates.status();
        }
        if self.page == Page::Forge {
            return self.forge.status(surface, columns);
        }
        if !self.message.is_empty() {
            return self.message;
        }
        if self.edit.is_some() {
            "Ctrl+Enter  Request    Esc  Cancel"
        } else if columns < 64 {
            "Ctrl+1..6  Pages    F1  Keys    Esc  Close"
        } else {
            "Ctrl+1..6  Pages    Up/Down  Select    Enter  Choose    F1  Keys    Esc  Close"
        }
    }

    fn header(&self, surface: Surface, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        self.tabs(Layout(surface), damage, sink);
    }

    fn emit(&self, surface: Surface, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        if self.page == Page::Wifi {
            return self.wifi.emit(Layout(surface), self.focused, damage, sink);
        }
        if self.page == Page::Updates {
            return self
                .updates
                .emit(Layout(surface), self.focused, damage, sink);
        }
        if self.page == Page::Forge {
            self.forge.emit(surface, damage, sink);
        } else {
            self.content(Layout(surface), damage, sink);
        }
    }
}
