//! The window's state: the image's applications in a list, the selected
//! one's details and actions, the question Remove and Delete data ask, and
//! the status row. Pure: it hands `Job`s out through `take_jobs` and takes
//! the worker's `Reply`s, so a test drives it whole.

use td_ui::chrome::{Buttons, Item, List, Status as StatusRow, TextEntry, ROW};
use td_ui::confirmations::{self, Choice};
use td_ui::entry_model::{Action as Edit, EntryModel};
use td_ui::keys::{self, Section};
use td_ui::raster::{
    self, Composition, Draw, GlyphStyle, Primitive, Raster, Rect, Surface, INK, LINE_NUMBER, PAPER,
    WARNING,
};
use td_ui::window::{Input, PointerPhase};
use td_ui::{CELL_HEIGHT, CELL_WIDTH};

use crate::grants::{self, Access, Grant};
use crate::registry::Application;
use crate::snapshot::{
    Failure, Operation, Part, Progress, Record, Snapshot, Stage, ViewCache as CacheStatus,
    ViewGeneration as GenerationStatus, ViewStatus as Status,
};
use crate::worker::{Job, Reply};

/// How often a Flathub application's status is asked: while something
/// changes the cache, while nothing does, when root's record says the
/// image ships it after all, and after a failure. One the registry does
/// not declare from Flathub is never asked: the image ships it.
pub const POLL_ACTIVE_MS: u64 = 1000;
pub const POLL_IDLE_MS: u64 = 15_000;
pub const POLL_IMAGE_MS: u64 = 60_000;
pub const POLL_RETRY_MS: u64 = 5_000;

/// The most rows the list shows at once.
const LIST_ROWS: usize = 6;
/// A detail line's step below the last, in font pixels.
const LINE_STEP: usize = CELL_HEIGHT + 4;

/// What the selected application offers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Launch,
    Install,
    Update,
    Remove,
    DeleteData,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Self::Launch => "Launch",
            Self::Install => "Install",
            Self::Update => "Check now",
            Self::Remove => "Remove",
            Self::DeleteData => "Delete data",
        }
    }

    fn operation(self) -> Option<Operation> {
        match self {
            Self::Launch => None,
            Self::Install => Some(Operation::Install),
            Self::Update => Some(Operation::Update),
            Self::Remove => Some(Operation::Remove),
            Self::DeleteData => Some(Operation::DeleteData),
        }
    }
}

/// What the folders panel offers (DESIGN.md §4.3).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderAction {
    ShareReadOnly,
    ShareWritable,
    StopSharing,
    Back,
    /// While a folder is typed: share it.
    Share,
    Cancel,
}

impl FolderAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::ShareReadOnly => "Share read-only",
            Self::ShareWritable => "Share writable",
            Self::StopSharing => "Stop sharing",
            Self::Back => "Back",
            Self::Share => "Share",
            Self::Cancel => "Cancel",
        }
    }
}

/// A button of the window's strip: the application's, or the folders
/// panel's while it is open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Button {
    Application(Action),
    Folder(FolderAction),
}

impl Button {
    fn label(self) -> &'static str {
        match self {
            Self::Application(action) => action.label(),
            Self::Folder(action) => action.label(),
        }
    }
}

/// The folders panel for one Flathub application: the folders of the
/// human's its account is granted, as root's table holds them, one of
/// them selected, and the folder being typed to share.
struct Folders {
    name: String,
    display: String,
    listed: Option<Result<Vec<Grant>, String>>,
    asking: bool,
    selected: usize,
    typing: Option<(Access, EntryModel)>,
    /// The grant or revoke asked for, its access (none for a revoke) and
    /// its directory, until root answers.
    changing: Option<(Option<Access>, String)>,
}

impl Folders {
    fn grants(&self) -> &[Grant] {
        match &self.listed {
            Some(Ok(grants)) => grants,
            _ => &[],
        }
    }

    /// Whether a request is out: no other is asked meanwhile.
    fn busy(&self) -> bool {
        self.asking || self.changing.is_some()
    }

    fn actions(&self) -> Vec<(FolderAction, bool)> {
        let busy = self.busy();
        match &self.typing {
            Some((_, model)) => vec![
                (FolderAction::Share, !busy && !model.text().is_empty()),
                (FolderAction::Cancel, true),
            ],
            None => vec![
                (FolderAction::ShareReadOnly, !busy),
                (FolderAction::ShareWritable, !busy),
                (
                    FolderAction::StopSharing,
                    !busy && self.grants().get(self.selected).is_some(),
                ),
                (FolderAction::Back, true),
            ],
        }
    }
}

/// The panel's keys.
pub const FOLDER_KEYS: &[(&str, &str)] = &[
    ("Up/Down", "select a folder"),
    ("r", "share a folder read-only"),
    ("w", "share a folder writable"),
    ("x", "stop sharing the selected folder"),
    ("F5", "read the folders again"),
    ("Tab", "while typing: read-only or writable"),
    ("Return", "while typing: share it"),
    ("Escape", "cancel the typing, or go back"),
];
const FOLDER_KEYS_TITLE: &str = "Folders";
/// The most bytes a typed folder takes: the grant table's bound.
const FOLDER_BYTES: usize = grants::MAX_PATH_BYTES;

/// What a question confirms, for the entry it was asked about.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Act {
    Remove(usize),
    DeleteData(usize),
}

type Dialog = confirmations::Controller<Act, u64, ()>;

/// The window's own keys.
pub const KEYS: &[(&str, &str)] = &[
    ("Up/Down", "select the application above or below"),
    ("Home/End", "select the first or last application"),
    ("Return", "launch the application, or install it"),
    ("l", "launch"),
    ("i", "install"),
    ("c", "check for an update now"),
    ("x", "remove, keeping its data"),
    ("D", "delete a removed application's data"),
    (
        "f",
        "the folders of yours it can reach: share or stop sharing one",
    ),
    ("F5", "read every status again"),
    ("C-q", "quit"),
];
const KEYS_TITLE: &str = "Software";

/// How the selected application stands, as its status says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Standing {
    /// No status has been read yet.
    Unknown,
    /// The image ships it; it updates with the system.
    BuiltIn,
    NotInstalled,
    /// Installed; `stale` when the deployment changed what it is admitted
    /// under, so a launch revalidates it.
    Installed {
        stale: bool,
    },
}

/// Presentation growth refuses to an empty line, without allocating an error.
fn display_text(admission: &td_alloc::Alloc, args: std::fmt::Arguments<'_>) -> String {
    td_alloc::format_in(admission, args).unwrap_or_default()
}

/// Observations from bounded status polls, not a guessed download total.
#[derive(Clone, Copy)]
struct Transfer {
    progress: Progress,
    began: u64,
    changed: u64,
    rate: Option<u64>,
}

impl Transfer {
    fn observe(previous: Option<Self>, progress: Progress, now: u64) -> Self {
        let Some(old) = previous.filter(|old| {
            old.progress.stage == progress.stage
                && old.progress.part == progress.part
                && old.progress.bytes <= progress.bytes
                && old.progress.objects <= progress.objects
        }) else {
            return Self {
                progress,
                began: now,
                changed: now,
                rate: None,
            };
        };
        let elapsed = now.saturating_sub(old.changed);
        let changed =
            old.progress.bytes != progress.bytes || old.progress.objects != progress.objects;
        Self {
            progress,
            began: old.began,
            changed: if changed { now } else { old.changed },
            rate: if changed && elapsed > 0 {
                Some(
                    progress
                        .bytes
                        .saturating_sub(old.progress.bytes)
                        .saturating_mul(1000)
                        / elapsed,
                )
            } else {
                old.rate
            },
        }
    }
}

struct Entry {
    application: Application,
    snapshot: Option<Snapshot>,
    /// The last record root read: kept while later reads fail, so one
    /// failed read neither hides its actions nor closes a question.
    known: Option<Status>,
    /// The last request's failure.
    error: Option<String>,
    /// A status request is out.
    asking: bool,
    next_poll: u64,
    last_poll: u64,
    transfer: Option<Transfer>,
    /// An operation asked for whose start no status has shown yet.
    pending: Option<Operation>,
    /// Root started `pending`, or may have; the next status shows it.
    started: bool,
    /// The request for `pending` got no `ok` that said root did not act
    /// on it, so the next status decides whether it started.
    uncertain: bool,
    /// Asked to read again while a status request was out.
    again: bool,
    /// `last=` when `pending` was asked for, so an outcome an uncertain
    /// request did not cause is not taken for its own.
    last_before: Option<(Operation, Option<String>)>,
}

impl Entry {
    fn standing(&self) -> Standing {
        if self.application.flathub.is_none() {
            return Standing::BuiltIn;
        }
        let Some(status) = &self.known else {
            return Standing::Unknown;
        };
        match &status.cache {
            None => Standing::BuiltIn,
            Some(cache) => match &cache.current {
                None => Standing::NotInstalled,
                Some(current) => Standing::Installed {
                    stale: !current.serves,
                },
            },
        }
    }

    /// The cache as root last read it.
    fn cache(&self) -> Option<&CacheStatus> {
        self.known.as_ref()?.cache.as_ref()
    }

    /// Whether root's every read so far failed: a damaged cache, which
    /// `remove` clears.
    fn unreadable(&self) -> bool {
        self.known.is_none()
            && self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| matches!(snapshot.record, Record::Failed))
    }

    /// What runs on it: an operation asked for, root's, or another
    /// path's writer.
    fn running(&self) -> Option<Option<Operation>> {
        if let Some(pending) = self.pending {
            return Some(Some(pending));
        }
        let snapshot = self.snapshot.as_ref()?;
        if let Some(operation) = snapshot.operation {
            return Some(Some(operation));
        }
        snapshot.busy().then_some(None)
    }

    /// Whether its actions wait: something writes the cache, or root's
    /// record predates the operation that just ended.
    fn busy(&self) -> bool {
        self.running().is_some()
            || self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| matches!(snapshot.record, Record::Older(_)))
    }

    fn actions(&self) -> impl Iterator<Item = (Action, bool)> {
        let busy = self.busy();
        let runtime = self.application.is_runtime();
        let choices = match self.standing() {
            Standing::Unknown if self.unreadable() => [Some((Action::Remove, !busy)), None, None],
            Standing::Unknown | Standing::BuiltIn => [None; 3],
            Standing::NotInstalled => {
                let removed = self.cache().is_some_and(|cache| {
                    cache.previous.is_none() && (cache.checked.is_some() || cache.refused.is_some())
                });
                [
                    Some((Action::Install, !busy)),
                    (removed && !runtime).then_some((Action::DeleteData, !busy)),
                    None,
                ]
            }
            Standing::Installed { .. } => {
                let removing = matches!(self.running(), Some(Some(Operation::Remove)));
                [
                    (!runtime).then_some((Action::Launch, !removing)),
                    Some((Action::Update, !busy)),
                    Some((Action::Remove, !busy)),
                ]
            }
        };
        choices.into_iter().flatten()
    }

    /// The list's right column.
    fn meta(&self) -> &'static str {
        if self.error.is_some() {
            return "unreachable";
        }
        match self.running() {
            Some(Some(Operation::Install)) => return "installing",
            Some(Some(Operation::Update)) => return "checking",
            Some(Some(Operation::Remove)) => return "removing",
            Some(Some(Operation::DeleteData)) => return "deleting data",
            Some(None) => return "busy",
            None => {}
        }
        match self.standing() {
            Standing::Unknown if self.unreadable() => "unreadable",
            Standing::Unknown => "...",
            Standing::BuiltIn => "built in",
            Standing::NotInstalled => "not installed",
            Standing::Installed { stale: true } => "needs checking",
            Standing::Installed { stale: false } => "installed",
        }
    }

    /// What changes the dialog's question: its standing and whether it
    /// is busy.
    fn key(&self) -> (Standing, bool) {
        (self.standing(), self.busy())
    }
}

pub struct App {
    admission: td_alloc::Alloc,
    surface: Surface,
    entries: Vec<Entry>,
    selected: usize,
    first: usize,
    dialog: Option<Dialog>,
    /// Bumped whenever the selected application's standing changes, so a
    /// question asked about an older state closes unanswered.
    revision: u64,
    /// A press armed this button; its release on it activates it, if it
    /// is still offered there.
    armed: Option<Button>,
    /// The folders panel, while it is open.
    folders: Option<Folders>,
    /// A launch request is out.
    launching: bool,
    jobs: Vec<Job>,
    message: String,
    now_ms: u64,
    redraw: bool,
    quitting: bool,
    show_keys: bool,
}

/// Where a dialog may go: centred over the window's body.
fn dialog_rect(surface: Surface) -> Option<Rect> {
    let s = surface.scale.value() as i64;
    let cell = CELL_WIDTH as i64 * s;
    let row = ROW as i64 * s;
    let body = surface.height as i64 - row;
    let width = (surface.width as i64 - 2 * cell).min(72 * cell);
    let height = (10 * row).min(body);
    (width > 0 && height > 0).then(|| Rect {
        x: (surface.width as i64 - width) / 2,
        y: (body - height).max(0) / 2,
        width: width as u32,
        height: height as u32,
    })
}

/// The parts of the window, from the surface alone, so a press lands on
/// what was painted.
struct Layout {
    list: Option<List>,
    details: Rect,
    buttons_y: i64,
    /// The typed folder's field, while one is typed.
    entry: Option<TextEntry>,
}

impl App {
    /// A window over `applications`; `problem` says why there are none
    /// when the tables could not be read.
    pub fn new(applications: Vec<Application>, problem: Option<String>, surface: Surface) -> Self {
        Self::with_admission(td_alloc::Alloc::UNLIMITED, applications, problem, surface)
    }

    pub fn with_admission(
        admission: td_alloc::Alloc,
        applications: Vec<Application>,
        problem: Option<String>,
        surface: Surface,
    ) -> Self {
        let entries = applications
            .into_iter()
            .map(|application| Entry {
                application,
                snapshot: None,
                known: None,
                error: None,
                asking: false,
                next_poll: 0,
                last_poll: 0,
                transfer: None,
                pending: None,
                started: false,
                uncertain: false,
                again: false,
                last_before: None,
            })
            .collect::<Vec<_>>();
        let message = match problem {
            Some(problem) => problem,
            None if entries.is_empty() => "The image declares no applications".into(),
            None => String::new(),
        };
        Self {
            admission,
            surface,
            entries,
            selected: 0,
            first: 0,
            dialog: None,
            revision: 0,
            armed: None,
            folders: None,
            launching: false,
            jobs: Vec::new(),
            message,
            now_ms: 0,
            redraw: true,
            quitting: false,
            show_keys: false,
        }
    }

    pub fn admission(&self) -> &td_alloc::Alloc {
        &self.admission
    }

    pub fn title(&self) -> &str {
        "Software"
    }
    pub fn quitting(&self) -> bool {
        self.quitting
    }
    pub fn needs_redraw(&self) -> bool {
        self.redraw
    }
    pub fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }
    /// The status row's message, without the key hint.
    pub fn message(&self) -> &str {
        &self.message
    }
    /// The applications' names, in the list's order.
    pub fn names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.application.name.as_str())
            .collect()
    }
    pub fn selected(&self) -> Option<&str> {
        Some(self.entries.get(self.selected)?.application.name.as_str())
    }
    /// The selected application's standing.
    pub fn standing(&self) -> Option<Standing> {
        Some(self.entries.get(self.selected)?.standing())
    }
    /// The list's right column for each application.
    pub fn metas(&self) -> Vec<&'static str> {
        self.entries.iter().map(Entry::meta).collect()
    }
    /// The selected application's actions and whether each is enabled.
    pub fn actions(&self) -> Vec<(Action, bool)> {
        let mut choices = Vec::new();
        if let Some(entry) = self.entries.get(self.selected) {
            for choice in entry.actions() {
                if td_alloc::push_in(&self.admission, &mut choices, choice).is_err() {
                    return Vec::new();
                }
            }
        }
        choices
    }
    /// Whether the folders panel is open, and for which application.
    pub fn folders_of(&self) -> Option<&str> {
        Some(self.folders.as_ref()?.name.as_str())
    }
    /// The folders panel's buttons and whether each is enabled.
    pub fn folder_actions(&self) -> Vec<(FolderAction, bool)> {
        self.folders
            .as_ref()
            .map(Folders::actions)
            .unwrap_or_default()
    }
    /// The folders the panel lists, as root's table holds them.
    pub fn folder_grants(&self) -> Vec<Grant> {
        self.folders
            .as_ref()
            .map(|folders| folders.grants().to_vec())
            .unwrap_or_default()
    }
    /// The buttons the strip shows: the panel's while it is open.
    fn buttons(&self) -> Vec<(Button, bool)> {
        match &self.folders {
            Some(folders) => folders
                .actions()
                .into_iter()
                .map(|(action, enabled)| (Button::Folder(action), enabled))
                .collect(),
            None => self
                .actions()
                .into_iter()
                .map(|(action, enabled)| (Button::Application(action), enabled))
                .collect(),
        }
    }
    /// How long the loop may wait: briefly while anything is busy.
    pub fn wait_ms(&self) -> u64 {
        if self
            .entries
            .iter()
            .any(|entry| entry.busy() || entry.asking)
            || self.folders.as_ref().is_some_and(Folders::busy)
        {
            100
        } else {
            1000
        }
    }

    pub fn key_list(&self) -> Vec<Section> {
        let question = Section::new("Question", confirmations::KEYS);
        let window = Section::new(KEYS_TITLE, KEYS);
        let folders = Section::new(FOLDER_KEYS_TITLE, FOLDER_KEYS);
        if self.dialog_open() {
            vec![question, window, folders]
        } else if self.folders.is_some() {
            vec![folders, window, question]
        } else {
            vec![window, question, folders]
        }
    }

    pub fn take_show_keys(&mut self) -> bool {
        std::mem::take(&mut self.show_keys)
    }

    pub fn take_jobs(&mut self) -> Vec<Job> {
        std::mem::take(&mut self.jobs)
    }

    fn say(&mut self, message: impl Into<String>) {
        self.message = message.into();
        self.redraw = true;
    }

    /// Asks every status that is due.
    pub fn tick(&mut self, now_ms: u64) {
        self.now_ms = now_ms;
        let mut runtimes = [false; crate::flathub_app::FLATHUB_RUNTIMES.len()];
        for entry in &self.entries {
            if matches!(
                entry.running(),
                Some(Some(Operation::Install | Operation::Update))
            ) {
                if let Some(source) = crate::flathub_app::flathub_source(&entry.application.name) {
                    for (needed, runtime) in runtimes
                        .iter_mut()
                        .zip(crate::flathub_app::FLATHUB_RUNTIMES)
                    {
                        *needed |= *runtime == source.runtime;
                    }
                }
            }
        }
        for entry in &mut self.entries {
            if runtimes
                .iter()
                .zip(crate::flathub_app::FLATHUB_RUNTIMES)
                .any(|(needed, runtime)| *needed && runtime.name == entry.application.name)
            {
                entry.next_poll = entry
                    .next_poll
                    .min(entry.last_poll.saturating_add(POLL_ACTIVE_MS));
            }
            // An application the image ships has no cache to read.
            let flathub = entry.application.flathub.is_some();
            if flathub && !entry.asking && now_ms >= entry.next_poll {
                entry.asking = true;
                entry.last_poll = now_ms;
                self.jobs.push(Job::Status(entry.application.name.clone()));
            }
        }
    }

    fn refresh(&mut self) {
        for entry in &mut self.entries {
            entry.next_poll = 0;
            entry.again = entry.asking;
        }
        self.tick(self.now_ms);
        self.say("Reading every status again");
    }

    pub fn reply(&mut self, reply: Reply) {
        self.redraw = true;
        let before = self.entries.get(self.selected).map(Entry::key);
        match reply {
            Reply::Status(name, result) => self.status(&name, *result),
            Reply::Operation(operation, name, result) => {
                let now = self.now_ms;
                let display = self.display(&name);
                let Some(entry) = self.entry_mut(&name) else {
                    return;
                };
                entry.next_poll = now;
                match result {
                    Ok(()) => {
                        entry.started = true;
                        self.say(format!("{} {display}", operation.doing()));
                    }
                    Err(failure) if failure.definite => {
                        entry.pending = None;
                        self.say(format!(
                            "Root did not start the {}: {}",
                            operation.noun(),
                            failure.reason
                        ));
                    }
                    // It may have reached root: the next status decides.
                    Err(failure) => {
                        entry.started = true;
                        entry.uncertain = true;
                        self.say(format!(
                            "The {} of {display} may not have started: {}",
                            operation.noun(),
                            failure.reason
                        ));
                    }
                }
            }
            Reply::Launch(name, result) => {
                self.launching = false;
                let display = self.display(&name);
                match result {
                    Ok(()) => self.say(format!("Launching {display}")),
                    Err(error) => self.say(format!("Cannot launch {display}: {error}")),
                }
            }
            Reply::Grants(name, result) => self.listed(&name, result),
            Reply::Changed(name, result) => self.changed(&name, result),
        }
        if self.entries.get(self.selected).map(Entry::key) != before {
            self.revision += 1;
            self.armed = None;
            // A question asked about the older state closes now, unanswered.
            self.dialog_event(confirmations::Event::Other);
        }
    }

    fn display(&self, name: &str) -> String {
        self.entries
            .iter()
            .find(|entry| entry.application.name == name)
            .map_or_else(
                || name.to_string(),
                |entry| entry.application.display.clone(),
            )
    }

    fn entry_mut(&mut self, name: &str) -> Option<&mut Entry> {
        self.entries
            .iter_mut()
            .find(|entry| entry.application.name == name)
    }

    fn status(&mut self, name: &str, result: Result<Snapshot, String>) {
        let now = self.now_ms;
        let display = self.display(name);
        let Some(entry) = self.entry_mut(name) else {
            return;
        };
        entry.asking = false;
        let again = std::mem::take(&mut entry.again);
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(error) => {
                entry.error = Some(error);
                entry.transfer = None;
                entry.next_poll = now.saturating_add(POLL_RETRY_MS);
                return;
            }
        };
        entry.error = None;
        entry.transfer = match &snapshot.record {
            Record::Current(status) => status
                .cache
                .as_ref()
                .and_then(|cache| cache.progress)
                .map(|progress| Transfer::observe(entry.transfer, progress, now)),
            _ => None,
        };
        // The first status after root started an operation, or may have,
        // shows it running, already ended, or never started.
        let mut ended = None;
        let mut unstarted = None;
        if entry.started {
            if let Some(pending) = entry.pending.take() {
                if snapshot.operation.is_none() {
                    ended = snapshot.last.clone().filter(|(verb, _)| *verb == pending);
                    if entry.uncertain && snapshot.last == entry.last_before {
                        ended = None;
                    }
                    if ended.is_none() && entry.uncertain {
                        unstarted = Some(pending);
                    }
                }
            }
            entry.started = false;
            entry.uncertain = false;
        }
        if let Some(Some(running)) = entry.snapshot.as_ref().map(|old| old.operation) {
            if snapshot.operation.is_none() {
                ended = snapshot.last.clone().filter(|(verb, _)| *verb == running);
            }
        }
        let image =
            matches!(snapshot.record, Record::Current(ref status) if status.cache.is_none());
        let active = again
            || snapshot.busy()
            || entry.pending.is_some()
            || matches!(
                snapshot.record,
                Record::Unread | Record::Older(_) | Record::Failed
            );
        entry.next_poll = now.saturating_add(if again {
            0
        } else if active {
            POLL_ACTIVE_MS
        } else if image {
            POLL_IMAGE_MS
        } else {
            POLL_IDLE_MS
        });
        if let Some(status) = snapshot.status() {
            entry.known = Some(status.clone());
        }
        entry.snapshot = Some(snapshot);
        if let Some(operation) = unstarted {
            self.say(format!(
                "The {} of {display} did not start",
                operation.noun()
            ));
        }
        if let Some((operation, refusal)) = ended {
            match refusal {
                None => self.say(match operation {
                    Operation::Install => format!("{display} is installed"),
                    Operation::Update => format!("Checked {display} for an update"),
                    Operation::Remove => format!("Removed {display}; its data is kept"),
                    Operation::DeleteData => format!("Deleted {display}'s data"),
                }),
                Some(reason) => self.say(format!(
                    "The {} of {display} failed: {reason}",
                    operation.noun()
                )),
            }
        }
    }

    // ---- folders

    /// Opens the folders panel for the selected application, which must
    /// be one from Flathub (DESIGN.md §4.3): root grants an image-shipped
    /// one with an account of its own too, through `td-ctl`, and one that
    /// runs as the human nothing.
    fn open_folders(&mut self) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        if entry.application.is_runtime() {
            return self.say(display_text(
                &self.admission,
                format_args!(
                    "Runtimes have no folder grants; share folders with the sandbox or application."
                ),
            ));
        }
        let display = &entry.application.display;
        if entry.application.flathub.is_none() {
            return self.say(format!(
                "{display} ships with the system: this panel is for Flathub applications; \
                 `td-ctl grant application {}` grants one that runs as an account of its own",
                entry.application.name
            ));
        }
        let name = entry.application.name.clone();
        let display = display.clone();
        self.jobs.push(Job::Grants(name.clone()));
        self.folders = Some(Folders {
            name,
            display: display.clone(),
            listed: None,
            asking: true,
            selected: 0,
            typing: None,
            changing: None,
        });
        self.armed = None;
        self.say(format!("Reading the folders of yours {display} can reach"));
    }

    fn list_folders(&mut self) {
        let Some(folders) = &mut self.folders else {
            return;
        };
        if !folders.asking {
            folders.asking = true;
            self.jobs.push(Job::Grants(folders.name.clone()));
        }
    }

    fn listed(&mut self, name: &str, result: Result<Vec<Grant>, String>) {
        let Some(folders) = self.folders.as_mut().filter(|f| f.name == name) else {
            return;
        };
        folders.asking = false;
        if let Err(error) = &result {
            let error = format!("Cannot read {}'s folders: {error}", folders.display);
            self.say(error);
        }
        let Some(folders) = &mut self.folders else {
            return;
        };
        // A failed read keeps the last listing: what root last said.
        match result {
            Ok(grants) => {
                folders.selected = folders.selected.min(grants.len().saturating_sub(1));
                folders.listed = Some(Ok(grants));
            }
            Err(error) if folders.listed.is_none() => folders.listed = Some(Err(error)),
            Err(_) => {}
        }
    }

    fn changed(&mut self, name: &str, result: Result<&'static str, Failure>) {
        let Some(folders) = self.folders.as_mut().filter(|f| f.name == name) else {
            return;
        };
        let display = folders.display.clone();
        let Some((access, path)) = folders.changing.take() else {
            return;
        };
        let shown = grants::shown(&path);
        let message = match (result, access) {
            (Ok("unchanged"), Some(access)) => {
                format!("{display} already reaches {shown} {}", access.label())
            }
            (Ok(_), Some(access)) => format!(
                "{display} reaches {shown} {} from its next launch",
                access.label()
            ),
            (Ok(_), None) => format!("{display} no longer reaches {shown} from its next launch"),
            (Err(failure), _) if failure.definite => {
                format!("Nothing changed: {}", failure.reason)
            }
            (Err(failure), _) => format!(
                "The change may not have been made: {}; the list shows what root holds",
                failure.reason
            ),
        };
        self.say(message);
        // What root now holds, whatever the answer said.
        self.list_folders();
    }

    fn folder_act(&mut self, action: FolderAction) {
        let Some(folders) = &mut self.folders else {
            return;
        };
        if !folders.actions().contains(&(action, true)) {
            return;
        }
        match action {
            FolderAction::ShareReadOnly | FolderAction::ShareWritable => {
                let access = if action == FolderAction::ShareReadOnly {
                    Access::ReadOnly
                } else {
                    Access::ReadWrite
                };
                match EntryModel::new(FOLDER_BYTES) {
                    Ok(model) => {
                        folders.typing = Some((access, model));
                        self.say(format!(
                            "Type a folder below your home to share {}; Tab switches, Return shares",
                            access.label()
                        ));
                    }
                    Err(refusal) => self.say(format!("Cannot type a folder: {refusal}")),
                }
            }
            FolderAction::StopSharing => {
                let Some(grant) = folders.grants().get(folders.selected).cloned() else {
                    return;
                };
                folders.changing = Some((None, grant.path.clone()));
                self.jobs
                    .push(Job::Revoke(folders.name.clone(), grant.path.clone()));
                let message = format!("Asking root to stop sharing {}", grant.shown());
                self.say(message);
            }
            FolderAction::Back => {
                self.folders = None;
                self.say("");
            }
            FolderAction::Share => {
                let Some((access, model)) = folders.typing.take() else {
                    return;
                };
                let typed = model.text();
                let path = typed.strip_prefix("~/").unwrap_or(typed).to_string();
                self.jobs
                    .push(Job::Grant(folders.name.clone(), access, path.clone()));
                let message = format!(
                    "Asking root to share {} {}",
                    grants::shown(&path),
                    access.label()
                );
                folders.changing = Some((Some(access), path));
                self.say(message);
            }
            FolderAction::Cancel => {
                folders.typing = None;
                self.say("Nothing changed");
            }
        }
        self.redraw = true;
    }

    /// A key while the panel is open: the typed folder's, or the panel's.
    fn folder_key(&mut self, chord: &str, repeat: bool) {
        let entry = self.layout().entry;
        let Some(folders) = &mut self.folders else {
            return;
        };
        if let Some((access, model)) = &mut folders.typing {
            match chord {
                "Return" if !repeat => self.folder_act(FolderAction::Share),
                "Escape" if !repeat => self.folder_act(FolderAction::Cancel),
                "Tab" | "S-Tab" if !repeat => {
                    *access = match access {
                        Access::ReadOnly => Access::ReadWrite,
                        Access::ReadWrite => Access::ReadOnly,
                    };
                    self.redraw = true;
                }
                _ => {
                    let Some(edit) = Edit::from_chord(chord) else {
                        return;
                    };
                    match model.act(edit) {
                        Ok(_) => {
                            if let Some(entry) = entry {
                                model.reveal(entry);
                            }
                            self.redraw = true;
                        }
                        Err(refusal) => self.say(format!("Not typed: {refusal}")),
                    }
                }
            }
            return;
        }
        let count = folders.grants().len();
        match chord {
            "Up" => folders.selected = folders.selected.saturating_sub(1),
            "Down" => {
                folders.selected = folders
                    .selected
                    .saturating_add(1)
                    .min(count.saturating_sub(1));
            }
            _ if repeat => return,
            "r" => return self.folder_act(FolderAction::ShareReadOnly),
            "w" => return self.folder_act(FolderAction::ShareWritable),
            "x" => return self.folder_act(FolderAction::StopSharing),
            "Escape" => return self.folder_act(FolderAction::Back),
            "F5" => return self.list_folders(),
            _ => return,
        }
        self.redraw = true;
    }

    /// The panel's lines in the details' place.
    fn folder_details(folders: &Folders) -> Vec<(String, u32)> {
        let mut lines = vec![(
            format!("Folders of yours {} can reach", folders.display),
            INK,
        )];
        lines.push((
            "Its own account reaches only these, from its next launch; a running window keeps what it had."
                .into(),
            LINE_NUMBER,
        ));
        match &folders.listed {
            None => lines.push(("Reading them".into(), LINE_NUMBER)),
            Some(Err(error)) => lines.push((format!("They cannot be read: {error}"), WARNING)),
            Some(Ok(grants)) if grants.is_empty() => {
                lines.push(("None: it reaches no folder of yours.".into(), INK));
            }
            Some(Ok(grants)) => {
                for (index, grant) in grants.iter().enumerate() {
                    let mark = if index == folders.selected { ">" } else { " " };
                    lines.push((
                        format!("{mark} {} ({})", grant.shown(), grant.access.label()),
                        INK,
                    ));
                }
            }
        }
        if let Some((access, _)) = &folders.typing {
            lines.push((
                format!(
                    "Share {}: a folder below your home, which must be yours and exist.",
                    access.label()
                ),
                INK,
            ));
        }
        lines
    }

    // ---- actions

    fn act(&mut self, action: Action) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        if !entry.actions().any(|choice| choice == (action, true)) {
            return;
        }
        match action {
            // One launch at a time: the compositor answers each.
            Action::Launch if self.launching => {}
            Action::Launch => {
                let name = entry.application.name.clone();
                let message = display_text(
                    &self.admission,
                    format_args!("Asking for {}", entry.application.display),
                );
                self.launching = true;
                self.jobs.push(Job::Launch(name));
                self.say(message);
            }
            Action::Remove => self.ask(Act::Remove(self.selected)),
            Action::DeleteData => self.ask(Act::DeleteData(self.selected)),
            Action::Install | Action::Update => self.start(action, self.selected),
        }
    }

    fn start(&mut self, action: Action, index: usize) {
        let Some(operation) = action.operation() else {
            return;
        };
        let Some(entry) = self.entries.get_mut(index) else {
            return;
        };
        if !entry.actions().any(|choice| choice == (action, true)) {
            return self.say("The application changed; ask again");
        }
        entry.last_before = entry.snapshot.as_ref().and_then(|s| s.last.clone());
        entry.pending = Some(operation);
        entry.started = false;
        entry.uncertain = false;
        let name = entry.application.name.clone();
        let display = entry.application.display.clone();
        self.jobs.push(Job::Operation(operation, name));
        self.revision += 1;
        let asked = match operation {
            Operation::Install => "install",
            Operation::Update => "check for an update to",
            Operation::Remove => "remove",
            Operation::DeleteData => "delete the data of",
        };
        self.say(format!("Asking root to {asked} {display}"));
    }

    fn ask(&mut self, act: Act) {
        let (Act::Remove(index) | Act::DeleteData(index)) = act;
        let Some(entry) = self.entries.get(index) else {
            return;
        };
        let display = &entry.application.display;
        use std::borrow::Cow;
        let (title, label, details) = match act {
            Act::Remove(index)
                if self
                    .entries
                    .get(index)
                    .is_some_and(|entry| entry.application.is_runtime()) =>
            {
                (
                    display_text(&self.admission, format_args!("Remove {display}?")),
                    "Remove",
                    [
                        Cow::Borrowed(
                            "Sandboxes using it cannot start again until it is reinstalled; running sessions keep their files.",
                        ),
                        Cow::Borrowed(
                            "Removal is refused while an installed application needs this runtime.",
                        ),
                    ],
                )
            }
            Act::Remove(_) => (
                display_text(&self.admission, format_args!("Remove {display}?")),
                "Remove",
                [
                    Cow::Owned(display_text(
                        &self.admission,
                        format_args!(
                            "{display}'s download is deleted; installing it again fetches it again."
                        ),
                    )),
                    Cow::Owned(display_text(
                        &self.admission,
                        format_args!(
                            "Its data stays: {display}'s profile and settings are kept, and Delete data removes them afterwards."
                        ),
                    )),
                ],
            ),
            Act::DeleteData(_) => (
                display_text(&self.admission, format_args!("Delete {display}'s data?")),
                "Delete data",
                [
                    Cow::Owned(display_text(
                        &self.admission,
                        format_args!(
                            "{display}'s profile, settings and everything else it kept are deleted for good."
                        ),
                    )),
                    Cow::Borrowed("This cannot be undone."),
                ],
            ),
        };
        if title.is_empty() || details.iter().any(|s| s.is_empty()) {
            return self.say(String::new());
        }
        let details = details.each_ref().map(|s| s.as_ref());
        let Some(rect) = dialog_rect(self.surface) else {
            return self.say("The window is too small for the question");
        };
        let dialog = confirmations::Model::new(&title, label, &details, act, self.revision)
            .and_then(|model| Dialog::new(model, self.surface, rect, None));
        match dialog {
            Ok(dialog) => {
                self.dialog = Some(dialog);
                self.armed = None;
                self.say(format!(
                    "Tab to {label} and press Return, or Escape to keep it"
                ));
            }
            Err(error) => self.say(format!("Cannot ask: {error}")),
        }
    }

    fn dialog_event(&mut self, event: confirmations::Event) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        match dialog.event(Some(self.revision), false, event) {
            confirmations::Outcome::Ignored | confirmations::Outcome::Consumed => {}
            confirmations::Outcome::Changed => self.redraw = true,
            confirmations::Outcome::Closed { choice, .. } => {
                self.dialog = None;
                self.redraw = true;
                match choice {
                    Choice::Confirmed(Act::Remove(index)) => self.start(Action::Remove, index),
                    Choice::Confirmed(Act::DeleteData(index)) => {
                        self.start(Action::DeleteData, index);
                    }
                    Choice::Cancelled => self.say("Nothing changed"),
                    Choice::Stale => self.say("The application changed; ask again"),
                    Choice::Unavailable(_) => self.say("The window is too small for the question"),
                }
            }
        }
    }

    /// The default action: launch an installed application, else install.
    fn activate(&mut self) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        for wanted in [Action::Launch, Action::Install] {
            if entry.actions().any(|choice| choice == (wanted, true)) {
                return self.act(wanted);
            }
        }
    }

    /// Selects the application `name`, as the launcher's Install row
    /// asks, and returns whether the image declares it; a name it does
    /// not leaves the selection where it was.
    pub fn select_name(&mut self, name: &str) -> bool {
        let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.application.name == name)
        else {
            return false;
        };
        self.select(index);
        true
    }

    fn select(&mut self, index: usize) {
        let index = index.min(self.entries.len().saturating_sub(1));
        if index != self.selected {
            self.selected = index;
            self.revision += 1;
            self.armed = None;
            self.redraw = true;
            // The panel is the old selection's.
            self.folders = None;
        }
        if let Some(list) = self.layout().list {
            self.first = list.reveal(self.entries.len(), self.selected, self.first);
        }
    }

    // ---- input

    pub fn input(&mut self, input: Input<'_>) {
        match input {
            Input::Resize(surface) => {
                self.surface = surface;
                self.relayout();
            }
            Input::Close => self.quitting = true,
            Input::Focus(false) => {
                self.armed = None;
                self.dialog_event(confirmations::Event::FocusLost);
                self.redraw = true;
            }
            Input::Key { chord, repeat } => self.key(chord, repeat),
            Input::Pointer { phase, x, y, .. } => self.pointer(phase, x, y),
            Input::CancelPointer => {
                self.armed = None;
                self.redraw = true;
                self.dialog_event(confirmations::Event::Other);
            }
            Input::Wheel { rows, .. } if self.dialog.is_none() => {
                let target = if rows < 0 {
                    self.selected.saturating_sub(rows.unsigned_abs())
                } else {
                    self.selected.saturating_add(rows.unsigned_abs())
                };
                self.select(target);
            }
            _ => {}
        }
    }

    fn relayout(&mut self) {
        let surface = self.surface;
        if let Some(dialog) = &mut self.dialog {
            match dialog_rect(surface) {
                Some(rect) => {
                    let outcome = dialog.event(
                        Some(self.revision),
                        false,
                        confirmations::Event::Resize { surface, rect },
                    );
                    if matches!(outcome, confirmations::Outcome::Closed { .. }) {
                        self.dialog = None;
                        self.say("The window is too small for the question; nothing changed");
                    }
                }
                None => {
                    self.dialog = None;
                    self.say("The window is too small for the question; nothing changed");
                }
            }
        }
        self.select(self.selected);
        self.redraw = true;
    }

    fn key(&mut self, chord: &str, repeat: bool) {
        if chord == "C-q" {
            self.quitting = true;
            return;
        }
        if self.dialog.is_some() {
            let event = match confirmations::Key::from_chord(chord) {
                Some(key) => confirmations::Event::Key {
                    key,
                    repeated: repeat,
                },
                None => confirmations::Event::Other,
            };
            return self.dialog_event(event);
        }
        if self.folders.is_some() {
            return self.folder_key(chord, repeat);
        }
        match chord {
            "Up" => self.select(self.selected.saturating_sub(1)),
            "Down" => self.select(self.selected.saturating_add(1)),
            "Home" => self.select(0),
            "End" => self.select(self.entries.len()),
            _ if repeat => {}
            "Return" => self.activate(),
            "l" => self.act(Action::Launch),
            "i" => self.act(Action::Install),
            "c" => self.act(Action::Update),
            "x" => self.act(Action::Remove),
            "D" => self.act(Action::DeleteData),
            "f" => self.open_folders(),
            "F5" => self.refresh(),
            _ => {}
        }
    }

    fn pointer(&mut self, phase: PointerPhase, x: i64, y: i64) {
        if self.dialog.is_some() {
            return self.dialog_event(match phase {
                PointerPhase::Press => confirmations::Event::Press { x, y },
                PointerPhase::Move => confirmations::Event::Move { x, y },
                PointerPhase::Release => confirmations::Event::Release { x, y },
            });
        }
        // The status row is painted over everything below it, so it
        // takes its own presses first.
        let status = StatusRow::new(self.surface).rect().contains(x, y);
        let layout = self.layout();
        let actions = self.buttons();
        let labels: Vec<&str> = actions.iter().map(|(button, _)| button.label()).collect();
        let hit = (!status)
            .then(|| Buttons::new(self.surface, layout.buttons_y, &labels).hit(x, y))
            .flatten()
            .and_then(|index| actions.get(index))
            .map(|(button, _)| *button);
        match phase {
            PointerPhase::Press => {
                if self.armed.take().is_some() {
                    self.redraw = true;
                }
                if let Some(action) = hit {
                    if actions.contains(&(action, true)) {
                        self.armed = Some(action);
                        self.redraw = true;
                    }
                    return;
                }
                if status {
                    self.show_keys = true;
                    return;
                }
                if let Some(row) = layout.list.and_then(|list| list.hit(x, y)) {
                    self.select(self.first.saturating_add(row));
                }
            }
            PointerPhase::Move => {}
            PointerPhase::Release => {
                let armed = self.armed.take();
                if armed.is_some() {
                    self.redraw = true;
                }
                match armed.filter(|button| hit == Some(*button)) {
                    Some(Button::Application(action)) => self.act(action),
                    Some(Button::Folder(action)) => self.folder_act(action),
                    None => {}
                }
            }
        }
    }

    // ---- paint

    fn layout(&self) -> Layout {
        let surface = self.surface;
        let s = surface.scale.value();
        let margin = (CELL_WIDTH * s) as i64;
        let row = (ROW * s) as i64;
        let status = StatusRow::new(surface).rect();
        // As many rows as the strip wraps to on this width.
        let actions = self.buttons();
        let labels: Vec<&str> = actions.iter().map(|(button, _)| button.label()).collect();
        let strip = Buttons::new(surface, 0, &labels).rows() as i64;
        let buttons_y = (status.y - strip * row - margin / 2).max(0);
        let width = surface.width as i64 - 2 * margin;
        // The typed folder's field, one row above the buttons.
        let typing = self
            .folders
            .as_ref()
            .is_some_and(|folders| folders.typing.is_some());
        let entry = typing
            .then(|| {
                TextEntry::new(
                    surface,
                    Rect {
                        x: margin,
                        y: buttons_y - row - margin / 2,
                        width: u32::try_from(width).ok()?,
                        height: u32::try_from(row).ok()?,
                    },
                )
            })
            .flatten();
        let bottom = entry.map_or(buttons_y, |entry| entry.rect().y - margin / 2);
        let rows = self.entries.len().clamp(1, LIST_ROWS) as i64;
        let list = (width > 0)
            .then(|| Rect {
                x: margin,
                y: margin,
                width: width as u32,
                height: (rows * row) as u32,
            })
            .and_then(|rect| List::new(surface, rect));
        let top = list.map_or(margin, |list| {
            let rect = list.rect();
            rect.y + i64::from(rect.height) + margin
        });
        Layout {
            list,
            details: Rect {
                x: margin,
                y: top,
                width: width.max(0) as u32,
                height: (bottom - top).max(0) as u32,
            },
            buttons_y,
            entry,
        }
    }

    /// The selected application's details, line by line, with each
    /// line's ink.
    pub fn details(&self) -> Vec<(String, u32)> {
        if let Some(folders) = &self.folders {
            return Self::folder_details(folders);
        }
        self.entries
            .get(self.selected)
            .and_then(|entry| self.entry_details(entry).ok())
            .unwrap_or_default()
    }

    fn entry_details(&self, entry: &Entry) -> Result<Vec<(String, u32)>, td_alloc::Error> {
        let admission = &self.admission;
        let display = &entry.application.display;
        let mut lines = Vec::new();
        let mut line = |text: String, ink: u32| {
            if text.is_empty() {
                return Err(td_alloc::Error);
            }
            td_alloc::push_in(admission, &mut lines, (text, ink))
        };
        match entry.application.flathub {
            Some(source) => line(
                display_text(
                    admission,
                    format_args!("{display}, from Flathub ({source})"),
                ),
                INK,
            )?,
            None => line(td_alloc::string_in(admission, display)?, INK)?,
        }
        if entry.application.is_runtime() {
            line(
                display_text(
                    admission,
                    format_args!(
                        "Use with: td-sandbox runtime NAME {}",
                        entry.application.name
                    ),
                ),
                LINE_NUMBER,
            )?;
        }
        match entry.standing() {
            Standing::Unknown => match &entry.error {
                Some(error) => line(display_text(admission, format_args!("Its status cannot be read: {error}")), WARNING)?,
                None if entry.unreadable() => line(
                    td_alloc::string_in(admission, "Root cannot read its status, which a damaged download can cause: \
                     Remove deletes the download and keeps its data.")?,
                    WARNING,
                )?,
                None if entry.snapshot.is_some() => {}
                None => line(td_alloc::string_in(admission, "Reading its status")?, LINE_NUMBER)?,
            },
            Standing::BuiltIn => {
                line(
                    display_text(admission, format_args!("Built in: {display} ships with the system and updates with it.")),
                    INK,
                )?;
                line(td_alloc::string_in(admission, "It cannot be removed here.")?, LINE_NUMBER)?;
            }
            Standing::NotInstalled if entry.running().is_some() => line(display_text(admission, format_args!("Not installed yet.")), INK)?,
            Standing::NotInstalled => line(
                td_alloc::string_in(admission, "Not installed. Install downloads it from Flathub; nothing is fetched until you ask.")?,
                INK,
            )?,
            Standing::Installed { stale: false } => line(td_alloc::string_in(admission, "Installed.")?, INK)?,
            Standing::Installed { stale: true } => line(
                td_alloc::string_in(admission, "Installed, but a system update changed what it is admitted under: \
                 launching it checks the files it has again, and Check now fetches it again.")?,
                WARNING,
            )?,
        }
        // What is changing comes first, so a short window keeps it.
        if let Some(error) = entry.error.as_ref().filter(|_| entry.snapshot.is_some()) {
            line(
                display_text(
                    admission,
                    format_args!(
                        "Its status cannot be read now, so what follows may be old: {error}"
                    ),
                ),
                WARNING,
            )?;
        }
        // Progress only as just read: a writer killed mid-download can
        // leave the cache unreadable, and Remove must then stay on.
        let runtime_entry =
            crate::flathub_app::flathub_source(&entry.application.name).and_then(|source| {
                self.entries
                    .iter()
                    .find(|other| other.application.name == source.runtime.name)
            });
        let installing = matches!(
            entry.running(),
            Some(Some(Operation::Install | Operation::Update))
        );
        let progress_entry = if entry.transfer.is_some() {
            Some(entry)
        } else if installing {
            runtime_entry.filter(|other| other.transfer.is_some())
        } else {
            None
        };
        if let Some(progress_entry) = progress_entry.filter(|other| other.error.is_none()) {
            if let Some(transfer) = &progress_entry.transfer {
                if progress_entry.application.is_runtime() {
                    line(
                        display_text(
                            admission,
                            format_args!("Runtime: {}", progress_entry.application.name),
                        ),
                        INK,
                    )?;
                }
                progressing(admission, &mut line, &transfer.progress)?;
                let elapsed = self.now_ms.saturating_sub(transfer.began) / 1000;
                if transfer.progress.stage == Stage::Fetch {
                    let rate = std::fmt::from_fn(|f| {
                        if self.now_ms.saturating_sub(transfer.changed) > 5000 {
                            f.write_str("waiting for download progress")
                        } else if let Some(rate) = transfer.rate {
                            write!(f, "{}/s observed", size(rate))
                        } else {
                            f.write_str("measuring download speed")
                        }
                    });
                    line(
                        display_text(admission, format_args!("{rate}; {elapsed}s in this stage.")),
                        INK,
                    )?;
                } else {
                    line(
                        display_text(admission, format_args!("{elapsed}s in this stage.")),
                        LINE_NUMBER,
                    )?;
                }
            }
        } else if installing {
            line(
                display_text(
                    admission,
                    format_args!("Preparing the download or waiting for the next progress report."),
                ),
                INK,
            )?;
        }
        let cache = entry.cache();
        if let Some(snapshot) = &entry.snapshot {
            match (snapshot.operation, &snapshot.last) {
                (Some(operation), _) => line(
                    display_text(admission, format_args!("{} {display}.", operation.doing())),
                    INK,
                )?,
                (None, Some((operation, None))) => line(
                    display_text(
                        admission,
                        format_args!("The last {} finished.", operation.noun()),
                    ),
                    LINE_NUMBER,
                )?,
                (None, Some((operation, Some(reason)))) => line(
                    display_text(
                        admission,
                        format_args!("The last {} failed: {reason}", operation.noun()),
                    ),
                    WARNING,
                )?,
                (None, None) => {}
            }
            if matches!(snapshot.record, Record::Failed) {
                line(
                    td_alloc::string_in(admission, "Root could not read its status this time.")?,
                    WARNING,
                )?;
            }
        }
        if let Some(cache) = cache {
            if let Some(current) = &cache.current {
                generation(admission, &mut line, "Version", current)?;
            }
            if let Some(previous) = &cache.previous {
                let commit = short(
                    &previous
                        .application
                        .as_ref()
                        .unwrap_or(&previous.runtime)
                        .row
                        .commit,
                );
                line(
                    display_text(
                        admission,
                        format_args!("The previous version, commit {commit}, is kept beside it."),
                    ),
                    LINE_NUMBER,
                )?;
            }
            line(
                match cache.checked {
                    Some(time) => {
                        display_text(admission, format_args!("Last checked: {}", when(time)))
                    }
                    None => td_alloc::string_in(admission, "Last checked: never")?,
                },
                INK,
            )?;
            if let Some(refused) = &cache.refused {
                line(
                    display_text(
                        admission,
                        format_args!("Last refusal, {}: {}", when(refused.time), refused.reason),
                    ),
                    WARNING,
                )?;
            }
        }
        Ok(lines)
    }

    /// The status row's line.
    pub fn status_line(&self) -> String {
        let hint = format!("{}: keys", keys::CHORD);
        let shown = if self.message.is_empty() {
            "Return: launch or install  c: check now  x: remove  D: delete data"
        } else {
            self.message.as_str()
        };
        format!("{hint}  {shown}")
    }

    pub fn frame(&self) -> impl Composition + '_ {
        Frame { app: self }
    }

    pub fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        if surface != self.surface {
            self.surface = surface;
            self.relayout();
        }
        self.redraw = false;
        raster
            .paint(&Frame { app: self }, surface.bounds())
            .map_err(|error| error.to_string())
    }
}

/// A commit as a person compares it: its first twelve digits.
fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// A time as the details show it.
fn when(seconds: u64) -> impl std::fmt::Display {
    std::fmt::from_fn(move |f| {
        match i64::try_from(seconds)
            .ok()
            .and_then(td_civil::unix_to_civil_utc_checked)
        {
            Some(c) => write!(f, "{c} UTC"),
            None => f.write_str("an unreadable time"),
        }
    })
}

/// Bytes in decimal units, as a download is sized.
pub fn size(bytes: u64) -> impl std::fmt::Display {
    std::fmt::from_fn(move |f| {
        if bytes < 1000 {
            return write!(f, "{bytes} bytes");
        }
        let mut value = bytes as f64 / 1000.0;
        for unit in ["kB", "MB", "GB"] {
            if value < 1000.0 {
                return write!(f, "{value:.1} {unit}");
            }
            value /= 1000.0;
        }
        write!(f, "{value:.1} TB")
    })
}

/// A count with its thousands apart.
pub fn count(value: u64) -> impl std::fmt::Display {
    fn grouped(f: &mut std::fmt::Formatter<'_>, value: u64) -> std::fmt::Result {
        if value < 1000 {
            return write!(f, "{value}");
        }
        grouped(f, value / 1000)?;
        write!(f, ",{:03}", value % 1000)
    }
    std::fmt::from_fn(move |f| grouped(f, value))
}

fn measured(bytes: Option<u64>) -> impl std::fmt::Display {
    std::fmt::from_fn(move |f| match bytes {
        Some(n) => write!(f, "{}", size(n)),
        None => f.write_str("unmeasured"),
    })
}

/// A ref's last two parts, `org.freedesktop.Platform 25.08`.
fn named(exact_ref: &str) -> impl std::fmt::Display + '_ {
    std::fmt::from_fn(move |f| {
        let mut parts = exact_ref.split('/');
        match (parts.nth(1), parts.nth(1)) {
            (Some(id), Some(branch)) => write!(f, "{id} {branch}"),
            _ => f.write_str(exact_ref),
        }
    })
}

fn generation(
    admission: &td_alloc::Alloc,
    line: &mut impl FnMut(String, u32) -> Result<(), td_alloc::Error>,
    label: &str,
    current: &GenerationStatus,
) -> Result<(), td_alloc::Error> {
    let runtime = &current.runtime;
    let Some(application) = &current.application else {
        line(
            display_text(
                admission,
                format_args!(
                    "{label}: {} commit {} of {}",
                    named(&runtime.row.exact_ref),
                    short(&runtime.row.commit),
                    when(runtime.row.timestamp)
                ),
            ),
            INK,
        )?;
        line(
            display_text(
                admission,
                format_args!("Size on disk: {}", measured(runtime.bytes)),
            ),
            INK,
        )?;
        return Ok(());
    };
    line(
        display_text(
            admission,
            format_args!(
                "{label}: application commit {} of {}, on {} commit {}",
                short(&application.row.commit),
                when(application.row.timestamp),
                named(&runtime.row.exact_ref),
                short(&runtime.row.commit),
            ),
        ),
        INK,
    )?;
    line(
        display_text(
            admission,
            format_args!(
                "Size on disk: {} for the application, {} for its runtime",
                measured(application.bytes),
                measured(runtime.bytes)
            ),
        ),
        INK,
    )?;
    Ok(())
}

fn progressing(
    admission: &td_alloc::Alloc,
    line: &mut impl FnMut(String, u32) -> Result<(), td_alloc::Error>,
    progress: &Progress,
) -> Result<(), td_alloc::Error> {
    let doing = match progress.stage {
        Stage::Busy => "Starting",
        Stage::Resolve => "Asking Flathub what to fetch",
        Stage::Fetch => "Fetching",
        Stage::Materialize => "Writing the files",
        Stage::Validate => "Checking the files",
        Stage::Publish => "Publishing",
        Stage::Collect => "Collecting old versions",
        Stage::Revalidate => "Checking the files it has again",
        Stage::Remove => "Removing",
        Stage::DeleteData => "Deleting its data",
    };
    let part = match progress.part {
        Some(Part::Application) => " the application",
        Some(Part::Runtime) => " the runtime",
        None => "",
    };
    line(
        display_text(admission, format_args!("Working: {doing}{part}.")),
        INK,
    )?;
    if progress.objects_known > 0 || progress.bytes > 0 {
        line(
            display_text(
                admission,
                format_args!(
                    "{} downloaded; {} of {} objects found so far completed.",
                    size(progress.bytes),
                    count(progress.objects),
                    count(progress.objects_known),
                ),
            ),
            INK,
        )?;
    }
    if progress.stage == Stage::Fetch {
        line(
            display_text(
                admission,
                format_args!("Total download size is unknown; more objects may be discovered."),
            ),
            LINE_NUMBER,
        )?;
    }
    Ok(())
}

/// `text` cut into lines of at most `columns` characters, at spaces where
/// it has them.
fn wrap(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split(' ') {
        let mut word = word.to_string();
        loop {
            let used = current.chars().count();
            let length = word.chars().count();
            let gap = usize::from(used > 0);
            if used + gap + length <= columns {
                if gap == 1 {
                    current.push(' ');
                }
                current.push_str(&word);
                break;
            }
            if used > 0 {
                lines.push(std::mem::take(&mut current));
                continue;
            }
            let head: String = word.chars().take(columns).collect();
            word = word.chars().skip(columns).collect();
            lines.push(head);
            if word.is_empty() {
                break;
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

struct Frame<'a> {
    app: &'a App,
}

impl Composition for Frame<'_> {
    fn surface(&self) -> Surface {
        self.app.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let app = self.app;
        let surface = app.surface;
        let s = surface.scale;
        let bounds = surface.bounds();
        if let Some(clip) = bounds.intersection(damage) {
            sink(Draw {
                clip,
                primitive: Primitive::Fill {
                    rect: bounds,
                    color: PAPER,
                },
            });
        }
        let layout = app.layout();
        if let Some(list) = layout.list {
            let metas: Vec<&str> = app.entries.iter().map(Entry::meta).collect();
            let items = app
                .entries
                .iter()
                .zip(&metas)
                .skip(app.first)
                .map(|(entry, meta)| Item {
                    label: &entry.application.display,
                    meta,
                    enabled: true,
                    marked: false,
                });
            list.emit(
                items,
                app.first,
                app.selected,
                app.entries.len(),
                damage,
                sink,
            );
        }
        let cell = (CELL_WIDTH * s.value()) as i64;
        let step = (LINE_STEP * s.value()) as i64;
        let columns = usize::try_from(i64::from(layout.details.width) / cell.max(1)).unwrap_or(0);
        let mut y = layout.details.y;
        let bottom = layout.details.y + i64::from(layout.details.height);
        'lines: for (index, (text, ink)) in app.details().iter().enumerate() {
            let style = GlyphStyle::medium(*ink, PAPER);
            let style = if index == 0 { style.bold() } else { style };
            for piece in wrap(text, columns) {
                if y + step > bottom {
                    break 'lines;
                }
                raster::text_run(
                    s,
                    piece.chars(),
                    (layout.details.x, y),
                    layout.details,
                    style,
                    damage,
                    sink,
                );
                y += step;
            }
        }
        let typed = app
            .folders
            .as_ref()
            .and_then(|folders| folders.typing.as_ref());
        if let (Some(entry), Some((_, model))) = (layout.entry, typed) {
            entry.emit(
                model.field("folder below your home", true, true),
                damage,
                sink,
            );
        }
        let actions = app.buttons();
        let labels: Vec<&str> = actions.iter().map(|(button, _)| button.label()).collect();
        if !labels.is_empty() {
            Buttons::new(surface, layout.buttons_y, &labels).emit(
                actions
                    .iter()
                    .map(|(button, enabled)| (app.armed == Some(*button), *enabled)),
                damage,
                sink,
            );
        }
        StatusRow::new(surface).emit(app.status_line().chars(), damage, sink);
        if let Some(dialog) = &app.dialog {
            dialog.emit(damage, sink);
        }
    }
}
