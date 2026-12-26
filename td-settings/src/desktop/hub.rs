//! Network and software controls. The clients own all policy and persistence.
mod network;
mod render;

use self::network::{Kind, List, Network};
use super::{
    state::{read, report, Line},
    view::Layout,
};
use std::os::unix::fs::FileTypeExt;
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};
use td_ui::entry_model::{Action, EntryModel};
use td_ui::raster::Surface;
use td_ui::window::{Input, PointerPhase};

const SOFTWARE: &str = "/bin/td-software";
const CONTROL: &str = "/run/td-compositor/1000/td-control";
const ADMIN: &str = "/bin/td-admin";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Saved,
    Scan,
    Updates,
}
#[derive(Clone, Copy, PartialEq)]
enum Target {
    Read(Mode),
    Row(usize),
    Confirm,
    Cancel,
}

fn software() -> Command {
    let mut cmd = Command::new(SOFTWARE);
    cmd.env_remove("WAYLAND_SOCKET")
        .env("TD_CONTROL_SOCKET", CONTROL)
        .stdin(Stdio::null());
    cmd
}

#[derive(Clone, Copy, PartialEq)]
enum Update {
    Release,
    Source,
}
impl Update {
    fn command(self) -> Command {
        // Always take the consent route, even outside a launcher session.
        let text = match self {
            Self::Release => "admin-update update --no-reboot",
            Self::Source => "admin-update update-from-source --no-reboot",
        };
        let mut cmd = Command::new("/bin/td-authd");
        cmd.args(["request-hostname", text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }
}

#[derive(Default)]
struct Data {
    list: Option<List>,
    job: Line,
    connected: Line,
    software: bool,
    update: bool,
}
impl Data {
    fn load(mode: Mode) -> Self {
        let mut data = Self::default();
        let mut bytes = [0; 16385];
        if mode == Mode::Updates {
            let socket =
                |p: &str| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_socket());
            data.software = socket(CONTROL) && std::path::Path::new(SOFTWARE).is_file();
            data.update = socket("/run/td-authd/1000/hostname")
                && std::path::Path::new("/bin/td-authd").is_file()
                && std::path::Path::new(ADMIN).is_file();
            let mut cmd = Command::new(ADMIN);
            cmd.arg("status");
            if let Some(title) = report(cmd, &mut bytes).and_then(|text| text.lines().next()) {
                data.job = Line::parse(title);
            }
        } else {
            data.list = List::load(mode);
            if let Ok(status) = std::fs::File::open("/run/td-netd/status") {
                if let Some(link) = read(status, &mut bytes) {
                    data.connected = Line::network(link);
                }
            }
        }
        data
    }
}

enum Review {
    Network(Network, Option<EntryModel>),
    Update(Update),
}
impl Review {
    fn execute(self, mode: Mode, launch: crate::Launch) -> &'static str {
        match self {
            Self::Network(net, key) => match (net.apply(mode, key, launch), mode) {
                (true, Mode::Saved) => "Network forgotten.",
                (true, _) => "Saved. Check the connection above.",
                (false, Mode::Saved) => "Could not verify removal.",
                _ => "Join unconfirmed. Check saved networks.",
            },
            Self::Update(kind) => {
                let child = kind.command().spawn();
                drop(launch);
                if child.and_then(|mut c| c.wait()).is_ok_and(|s| s.success()) {
                    "Update queued. F5 checks progress."
                } else {
                    "Unconfirmed. Check status before retry."
                }
            }
        }
    }
}

pub(super) struct Hub {
    mode: Mode,
    data: Data,
    selected: usize,
    review: Option<Review>,
    invalid: bool,
    shown: Option<Surface>,
    pressed: Option<Target>,
    pending: Option<JoinHandle<(Data, &'static str)>>,
    manager: Option<Child>,
    handoff: Option<crate::Handoff>,
    notice: &'static str,
    result: &'static str,
}
impl Hub {
    pub(super) fn new(updates: bool) -> Self {
        Self {
            mode: if updates { Mode::Updates } else { Mode::Saved },
            data: Data::default(),
            selected: 0,
            review: None,
            invalid: false,
            shown: None,
            pressed: None,
            pending: None,
            manager: None,
            handoff: None,
            notice: "",
            result: "",
        }
    }

    pub(super) fn reset(&mut self) {
        self.pressed = None;
        self.shown = None;
    }
    pub(super) fn cancel(&mut self) -> bool {
        self.reset();
        if self.review.take().is_some() {
            self.notice = "";
            self.invalid = false;
            true
        } else {
            false
        }
    }
    pub(super) fn enter(&mut self) {
        if self.pending.is_none() && self.result.is_empty() && self.review.is_none() {
            self.start(
                if self.mode == Mode::Updates {
                    Mode::Updates
                } else {
                    Mode::Saved
                },
                None,
            );
        }
    }
    fn start(&mut self, mode: Mode, change: Option<Review>) {
        if self.pending.is_some() {
            return;
        }
        self.reset();
        self.selected = 0;
        self.invalid = false;
        self.result = "";
        self.notice = match (&change, mode) {
            (Some(Review::Update(_)), _) => "Review with Ctrl+Alt+Escape, then H.",
            (Some(_), Mode::Saved) => "Forgetting network…",
            (Some(_), _) => "Joining network…",
            (None, Mode::Scan) => "Scanning nearby networks…",
            _ => "Refreshing…",
        };
        self.mode = if change.is_some() && mode == Mode::Scan {
            Mode::Saved
        } else {
            mode
        };
        let next = self.mode;
        self.data = Data::default();
        let write = if let Some(op) = change {
            let Some((launch, gate)) = crate::Handoff::pair() else {
                self.notice = "Unable to start. F5 to refresh.";
                return;
            };
            self.handoff = Some(gate);
            Some((op, launch))
        } else {
            None
        };
        self.pending = thread::Builder::new()
            .spawn(move || {
                let message = write.map_or("", |(op, launch)| op.execute(mode, launch));
                (Data::load(next), message)
            })
            .ok();
        if self.pending.is_none() {
            self.notice = "Unable to start. F5 to refresh.";
        }
    }
    pub(super) fn wait(&self) -> u64 {
        if self.pending.is_some() {
            40
        } else if self.manager.is_some() {
            1000
        } else {
            u64::MAX
        }
    }
    pub(super) fn poll(&mut self) -> bool {
        let mut dirty = false;
        if self.pending.as_ref().is_some_and(JoinHandle::is_finished) {
            self.handoff = None;
            match self.pending.take().map(JoinHandle::join) {
                Some(Ok((data, result))) => {
                    self.data = data;
                    self.notice = "";
                    self.result = result;
                }
                _ => self.notice = "Could not read status.",
            }
            self.reset();
            dirty = true;
        }
        if let Some(manager) = &mut self.manager {
            let result = manager.try_wait();
            if !matches!(result, Ok(None)) {
                if self.pending.is_none()
                    && self.review.is_none()
                    && !matches!(result,Ok(Some(status)) if status.success())
                {
                    self.notice = "Software ended with an error.";
                }
                self.manager = None;
                dirty = true;
            }
        }
        dirty
    }
    pub(super) fn submitted(&mut self, surface: Surface) {
        self.shown = Some(surface);
    }

    fn len(&self) -> usize {
        if self.mode == Mode::Updates {
            3
        } else {
            self.data.list.as_ref().map_or(0, |list| list.len)
        }
    }
    fn offset(&self, l: Layout) -> usize {
        self.selected
            .saturating_add(1)
            .saturating_sub(Self::visible(l))
    }
    fn select(&mut self, index: usize) {
        if index >= self.len() {
            return;
        }
        self.selected = index;
        self.reset();
        self.notice = "";
        self.result = "";
        self.review = if self.mode == Mode::Updates {
            match index {
                0 if self.manager.is_some() => {
                    self.notice = "Software is already open.";
                    None
                }
                0 if self.data.software => {
                    self.manager = software().spawn().ok();
                    if self.manager.is_none() {
                        self.notice = "Could not open Software."
                    }
                    None
                }
                1 if self.data.update => Some(Review::Update(Update::Release)),
                2 if self.data.update => Some(Review::Update(Update::Source)),
                _ => {
                    self.notice = "This service is unavailable.";
                    None
                }
            }
        } else {
            let Some(net) = self
                .data
                .list
                .as_ref()
                .and_then(|list| list.get(index))
                .copied()
            else {
                return;
            };
            let key = match (self.mode, net.kind) {
                (Mode::Scan, Kind::Personal) => {
                    let Ok(mut field) = EntryModel::new(64) else {
                        self.notice = "Unable to edit.";
                        return;
                    };
                    field.set_masked(true);
                    Some(field)
                }
                (Mode::Scan, Kind::Unsupported) => {
                    self.notice = "Unsupported Wi-Fi security.";
                    return;
                }
                _ => None,
            };
            Some(Review::Network(net, key))
        };
    }

    fn apply(&mut self, target: Target) {
        if self.pending.is_some() {
            return;
        }
        match target {
            Target::Read(mode) => self.start(mode, None),
            Target::Row(index) => self.select(index),
            Target::Cancel => {
                self.cancel();
            }
            Target::Confirm => {
                if self.invalid {
                    return;
                }
                if let Some(Review::Network(_, Some(key))) = &self.review {
                    if !network::valid_key(key.text()) {
                        self.notice = "Use 8-63 ASCII bytes or 64 hex digits.";
                        return;
                    }
                }
                if let Some(change) = self.review.take() {
                    self.start(self.mode, Some(change));
                }
            }
        }
    }

    pub(super) fn input(&mut self, input: Input<'_>, l: Layout) {
        if !l.fits() || self.pending.is_some() {
            return;
        }
        let shown = self.shown == Some(l.0);
        match input {
            Input::CancelPointer => self.pressed = None,
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                ..
            } if shown => {
                let target = self.hit(l, x, y);
                if phase == PointerPhase::Press {
                    self.pressed = target;
                    if let (Some(Review::Network(_, Some(key))), Some(entry)) = (
                        &mut self.review,
                        l.entry().filter(|e| e.rect().contains(x, y)),
                    ) {
                        key.place(entry, x, y, extend);
                        key.reveal(entry);
                    }
                } else if phase == PointerPhase::Release {
                    if let Some(t) = self.pressed.take().filter(|t| Some(*t) == target) {
                        self.apply(t);
                    }
                }
            }
            Input::Key {
                chord: "C-Return",
                repeat: false,
            } if shown && self.review.is_some() => self.apply(Target::Confirm),
            Input::Key { chord, .. } if self.review.is_some() => {
                if let (Some(Review::Network(_, Some(key))), Some(action), Some(entry)) =
                    (&mut self.review, Action::from_chord(chord), l.entry())
                {
                    self.invalid = key.act(action).is_err();
                    key.reveal(entry);
                    self.notice = if self.invalid {
                        "Maximum 64 characters."
                    } else {
                        ""
                    };
                    self.reset();
                }
            }
            _ if self.review.is_some() => {}
            Input::Key {
                chord: "F5",
                repeat: false,
            } => self.start(self.mode, None),
            Input::Key {
                chord: "s" | "l",
                repeat: false,
            } if self.mode != Mode::Updates => {
                let mode = if matches!(input, Input::Key { chord: "s", .. }) {
                    Mode::Scan
                } else {
                    Mode::Saved
                };
                self.start(mode, None);
            }
            Input::Key {
                chord: "Return" | " ",
                repeat: false,
            } if shown => self.select(self.selected),
            _ => {
                let by = match input {
                    Input::Wheel { rows, .. } => rows,
                    Input::Key {
                        chord: "Up" | "S-Tab",
                        ..
                    } => -1,
                    Input::Key {
                        chord: "Down" | "Tab",
                        ..
                    } => 1,
                    _ => return,
                };
                self.selected = self
                    .selected
                    .saturating_add_signed(by)
                    .min(self.len().saturating_sub(1));
                self.reset();
            }
        }
    }

    pub(super) fn status(&self) -> &'static str {
        if !self.notice.is_empty() {
            self.notice
        } else if !self.result.is_empty() {
            self.result
        } else if self.review.is_some() {
            "Ctrl+Enter  Confirm    Esc  Cancel"
        } else if self.mode == Mode::Updates {
            "Enter  Open    F5  Refresh    F1  Keys"
        } else {
            "s  Scan    l  Saved    Enter  Choose"
        }
    }
}
