//! The window's state and drawing (DESIGN.md §4), apart from the
//! compositor and the processes so it is tested on its own: a horizontal
//! split with the conversation list on the left, a td-ui tree table, and
//! on the right the active conversation's transcript, a td-ui message
//! list, over the composer, td-ui's editor pane, and a status row.
//!
//! The list holds every conversation, most recently active first. Each
//! conversation is a row of its own; one with a workspace (DESIGN.md §7)
//! names it in the status row.
//!
//! What the window must do outside itself (open a conversation, start a
//! new one, send a message, ask a failed turn again, save the split) it
//! asks through `Request`s, which the session takes after every input.
//!
//! The status row says the open conversation's model, the context its
//! last request used against the model's length, what the conversation
//! has cost, what today has, and the key's credit (DESIGN.md §4, §5).
//!
//! The open conversation's todo list (DESIGN.md §12), when it has one, is
//! drawn above the composer, collapsed to the item in progress; `C-t`
//! shows the whole list and `C-S-t` clears it. `C-S-p` pauses or resumes
//! the open conversation (§3).
//!
//! A menu bar holds the File, Conversation and Help menus (`menu`), which
//! a press on a header opens, `F10` opening File. File → Set OpenRouter
//! key… opens the key dialog (`keydialog`) and Conversation → Model… the
//! model picker (`picker`), each modal over the window until it closes;
//! Help → Keys opens the window's key list.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use td_ui::chrome::{segments_cells, Emphasis, Segment, Well, ROW};
use td_ui::editor::{Event as PaneEvent, Outcome as PaneOutcome};
use td_ui::keys::{self, Section};
use td_ui::messages::{self, Error as MessagesError, Message, Side, Target, Tone};
use td_ui::prose::Faces;
use td_ui::raster::{
    self, Composition, Draw, GlyphStyle, Primitive, Rect, Surface, BORDER, CHROME, INK, PAPER,
};
use td_ui::split;
use td_ui::tree_table::{self, Cell, Column, Lead, Model, Row as TreeRow};
use td_ui::window::{Clipboard, Input, PointerPhase};
use td_ui::{CELL_HEIGHT, CELL_WIDTH};

use crate::book::Book;
pub use crate::book::{Row, RowState};
use crate::chooser::Chooser;
use crate::composer::Composer;
use crate::config::{Mode, Network};
use crate::confirm::{self, Confirm};
use crate::cost;
use crate::key::Secret;
use crate::keydialog::{KeyDialog, Reply};
use crate::menu;
use crate::picker::{Offer, Picker};
use crate::picture::Reference;
#[cfg(test)]
use crate::post::Entry;
use crate::promptdialog::{PromptDialog, Reply as PromptReply};
use crate::protocol::{Up, MAX_TEXT};
use crate::store::{Event, Held, Id, Kind, Purpose, Role, Status, TaskStart, TodoItem};
use crate::supervisor::Update;
use crate::templatedialog::{Reply as TemplateReply, TemplateDialog};
use crate::tools;
use crate::workspace::Workspace;

/// A pasted picture held for the composer: what it is, and its bytes.
pub type Attached = (Reference, Arc<[u8]>);

/// The longest side a picture is decoded at for the transcript, which
/// shows none wider (DESIGN.md §4).
const SHOWN_AXIS: usize = 1024;

/// Why a hello came without the prefix (DESIGN.md §4).
const LONG_PREFIX: &str = "the conversation's prefix file is longer than the window is sent";

/// What the empty composer says, in place of its text.
const COMPOSER_HINT: &str = "Write a message; Return sends, S-Return adds a line";

/// The composer's text rows when the window has room for them.
const COMPOSER_ROWS: usize = 6;
/// The most rows the todo list takes when shown whole.
const TODO_ROWS: usize = 12;
/// The most rows the queued messages take.
const QUEUED_ROWS: usize = 3;
/// The most rows a question's own text takes in the strip.
const QUESTION_ROWS: usize = 6;
/// The header of the person's own messages in the transcript.
const YOU: &str = "you";
/// The split's child minima, in logical pixels.
const LIST_MIN: u32 = 160;
const CONVERSATION_MIN: u32 = 320;
/// The title uses the whole list; state is a compact prefix.
const COLUMNS: &[Column<'static>] = &[Column {
    title: "Conversation",
    minimum: 120,
    preferred: 320,
    numeric: false,
}];

/// A card a conversation asks the human, until decided or withdrawn: may
/// its call `call` run?
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Card {
    pub conversation: Id,
    /// The call it asks about, or a cold-resume card's turn.
    pub call: u64,
    pub title: String,
    pub details: Vec<String>,
    /// What its "always" answers would remember, when it offers them.
    pub always: Option<crate::rules::Offer>,
    /// A cold-resume card (DESIGN.md §14), answered compact first, resend
    /// whole or neither, not allow or deny.
    pub resume: bool,
}

/// `text`'s words after `lead`, wrapped at `columns`, the rows after the
/// first indented two more than `lead`; at most `rows`, the last ending in
/// an ellipsis when there is more.
fn wrap_words(lead: &str, text: &str, columns: usize, rows: usize) -> Vec<String> {
    let indent = " ".repeat(lead.chars().take_while(|c| *c == ' ').count() + 2);
    let mut lines: Vec<String> = Vec::new();
    let mut line = lead.to_string();
    let mut fresh = true;
    // A word wider than a row is broken across rows.
    let piece = columns.saturating_sub(indent.len() + 1).max(8);
    let pieces = text
        .split_whitespace()
        .map(tools::visible)
        .flat_map(|word| {
            let chars: Vec<char> = word.chars().collect();
            chars
                .chunks(piece)
                .map(|chunk| chunk.iter().collect::<String>())
                .collect::<Vec<_>>()
        });
    for word in pieces {
        if !fresh && line.chars().count() + 1 + word.chars().count() > columns {
            lines.push(std::mem::replace(&mut line, indent.clone()));
            line.pop();
        }
        line.push(' ');
        line.push_str(&word);
        fresh = false;
    }
    lines.push(line);
    if lines.len() > rows {
        lines.truncate(rows);
        if let Some(last) = lines.last_mut() {
            last.push_str(" \u{2026}");
        }
    }
    lines
}

/// A question a conversation's model asks the person (DESIGN.md §12),
/// until their next message answers it or it is withdrawn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Asked {
    pub conversation: Id,
    pub call: u64,
    pub question: String,
    pub options: Vec<String>,
}

/// The human's answer to a card (DESIGN.md §11): allow or deny this once,
/// or always, the rules for `bodies` added to their rules for this
/// workspace, or for every workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Answer {
    Once(bool),
    Always {
        allow: bool,
        everywhere: bool,
        bodies: Vec<String>,
    },
    /// Always, for a crossing: whether the asking conversation may `op`
    /// conversation `to`, that way only.
    Crossing {
        allow: bool,
        op: crate::rules::Crossed,
        to: String,
    },
    /// Allow this call and all the person may answer in its conversation.
    AllowAll,
}

/// What the list says of a conversation that asks the human.
pub const ASKS: &str = "asks you";
/// How long a card that came unbidden ignores keys and presses, so that
/// what the human was typing or clicking does not decide it.
const CARD_SETTLE: Duration = Duration::from_millis(750);

/// What the status row says of the open conversation, from its log.
#[derive(Clone, Debug, Default)]
struct Meter {
    /// Each request's sequence number, purpose and reservation.
    requests: Vec<(u64, Purpose, u64)>,
    /// Each turn reply's request and its message's index.
    replies: Vec<(u64, usize)>,
    /// The requests a usage record charged.
    charged: Vec<u64>,
    spent: u64,
    /// The last turn request's prompt and completion tokens.
    context: Option<u64>,
    /// The last turn failed in a way the human may ask again.
    retry: bool,
}

impl Meter {
    fn request(&self, seq: u64) -> Option<(Purpose, u64)> {
        self.requests
            .iter()
            .rev()
            .find(|(s, _, _)| *s == seq)
            .map(|(_, purpose, reserved)| (*purpose, *reserved))
    }
}

/// A count of tokens, short.
fn tokens(count: u64) -> impl std::fmt::Display {
    std::fmt::from_fn(move |f| {
        if count >= 10_000 {
            write!(f, "{}k", count / 1000)
        } else {
            write!(f, "{count}")
        }
    })
}

/// A reply the transcript draws as it streams in: its request, its
/// message's index, and whether that message has a reasoning section
/// (the first) before its text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Streaming {
    request: u64,
    index: usize,
    reasoning: bool,
}

/// A reply's text as its message's body: its Markdown styled, or as
/// written when styled text cannot hold it (DESIGN.md §4, "Markdown").
fn reply_body(message: Message, text: &str) -> Result<Message, MessagesError> {
    match crate::markdown::rich(text) {
        Some(rich) => message.rich(rich),
        None => message.text(text),
    }
}

/// The person's text as their message's body: as typed, its code styled
/// (`markdown::typed`), or plain when styled text cannot hold it.
fn typed_body(message: Message, text: &str) -> Result<Message, MessagesError> {
    match crate::markdown::typed(text) {
        Some(rich) => message.rich(rich),
        None => message.text(text),
    }
}

/// A notice of td-agent's own: a divider across the transcript labelled
/// by what it is about (DESIGN.md §4, Notices).
fn divider(topic: &str) -> Result<Message, MessagesError> {
    Message::new(topic).map(|m| m.side(Side::Divider))
}

/// What the open picker chooses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Picking {
    /// The open conversation's model.
    Model,
    /// The default model.
    Default,
    Desktop,
    /// A new conversation's workspace template.
    Template,
    /// A template made in the window, to edit or remove.
    Edit,
    /// A prompt to edit.
    Prompt,
}

/// Which dialog asked the clipboard for its text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Asker {
    Key,
    Template,
    Prompt,
}

/// How much of a background process's command its row shows.
const MAX_PROCESS_LABEL: usize = 120;
/// How many lines of a process's output make one entry of its view.
const OUTPUT_LINES: usize = 40;

/// What `item`'s fold is kept as: a template's by its name, whether it is
/// configured or not, so a fold outlasts its template's removal.
fn fold_key(item: &Item) -> Item {
    match item {
        Item::Group(Group::Unlisted(name)) => Item::Group(Group::Template(name.clone())),
        item => item.clone(),
    }
}

/// How soon a second press is a double press, which starts one
/// conversation, not two.
const DOUBLE_PRESS: Duration = Duration::from_millis(400);

/// What the status row says of an unconfined workspace, and what the
/// list puts after its conversations' titles (DESIGN.md §4, §8).
pub const UNCONFINED_STATUS: &str = "unconfined: no jail";
pub const UNCONFINED_MARK: &str = "[no jail]";
/// What the status row says of a conversation whose calls are all allowed.
pub const ALL_ALLOWED_STATUS: &str = "all allowed";

/// A state's mark in the list and how it stands out (DESIGN.md §4), in
/// one table so a mark and its lead never part: monochrome symbols keep
/// the state small without needing emoji fonts; what runs is in the
/// accent, a failure an alert, a restart a warning, what waits on the
/// person a badge, and the rest quiet. No state, no mark.
fn state_mark(state: &str) -> Option<(&'static str, Lead)> {
    Some(match state {
        "starting" => ("…", Lead::Quiet),
        "idle" => ("○", Lead::Quiet),
        "running" => ("▶", Lead::Accent),
        "restarting" => ("↻", Lead::Warning),
        "failed" => ("!", Lead::Alert),
        "paused" => ("‖", Lead::Quiet),
        "archived" => ("□", Lead::Quiet),
        "deleting" => ("×", Lead::Quiet),
        "archiving" => ("↓", Lead::Quiet),
        ASKS => ("?", Lead::Badge),
        _ => return None,
    })
}

fn state_label(state: &str, title: &str) -> String {
    match state_mark(state) {
        Some((icon, _)) => format!("{icon} {title}"),
        None => title.to_string(),
    }
}

fn state_lead(state: &str) -> Option<Lead> {
    state_mark(state).map(|(_, lead)| lead)
}

/// What one of the list's rows is (DESIGN.md §4): a way to start a
/// conversation, with those started so under it; a conversation; or one
/// of its background processes.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Item {
    Group(Group),
    Conversation(Id),
    Process(Id, u64),
    /// A sub-agent, by its conversation and its `Task` event.
    SubAgent(Id, u64),
    /// A conversation's sub-agents past those listed, which its log keeps.
    Earlier(Id),
}

/// A conversation's sub-agents as the list knows them (DESIGN.md §4).
#[derive(Debug, Default)]
struct Tasks {
    /// Each start, by its `Task` event's sequence number.
    starts: BTreeMap<u64, TaskStart>,
    /// The `task` calls of those whose result is not heard.
    running: BTreeSet<u64>,
}

/// One item of the status row: its text, the rank at which a narrow row
/// lets it go (the highest first, 0 never), and which it is, for the
/// shortenings that rename it.
struct StatusPart<T = String> {
    /// What it is, drawn quiet before its text: empty for none.
    label: &'static str,
    text: T,
    rank: u8,
    kind: StatusKind,
    emphasis: Emphasis,
    /// Whether it sits in the row's end group (DESIGN.md §4).
    end: bool,
    /// The share its meter shows, used of whole.
    meter: Option<(u64, u64)>,
}

impl<T> StatusPart<T> {
    /// An item of the start group, plain, with no label.
    fn plain(text: T, rank: u8) -> Self {
        Self {
            label: "",
            text,
            rank,
            kind: StatusKind::Other,
            emphasis: Emphasis::Plain,
            end: false,
            meter: None,
        }
    }
}
impl StatusPart {
    /// As the one-line status says it: its label, a space when it has
    /// text too, and its text, as wide as its segment's cells.
    fn line(&self) -> String {
        format!("{}{}{}", self.label, self.gap(), self.text)
    }

    fn gap(&self) -> &'static str {
        if self.label.is_empty() || self.text.is_empty() {
            ""
        } else {
            " "
        }
    }

    fn segment(&self) -> Segment<'_> {
        Segment {
            label: self.label,
            value: &self.text,
            emphasis: self.emphasis,
            end: self.end,
            meter: self.meter,
        }
    }
}

/// The status row's items a narrow row shortens rather than lets go.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StatusKind {
    Model,
    Mode,
    Other,
}

/// How many of a conversation's sub-agents the list shows, the most
/// recent; a row then says how many more its log keeps.
const MAX_SUB_AGENT_ROWS: usize = 20;

/// A top row of the list: what its conversations were started from.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Group {
    /// The Empty built-in: scratch workspaces.
    Empty,
    /// Directory…: a folder of the person's.
    Directory,
    /// A configured template.
    Template(String),
    /// A template no longer configured that conversations still name.
    Unlisted(String),
    /// No workspace: made without the jail, or before workspaces.
    Bare,
}

impl Group {
    /// The group conversation `workspace` is listed under, `templates`
    /// those configured.
    fn of(workspace: Option<&Workspace>, templates: &[(String, bool)]) -> Self {
        let named = |name: &str| {
            if templates.iter().any(|(t, _)| t == name) {
                Self::Template(name.to_string())
            } else {
                Self::Unlisted(name.to_string())
            }
        };
        match workspace {
            None => Self::Bare,
            Some(Workspace::Scratch) => Self::Empty,
            Some(Workspace::Directory(_)) => Self::Directory,
            Some(Workspace::Template(name)) => named(name),
            Some(Workspace::Repositories(r)) => named(&r.template),
        }
    }
}

/// What the window asks of the session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    /// A message given back has reached this far window.
    Received,
    /// A far window's first word: which it is, and whether a person asked for
    /// this connection, as only that may displace another window.
    Claim {
        token: String,
        asked: bool,
    },
    /// Open this conversation in its own process; the one open before is
    /// closed.
    Open(Id),
    /// Start a new conversation with no workspace, when none can be made.
    New,
    /// Start a new conversation in a scratch workspace: the Empty
    /// template; unconfined when it says so (DESIGN.md §8).
    NewScratch(bool),
    /// Start a new conversation in this directory, once admitted;
    /// unconfined when it says so.
    NewIn(PathBuf, bool),
    /// Start a new conversation from the configured template named.
    NewFrom(String),
    /// List folders for the directory chooser, as the workspaces they are for
    /// are the broker's: the first of `candidates` that can be read, each
    /// absolute, then, when `or_home` says so, the broker's home and the root,
    /// `from` said back; the session answers through `folders`.
    ListFolders {
        candidates: Vec<PathBuf>,
        or_home: bool,
        from: Option<String>,
    },
    /// Put `text` in force as the prompt `name` (DESIGN.md §13); the session
    /// answers `ask` through `prompt_saved` or `prompt_refused`.
    SetPrompt {
        ask: u64,
        name: crate::prompts::Name,
        /// What it held when the dialog opened: refused if the file has moved on.
        from: String,
        text: String,
    },
    /// Tell the window the prompts as they are.
    ListPrompts,
    /// Keep the template from the template dialog, in place of the one
    /// made in the window named `replacing`; the session answers through
    /// `template_saved` or `template_refused`.
    SaveTemplate {
        template: crate::config::Template,
        replacing: Option<String>,
    },
    /// Remove the template made in the window so named, as the human
    /// confirmed in its dialog.
    RemoveTemplate(String),
    /// Send the human's message to the open conversation.
    /// The composer's text and the pictures it names, in the order it
    /// names them.
    Send(String, Vec<Attached>),
    /// Ask the open conversation's failed turn again.
    Retry,
    /// Interrupt the open conversation's turn.
    Interrupt,
    /// Pause, or resume, the open conversation.
    Pause(bool),
    /// Clear the open conversation's todo list.
    ClearTodo,
    /// Compact the open conversation, with a focus for its summary
    /// (DESIGN.md §14).
    Compact(Option<String>),
    /// Review a revision of the open conversation's workspace
    /// (DESIGN.md §15, `/review`).
    Review(String),
    /// A schedule command from the composer (DESIGN.md §3).
    Schedule(crate::schedule::Command),
    /// The person's command `name` with its arguments, sent as their
    /// message, or `typed` as it is when there is no such command
    /// (DESIGN.md §15).
    Command {
        name: String,
        args: String,
        typed: String,
        pictures: Vec<Attached>,
    },
    /// List the person's commands.
    Commands,
    /// None refreshes an open panel. Some carries the command as typed,
    /// or an empty string when opened from the menu.
    DesktopTasks(Option<String>),
    /// Open a reply's link in the browser (DESIGN.md §4, "Markdown").
    OpenLink(String),
    /// List the person's skills.
    Skills,
    /// The human's answer to `conversation`'s cold-resume card for turn
    /// `turn` (DESIGN.md §14).
    Resume {
        conversation: Id,
        turn: u64,
        choice: crate::protocol::Resumed,
    },
    /// Draw the open conversation's transcript again from its log, as
    /// showing or folding tool activity asks.
    Redraw,
    /// Save the split's preferred share.
    SaveShare(u32, u32),
    /// Store the OpenRouter key from the key dialog, replacing a stored
    /// one only when `replace` says so; the session answers through
    /// `key_saved`, `key_exists` or `key_refused`.
    SaveKey {
        secret: Secret,
        replace: bool,
    },
    /// Write the diagnostics archive, from File → Export diagnostics.
    Export,
    /// Write one conversation's diagnostics archive, from its row's
    /// menu's Diagnostics.
    ExportConversation(Id),
    /// Show what request `request` of conversation `id` and its reply
    /// carried (DESIGN.md §4, the Debug button).
    Debug {
        id: Id,
        request: u64,
    },
    /// Delete this conversation for good, as the human confirmed.
    Delete(Id),
    /// Archive this conversation, or bring it back, from its row's menu.
    Archive {
        id: Id,
        archived: bool,
    },
    /// Kill conversation `id`'s background process `number`, from its
    /// row's menu (DESIGN.md §12).
    Kill {
        id: Id,
        number: u64,
    },
    /// Read the output of conversation `id`'s background process
    /// `number`; the session answers through `show_output`.
    Output {
        id: Id,
        number: u64,
    },
    /// Make this the default model, from Conversation → Default model….
    SetDefault(String),
    SetDesktop(String),
    /// Put conversation `conversation`'s workspace in this mode, from
    /// Conversation → Auto mode in this workspace (DESIGN.md §11).
    SetMode {
        conversation: Id,
        mode: Mode,
    },
    /// Allow all calls in `conversation`, or stop, from Conversation > Allow
    /// all in this conversation (DESIGN.md §11).
    SetAllAllowed {
        conversation: Id,
        on: bool,
    },
    /// Mark conversation `conversation`'s workspace as trusting the
    /// project instructions of `digest`, which its card showed, or as
    /// trusting none, from the card's chord (DESIGN.md §11).
    Trust {
        conversation: Id,
        digest: Option<String>,
    },
    /// Read what this conversation's workspace card shows; the session
    /// answers through `show_workspace` (DESIGN.md §7).
    Workspace(Id),
    /// The human answered the loss card of conversation `id`: delete it
    /// and its workspace (`remove`), or keep both (DESIGN.md §7).
    Remove {
        id: Id,
        remove: bool,
    },
    /// The human admitted `remotes` on the admission card, so template
    /// `template`'s workspace can be made (DESIGN.md §7).
    Admit {
        template: String,
        remotes: Vec<String>,
    },
    /// The human decided a card: whether call `call` of `conversation`
    /// may run (DESIGN.md §11).
    Decide {
        conversation: Id,
        call: u64,
        answer: Answer,
    },
    /// Close the window, from File → Quit.
    Quit,
    /// The open conversation's model and effort as the human chose them,
    /// whole; none is the default.
    Choose {
        model: Option<String>,
        effort: Option<String>,
    },
    /// The open conversation's routing as the human chose it; none is the
    /// default.
    Route {
        routing: Option<String>,
    },
}

impl Request {
    /// What the person typed that this carries, and its pictures: what goes back
    /// to the composer if it cannot be done.
    pub fn as_typed(&self) -> Option<(String, Vec<Attached>)> {
        match self {
            Request::DesktopTasks(Some(text)) if !text.is_empty() => {
                let a = td_alloc::Alloc::UNLIMITED;
                Some((td_alloc::string_in(&a, text).ok()?, Vec::new()))
            }
            Request::Send(text, pictures) => Some((text.clone(), pictures.clone())),
            Request::Command {
                typed, pictures, ..
            } => Some((typed.clone(), pictures.clone())),
            Request::Schedule(crate::schedule::Command::Add {
                when,
                text,
                catch_up,
            }) => {
                let catching = if *catch_up { "catch-up " } else { "" };
                Some((format!("/schedule {catching}{when} {text}"), Vec::new()))
            }
            Request::Compact(Some(text)) => Some((format!("/compact {text}"), Vec::new())),
            Request::Review(text) => Some((format!("/review {text}"), Vec::new())),
            _ => None,
        }
    }
}

/// What has the keyboard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Focus {
    List,
    Transcript,
    Composer,
}

impl Focus {
    pub fn word(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Transcript => "transcript",
            Self::Composer => "composer",
        }
    }
}

/// Which widget a held button's press landed on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Capture {
    /// The divider, with the share it had at the press.
    Split(split::Share),
    List,
    Transcript,
    Composer,
}

/// Where each part of the right side is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Regions {
    list: Rect,
    transcript: Rect,
    /// The todo list, empty when there is none.
    todo: Rect,
    /// The composer's well, its pane inside (`chrome::Well`).
    composer: Rect,
    status: Rect,
}

/// The focused widgets' keys for the key list, as `key` binds them; the
/// window's own chords are `control::BINDINGS`.
const LIST_KEYS: &[(&str, &str)] = &[
    ("Up/Down", "Select a conversation."),
    ("PageUp/PageDown", "Select a page away."),
    ("Home/End", "Select the first or last conversation."),
    ("Return", "Open the selected conversation."),
];
const TRANSCRIPT_KEYS: &[(&str, &str)] = &[
    ("Up/Down", "Scroll a row."),
    ("PageUp/PageDown", "Scroll a page."),
    ("Home/End", "Scroll to the top or the end."),
    ("M-Up/M-Down", "Focus the previous or next message."),
    ("Return", "Collapse or expand the focused message."),
    ("C-a", "Select the whole transcript."),
    ("C-c", "Copy the selection."),
    ("C-S-c", "Copy the focused message whole."),
    (DEBUG_CHORD, "Show the focused reply's request and reply."),
];
/// The caption of a reply's button that shows its request and reply.
pub const DEBUG: &str = "Debug";
/// The chord that does, on the focused message.
pub const DEBUG_CHORD: &str = "C-S-d";
/// That button's icon where the face has icons: a bug (Nerd Fonts'
/// `fa-bug`), and its tooltip.
const DEBUG_ICON: char = '\u{f188}';
const DEBUG_TIP: &str = "Show the request and reply (C-S-d)";
/// How long the pointer rests on a button before its tooltip shows.
const TIP_DELAY_MS: u64 = 500;
/// A streaming reply up to this long is drawn again at each delta; a
/// longer one at most once each `RESTYLE_MS`, since each drawing parses
/// and lays out the reply whole.
const RESTYLE_EAGER_BYTES: usize = 64 * 1024;
const RESTYLE_MS: u64 = 50;
const COMPOSER_KEYS: &[(&str, &str)] = &[
    (
        "Return/C-Return",
        "Send the text to the open conversation and empty the composer; blank text is not sent.",
    ),
    ("S-Return", "Start a new line."),
    ("C-c/C-Insert", "Copy the selection."),
    ("C-x", "Cut the selection."),
    ("C-v/S-Insert", "Paste."),
];

/// The window's state.
pub struct App {
    surface: Surface,
    /// The conversations, as the session's messages have them.
    book: Book,
    /// Rows opened here that the session has not answered yet.
    opening: u32,
    /// The pictures pasted into the composer and not yet sent, each named
    /// in its text by its label (DESIGN.md §4, Pictures).
    attached: Vec<Attached>,
    /// The pictures of the message being shown, as the session sent them;
    /// one not here shows as text.
    pictures: crate::view::Pictures,
    list: tree_table::Controller<usize>,
    split: split::Controller,
    transcript: messages::Controller,
    composer: Composer,
    regions: Option<Regions>,
    focus: Focus,
    focused: bool,
    capture: Option<Capture>,
    /// A card was set aside for the press now under way, which ends on any
    /// release, wherever it goes.
    made_way: bool,
    /// The configuration's mode, a workspace's own when the human's rules
    /// set none.
    mode: Mode,
    /// Each workspace's mode as the human's rules set it, by its key;
    /// none while the rules cannot be read, every workspace then `ask`.
    modes: Option<Vec<(String, Mode)>>,
    /// The conversations all calls are allowed in, by the human's rules.
    all_allowed: Vec<String>,
    /// `jev_required = false`: the classifier may allow on its reasoning
    /// stage alone, which the status row says (DESIGN.md §11).
    without_jev: bool,
    /// The settings that give each workspace its network policy
    /// (DESIGN.md §10), `network` and the templates' own, which the
    /// status row says.
    networks: crate::config::Client,
    /// td-agent's notes, which the Messages window shows.
    log: crate::notes::Log,
    /// What each of the list's rows is, by its id in the list.
    items: BTreeMap<usize, Item>,
    /// Each listed item's id, which it keeps while it is listed.
    item_ids: BTreeMap<Item, usize>,
    /// The last id given an item.
    next_item: usize,
    /// Each row's title with its state prefix, rebuilt when state
    /// changes, and how that prefix stands out.
    item_labels: BTreeMap<usize, (String, Option<Lead>)>,
    /// When a group last started a conversation, and which.
    started_in: Option<(Instant, Group)>,
    /// A conversation started since, its composer focused.
    composing: bool,
    /// Each conversation's sub-agents, as its log records them: read at
    /// start-up, then heard.
    sub_agents: BTreeMap<Id, Tasks>,
    /// A rebuild of the list put off until a replay ends.
    list_stale: bool,
    /// The sub-agent whose start the transcript is to show once its
    /// conversation's log has brought it.
    focus_task: Option<(Id, u64)>,
    /// The task whose transcript is open; none shows the parent.
    transcript_task: Option<u64>,
    /// Ownership of requests, replies and calls in the replayed log.
    task_requests: BTreeMap<u64, u64>,
    task_replies: BTreeMap<u64, u64>,
    task_calls: BTreeMap<u64, u64>,
    /// The last event of the log the open conversation's process is
    /// replaying, 0 for none.
    replaying_to: u64,
    /// The groups and conversations whose rows below are folded away.
    folded: BTreeSet<Item>,
    /// Whether the list shows archived conversations.
    show_archived: bool,
    /// Whether the transcript shows each tool call and result, rather
    /// than each step's summary line (DESIGN.md §4).
    show_activity: bool,
    /// The open conversation's messages sent and not yet taken, as the
    /// supervisor holds them.
    queued: Vec<String>,
    /// The questions conversations ask, the open one's above its
    /// composer.
    questions: Vec<Asked>,
    /// The last event each conversation's process read back from its log when it
    /// started, which is not news.
    read_back: BTreeMap<Id, u64>,
    /// The open conversation's todo list, and whether it is shown whole.
    todo: Vec<TodoItem>,
    todo_open: bool,
    /// Each user message's and sub-agent start's sequence number and its
    /// index in the transcript.
    messages: Vec<(u64, usize)>,
    /// Each started turn's sequence number and its user message's.
    turns: Vec<(u64, u64)>,
    /// The started effects that are `/review`s, of no message as a
    /// compaction is (DESIGN.md §15, `/review`).
    reviews: Vec<u64>,
    /// Each message that came of a request, and so has a Debug button:
    /// the request's sequence number and the message's index.
    exchanges: Vec<(u64, usize)>,
    /// The last event shown, so one heard twice (read from the log when a
    /// running conversation is opened again, then from its process) is
    /// shown once.
    last_seq: u64,
    meter: Meter,
    /// The reply streaming in, until its request ends.
    streaming: Option<Streaming>,
    /// A request whose reply the transcript could not draw as it came:
    /// its deltas are dropped, and its reply shown once logged.
    undrawn: Option<u64>,
    /// The streaming reply's text so far, drawn as Markdown.
    stream_text: String,
    /// When the streaming reply was last drawn, and whether text came
    /// since that it does not show yet.
    restyled: (u64, bool),
    /// Whether the streaming reply is shown as written, past what styled
    /// text holds: its text is then appended as it comes.
    stream_plain: bool,
    /// The model a conversation with none of its own uses.
    default_model: String,
    desktop_model: String,
    desktop_progress: (Option<Id>, String),
    /// Each model's context length, as the models list gives it.
    contexts: Vec<(String, u64)>,
    /// The configuration's reasoning effort.
    effort: String,
    /// The models list as the picker offers it.
    offers: Vec<Offer>,
    /// The open conversation's model and effort as the human chose them,
    /// from its log; none is the configuration's.
    choice: (Option<String>, Option<String>),
    /// The choices asked for and not yet heard logged, oldest first: the
    /// next one builds on the last, though the process has not taken it.
    asked: VecDeque<(Option<String>, Option<String>)>,
    /// The open conversation's routing as the human chose it, from its
    /// log, none being `default_routing`; and the latest asked for and
    /// not yet heard logged (DESIGN.md §5, Routing).
    routing: Option<String>,
    routing_asked: Option<Option<String>>,
    default_routing: String,
    /// A prefix is in force, shown or said not to be, since the
    /// transcript was last cleared, so a later one replaces it.
    system_shown: bool,
    /// The picker while it is open, modal over the window, and what it
    /// chooses.
    picker: Option<Picker>,
    /// The Messages window while it is open, modal over the window.
    notes: Option<crate::notes::Panel>,
    picking: Picking,
    /// The configured templates the template chooser lists after the
    /// built-ins, each a name and whether it names repositories.
    templates: Vec<(String, bool)>,
    /// The templates made in the window, which Edit template… lists.
    saved_templates: Vec<crate::config::Template>,
    /// The directory chooser while it is open, modal over the window, and
    /// the folder it last chose from, as the window's own home says nothing
    /// of the broker's machine.
    chooser: Option<Chooser>,
    chooser_start: Option<PathBuf>,
    /// What was last asked for the chooser and is not yet answered: to open
    /// it, while it is shut, else to list another folder.
    folders_asked: Option<Vec<PathBuf>>,
    /// Why what is shown may be old: a far broker that cannot be reached.
    away: Option<String>,
    /// Why no workspace can be made, when none can: said at once, before
    /// a directory is chosen.
    no_workspaces: Option<String>,
    /// Why there is no jail, when only unconfined workspaces can be made
    /// (DESIGN.md §8, `unconfined_without_jail`).
    jailless: Option<String>,
    /// The directory chooser is choosing an unconfined workspace's folder.
    chooser_unconfined: bool,
    /// The open workspace card's conversation and what its trust mark
    /// said when it was read: what its chord asks for.
    card_trust: Option<(Id, crate::card::Trust)>,
    /// The question before a conversation is deleted, or a card, while
    /// it is open, modal over the window; its revision counts the
    /// questions asked.
    confirm: Option<Confirm>,
    confirm_revision: u64,
    /// The cards the conversations ask, in the order they came; the open
    /// conversation's first is shown whenever nothing else is modal.
    cards: Vec<Card>,
    /// When the card shown appeared, and how long it ignores keys and
    /// presses from then.
    card_shown: Option<Instant>,
    settle: Duration,
    /// The card that could not be drawn, said once until one is.
    card_trouble: Option<(Id, u64)>,
    /// An admission card set aside when the window lost the keyboard:
    /// its template and remotes, asked again when it comes back.
    admission: Option<(String, Vec<String>)>,
    /// Loss cards not yet answered, each conversation's with its title,
    /// what its workspace reported and whether it is being archived:
    /// asked until answered, since the conversation stays stopped until
    /// then.
    removals: Vec<(Id, String, Vec<String>, bool)>,
    /// The loss card that could not be shown, said once.
    removal_trouble: Option<Id>,
    /// The menu's revision: it is built again, from the state of the
    /// moment, each time it opens.
    menu_revision: u64,
    /// The conversation the menu is the row menu of, while it is one.
    menu_row: Option<Id>,
    /// The background process whose row menu is open.
    menu_process: Option<(Id, u64)>,
    /// Each conversation's background processes running, as its events
    /// say, by number with its command (DESIGN.md §12).
    processes: BTreeMap<Id, Vec<(u64, String)>>,
    credit: Option<String>,
    today: Option<u64>,
    limits: cost::Limits,
    requests: Vec<Request>,
    /// The bar's menu, closed until opened.
    menu: menu::Menu,
    /// Help → Keys was chosen during the input `input_live` delivers;
    /// cleared before each, so a choice through another path (the
    /// control seam's) never reaches the window.
    keys_chosen: bool,
    /// An input of `input_live` is being handled: only the human's own
    /// pointer or keyboard sets a workspace's mode (DESIGN.md §11), never
    /// the control seam.
    live: bool,
    /// The key dialog while it is open, modal over the window.
    dialog: Option<KeyDialog>,
    /// The template dialog, while it is open: modal over the window, as
    /// the key dialog is.
    template: Option<TemplateDialog>,
    /// The prompt dialog, while it is open.
    prompt: Option<PromptDialog>,
    /// The prompts as the broker holds them.
    prompts: Vec<crate::prompts::Entry>,
    /// The last save asked for, so that an answer finds its own dialog.
    prompt_asks: u64,
    /// Where the key file is, as the dialog says it; none when there is
    /// no configuration directory to put it in.
    key_path: Option<String>,
    /// Whether the session has a key to hand the conversations.
    keyed: bool,
    /// Where the press that is the dialog's latest input was, to keep a
    /// confirmation's action from under it; none after a key.
    press: Option<(i64, i64)>,
    /// The key dialog asked the clipboard for its text, and the paste has
    /// not come: it is the dialog's, and dropped if the dialog has gone,
    /// never the composer's.
    dialog_paste: Option<Asker>,
    clock: u64,
    /// What in the transcript the pointer rests on that has a tooltip, by
    /// message and target, since when, and whether its tooltip shows.
    tip_target: Option<(usize, Target)>,
    tip_since: Option<u64>,
    tip_shown: bool,
    /// Where the pointer was last told to be, and where it was when its
    /// tooltip was put away: none shows again until it moves from there.
    pointer_at: Option<(i64, i64)>,
    tip_held_at: Option<(i64, i64)>,
    /// The zone a message's time is shown in.
    zone: td_civil::Zone,
    dirty: bool,
    /// Counts the changes that need a paint, so a driven input can say
    /// whether it changed anything whether or not a paint has happened.
    generation: u64,
}

/// The window's split at `share` (first and total pixels), or a third.
fn split_at(
    share: Option<(u32, u32)>,
    surface: Surface,
) -> Result<split::Controller, split::Error> {
    let share = share
        .and_then(|(first, total)| split::Share::new(first, total))
        .unwrap_or_else(|| split::Share::new(1, 3).unwrap_or_default());
    split::Controller::new(
        split::Config {
            axis: split::Axis::Horizontal,
            first_min: LIST_MIN,
            second_min: CONVERSATION_MIN,
        },
        share,
        surface,
        body(surface),
    )
}

impl App {
    /// The window over `surface`, its split at `share` (first and total
    /// pixels) when one was saved.
    pub fn new(surface: Surface, share: Option<(u32, u32)>, mode: Mode) -> Result<Self, String> {
        let split = split_at(share, surface).map_err(|e| e.to_string())?;
        let model = Model::new(&[], COLUMNS).map_err(|e| e.to_string())?;
        let mut app = Self {
            attached: Vec::new(),
            pictures: crate::view::Pictures::new(),
            surface,
            book: Book::default(),
            opening: 0,
            list: tree_table::Controller::new(model, surface, surface.bounds())
                .map_err(|e| e.to_string())?,
            split,
            transcript: messages::Controller::new(surface, surface.bounds())
                .map_err(|e| e.to_string())?,
            composer: Composer::new()?,
            regions: None,
            focus: Focus::Composer,
            focused: true,
            capture: None,
            made_way: false,
            mode,
            modes: Some(Vec::new()),
            all_allowed: Vec::new(),
            without_jev: false,
            networks: crate::config::Client::default(),
            log: crate::notes::Log::default(),
            items: BTreeMap::new(),
            item_ids: BTreeMap::new(),
            next_item: 0,
            item_labels: BTreeMap::new(),
            started_in: None,
            composing: false,
            sub_agents: BTreeMap::new(),
            list_stale: false,
            focus_task: None,
            transcript_task: None,
            task_requests: BTreeMap::new(),
            task_replies: BTreeMap::new(),
            task_calls: BTreeMap::new(),
            replaying_to: 0,
            folded: BTreeSet::new(),
            show_archived: false,
            show_activity: false,
            queued: Vec::new(),
            questions: Vec::new(),
            read_back: BTreeMap::new(),
            todo: Vec::new(),
            todo_open: false,
            messages: Vec::new(),
            exchanges: Vec::new(),
            turns: Vec::new(),
            reviews: Vec::new(),
            last_seq: 0,
            meter: Meter::default(),
            streaming: None,
            undrawn: None,
            stream_text: String::new(),
            restyled: (0, false),
            stream_plain: false,
            default_model: String::new(),
            desktop_model: String::new(),
            desktop_progress: (None, String::new()),
            contexts: Vec::new(),
            effort: String::new(),
            offers: Vec::new(),
            choice: (None, None),
            asked: VecDeque::new(),
            routing: None,
            routing_asked: None,
            default_routing: crate::config::DEFAULT_ROUTING.into(),
            system_shown: false,
            picker: None,
            notes: None,
            picking: Picking::Model,
            templates: Vec::new(),
            saved_templates: Vec::new(),
            chooser: None,
            chooser_start: None,
            folders_asked: None,
            away: None,
            no_workspaces: None,
            jailless: None,
            chooser_unconfined: false,
            confirm: None,
            confirm_revision: 0,
            cards: Vec::new(),
            card_shown: None,
            settle: CARD_SETTLE,
            card_trouble: None,
            admission: None,
            removals: Vec::new(),
            removal_trouble: None,
            menu_revision: 1,
            menu_row: None,
            menu_process: None,
            processes: BTreeMap::new(),
            credit: None,
            today: None,
            limits: cost::Limits {
                turn: None,
                conversation: None,
                day: None,
            },
            requests: Vec::new(),
            menu: menu::menu(surface, menu::State::default(), 1)
                .map_err(|e| format!("the menu: {e}"))?,
            keys_chosen: false,
            live: false,
            card_trust: None,
            dialog: None,
            template: None,
            prompt: None,
            prompts: crate::prompts::Prompts::default().entries(),
            prompt_asks: 0,
            key_path: None,
            keyed: true,
            press: None,
            dialog_paste: None,
            clock: 0,
            tip_target: None,
            zone: td_civil::Zone::utc(),
            tip_since: None,
            tip_shown: false,
            pointer_at: None,
            tip_held_at: None,
            dirty: true,
            generation: 0,
        };
        app.layout();
        app.apply_focus();
        Ok(app)
    }

    // --- what the session reads -------------------------------------

    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    pub fn has_requests(&self) -> bool {
        !self.requests.is_empty()
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    pub fn painted(&mut self) {
        self.dirty = false;
    }

    /// Changes so far: one more each time something needs painting.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn touch(&mut self) {
        self.dirty = true;
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn active(&self) -> Option<&Id> {
        self.book.active()
    }

    /// The conversations, as the session's messages have them.
    #[cfg(test)]
    pub fn book(&self) -> &Book {
        &self.book
    }

    pub fn rows(&self) -> &[Row] {
        &self.book.rows
    }

    /// The conversations as the post routes between them.
    #[cfg(test)]
    pub fn directory(&self) -> Vec<Entry> {
        self.book.directory()
    }

    /// The open conversation's todo list.
    pub fn todo(&self) -> &[TodoItem] {
        &self.todo
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    pub fn composed(&self) -> &str {
        self.composer.text()
    }

    pub fn transcript(&self) -> &messages::Controller {
        &self.transcript
    }

    /// The newest note.
    pub fn notice(&self) -> Option<&str> {
        self.log.last()
    }

    /// The notes not yet shown in the Messages window.
    pub fn unread(&self) -> usize {
        self.log.unread()
    }

    /// The Messages window, while it is open.
    pub fn messages_window(&self) -> Option<&crate::notes::Panel> {
        self.notes.as_ref().filter(|panel| panel.messages())
    }

    /// The workspace card, while it is open.
    pub fn workspace_card(&self) -> Option<&crate::notes::Panel> {
        self.notes
            .as_ref()
            .filter(|panel| panel.name() == crate::notes::WORKSPACE_CARD)
    }

    /// Whether the open conversation's workspace is unconfined
    /// (DESIGN.md §8).
    fn unconfined(&self) -> bool {
        self.book
            .active
            .as_ref()
            .and_then(|id| self.book.rows.iter().find(|r| &r.id == id))
            .is_some_and(|row| row.unconfined)
    }

    /// The open conversation's repository workspace, if it has one.
    fn repositories(&self) -> Option<(&Id, &crate::workspace::Repositories)> {
        let id = self.book.active.as_ref()?;
        match &self.book.rows.iter().find(|r| &r.id == id)?.workspace {
            Some(Workspace::Repositories(repositories)) => Some((id, repositories)),
            _ => None,
        }
    }

    /// The status row's line, whole.
    pub(crate) fn status_display(&self) -> impl std::fmt::Display + '_ {
        std::fmt::from_fn(move |f| {
            let mut gap = "";
            self.visit_status(|part| {
                f.write_str(gap)?;
                gap = " | ";
                if !part.label.is_empty() {
                    write!(f, "{} ", part.label)?;
                }
                write!(f, "{}", part.text)
            })
        })
    }

    #[cfg(test)]
    fn status_line(&self) -> String {
        self.status_display().to_string()
    }

    /// The status row's items fitted to at most `cells` cells (DESIGN.md
    /// §4, the Messages window), measured as `segments_cells` measures
    /// the segments drawn, which is the width of the line they say: whole
    /// items, never one cut. A narrow
    /// row lets go of the background count, `no limits`, the credit and
    /// today; leaves the provider off the model's name; lets go of the
    /// cost and the context, then the hints to keys (the workspace card,
    /// unread messages, `Escape stops` or `C-r asks again`); leaves off the
    /// effort, then the mode's `classifier without Jev`; lets go of
    /// `no key: F10`, then the model, whole, then the network, then the
    /// mode; and cuts the state with an ellipsis only when it alone does
    /// not fit.
    fn status_fitted_parts(&self, cells: usize) -> Vec<StatusPart> {
        if cells == 0 {
            return Vec::new();
        }
        let mut parts = self.status_items();
        if parts.is_empty() {
            return parts;
        }
        let width = |parts: &[StatusPart]| segments_cells(parts.iter().map(StatusPart::segment));
        let model = self.model();
        let name = model
            .split_once('/')
            .map_or(model, |(_, name)| name)
            .to_string();
        let name = if name.is_empty() {
            model.to_string()
        } else {
            name
        };
        let effort = self.status_effort(model);
        let mode = self.shown_mode().word().to_string();
        // Each shortening takes its turn once every item it outranks
        // has gone: the rank below which it runs, and what it does.
        let mut shortenings: Vec<(u8, StatusKind, String)> = vec![
            (12, StatusKind::Model, format!("{name} {effort}")),
            (7, StatusKind::Model, name.clone()),
            (7, StatusKind::Mode, mode),
        ];
        shortenings.reverse();
        while width(&parts) > cells {
            let lowest = parts
                .iter()
                .enumerate()
                .filter(|(_, p)| p.rank > 0)
                .max_by_key(|(at, p)| (p.rank, *at))
                .map(|(at, p)| (at, p.rank));
            let top = lowest.map_or(0, |(_, rank)| rank);
            if shortenings.last().is_some_and(|(below, _, _)| top < *below) {
                if let Some((_, kind, to)) = shortenings.pop() {
                    if let Some(part) = parts.iter_mut().find(|p| p.kind == kind) {
                        part.text = to;
                    }
                }
                continue;
            }
            match lowest {
                Some((at, _)) => {
                    parts.remove(at);
                }
                None => break,
            }
        }
        // Only the state is left, too wide: cut it.
        if width(&parts) > cells {
            if let Some(first) = parts.first_mut() {
                let line = first.line();
                let mut cut: String = line.chars().take(cells - 1).collect();
                cut.push('\u{2026}');
                first.label = "";
                first.text = cut;
            }
        }
        parts
    }

    /// The effort the status row names beside model `model`.
    fn status_effort(&self, model: &str) -> &str {
        if self.reasoning(model) {
            self.effort()
        } else {
            "no reasoning"
        }
    }

    /// The status row's items in order, each with the rank at which a
    /// narrow row lets it go, the highest first; 0 is never let go.
    fn status_items(&self) -> Vec<StatusPart> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut parts = Vec::new();
        if self.collect_status(&admission, &mut parts).is_err() {
            parts.clear();
        }
        parts
    }

    fn collect_status(
        &self,
        admission: &dyn td_alloc::Reservations,
        parts: &mut Vec<StatusPart>,
    ) -> std::fmt::Result {
        let prior = parts.len();
        self.visit_status(|item| {
            let StatusPart {
                label,
                text,
                rank,
                kind,
                emphasis,
                end,
                meter,
            } = item;
            let text = td_alloc::format_in(admission, text).map_err(|_| std::fmt::Error)?;
            td_alloc::push_in(
                admission,
                parts,
                StatusPart {
                    label,
                    text,
                    rank,
                    kind,
                    emphasis,
                    end,
                    meter,
                },
            )
            .map_err(|_| std::fmt::Error)
        })
        .inspect_err(|_| parts.truncate(prior))
    }

    /// The live window fits owned parts. The wire writes the same items in order.
    fn visit_status(
        &self,
        mut emit: impl FnMut(StatusPart<std::fmt::Arguments<'_>>) -> std::fmt::Result,
    ) -> std::fmt::Result {
        let row = self
            .book
            .active
            .as_ref()
            .and_then(|id| self.book.rows.iter().find(|r| &r.id == id));
        // A far side not there outweighs what was last heard of it.
        let state = match &self.away {
            Some(away) => away.as_str(),
            None => row.map_or("no conversation", Row::word),
        };
        // Only items of a fixed width: a note, however long, is counted
        // here and read whole in the Messages window.
        // The hint, and whether it is the retry hint, a warning.
        let (retry, retrying) = if self.chooser_coming() {
            ("reading folders: Escape cancels", false)
        } else if self.meter.retry {
            ("C-r asks again", true)
        } else if self.running() {
            ("Escape stops", false)
        } else {
            ("", false)
        };
        let keyless = if self.keyed { "" } else { "no key: F10" };
        let card = if self.repositories().is_some() {
            "workspace: C-S-w"
        } else {
            ""
        };
        let model = self.model();
        let effort = self.status_effort(model);
        let length = self
            .contexts
            .iter()
            .find(|(id, _)| id == model)
            .map(|(_, length)| *length);
        let alert = self.away.is_some() || row.is_some_and(|r| r.state == RowState::Failed);
        for (text, rank, emphasised) in
            [(state, 0, alert), (retry, 7, retrying), (keyless, 4, true)]
        {
            if !text.is_empty() {
                emit(StatusPart {
                    emphasis: match (emphasised, rank) {
                        (false, _) => Emphasis::Plain,
                        (true, 0) => Emphasis::Alert,
                        (true, _) => Emphasis::Warning,
                    },
                    ..StatusPart::plain(format_args!("{text}"), rank)
                })?;
            }
        }
        match self.log.unread() {
            0 => (),
            1 => emit(StatusPart::plain(format_args!("1 new message: C-S-m"), 8))?,
            n => emit(StatusPart::plain(
                format_args!("{n} new messages: C-S-m"),
                8,
            ))?,
        }
        if row.is_some_and(|r| r.desktop) {
            let model = if self.desktop_model.is_empty() {
                &self.default_model
            } else {
                &self.desktop_model
            };
            let label = if self.desktop_progress.0.as_ref() == self.active() {
                self.desktop_progress.1.as_str()
            } else {
                "Desktop · Enter sends or opens an empty prompt"
            };
            emit(StatusPart::plain(format_args!("{label}"), 1))?;
            return emit(StatusPart::plain(format_args!("{model}"), 3));
        }
        if !card.is_empty() {
            emit(StatusPart::plain(format_args!("{card}"), 9))?;
        }
        for (show, text) in [
            (self.unconfined(), UNCONFINED_STATUS),
            (self.all_allowed() == Some(true), ALL_ALLOWED_STATUS),
        ] {
            if show {
                emit(StatusPart {
                    emphasis: Emphasis::Warning,
                    ..StatusPart::plain(format_args!("{text}"), 1)
                })?;
            }
        }
        let classifier = if self.without_jev {
            ", classifier without Jev"
        } else {
            ""
        };
        emit(StatusPart {
            label: "mode",
            kind: StatusKind::Mode,
            ..StatusPart::plain(format_args!("{}{classifier}", self.shown_mode().word()), 1)
        })?;
        let network = if row
            .and_then(|r| r.workspace.as_ref())
            .and_then(|w| self.networks.sandbox_for(w))
            .is_some()
        {
            "sandbox profile"
        } else {
            "host"
        };
        let host = if self.networks.host_commands {
            "; host execution enabled"
        } else {
            ""
        };
        emit(StatusPart {
            label: "network",
            ..StatusPart::plain(
                format_args!("{network}; web {}{host}", self.shown_network().name()),
                2,
            )
        })?;
        emit(StatusPart {
            kind: StatusKind::Model,
            ..StatusPart::plain(format_args!("{model} {effort}"), 3)
        })?;
        fn end<'a>(
            label: &'static str,
            text: std::fmt::Arguments<'a>,
            rank: u8,
        ) -> StatusPart<std::fmt::Arguments<'a>> {
            StatusPart {
                label,
                end: true,
                ..StatusPart::plain(text, rank)
            }
        }
        let context = std::fmt::from_fn(|f| match (self.meter.context, length) {
            (Some(used), Some(length)) => write!(f, "{}/{}", tokens(used), tokens(length)),
            (Some(used), None) => write!(f, "{}", tokens(used)),
            (None, Some(length)) => write!(f, "0/{}", tokens(length)),
            (None, None) => f.write_str("-"),
        });
        emit(StatusPart {
            meter: self.meter.context.zip(length),
            ..end("ctx", format_args!("{context}"), 10)
        })?;
        fn of(spent: u64, limit: Option<u64>) -> impl std::fmt::Display {
            std::fmt::from_fn(move |f| {
                write!(f, "{}", cost::display(spent))?;
                if let Some(limit) = limit {
                    write!(f, "/{}", cost::display(limit))?;
                }
                Ok(())
            })
        }
        emit(end(
            "cost",
            format_args!("{}", of(self.meter.spent, self.limits.conversation)),
            11,
        ))?;
        if let Some(t) = self.today {
            emit(end("today", format_args!("{}", of(t, self.limits.day)), 12))?;
        }
        if let Some(credit) = self.credit.as_deref() {
            emit(end("", format_args!("{credit}"), 13))?;
        }
        emit(end("", format_args!("no limits"), 14))?;
        emit(end(
            "",
            format_args!(
                "{} background",
                self.processes.values().map(Vec::len).sum::<usize>()
            ),
            15,
        ))
    }

    /// Whether the classifier may allow without Jev.
    pub fn set_without_jev(&mut self, without: bool) {
        self.without_jev = without;
        self.touch();
    }

    /// The network policies `client` gives workspaces.
    pub fn set_networks(&mut self, client: &crate::config::Client) {
        self.networks = crate::config::Client {
            network: client.network,
            template_shared: client
                .template_shared
                .iter()
                .map(|template| crate::config::TemplateShared {
                    system: template.system,
                    name: template.name.clone(),
                    shared: None,
                    network: template.network,
                    mcp: Vec::new(),
                    runtime: None,
                    sandbox: template.sandbox.clone(),
                })
                .collect(),
            ..crate::config::Client::default()
        };
        self.touch();
    }

    /// The network policy the status row says: the open conversation's
    /// workspace's, as `Client::network_for` gives it, `off` for one with
    /// no workspace, which has no jail, and the configuration's with none
    /// open.
    fn shown_network(&self) -> Network {
        let open = self
            .book
            .active
            .as_ref()
            .and_then(|id| self.book.rows.iter().find(|r| &r.id == id));
        match open {
            None => self.networks.network,
            Some(row) => row.workspace.as_ref().map_or(Network::Off, |workspace| {
                self.networks.network_for(workspace)
            }),
        }
    }

    /// Each workspace's mode as the human's rules set it, or none while
    /// they cannot be read.
    pub fn set_modes(&mut self, modes: Option<Vec<(String, Mode)>>) {
        self.modes = modes;
        self.touch();
    }

    /// The conversations the human's rules allow all calls in.
    pub fn set_all_allowed(&mut self, all_allowed: Vec<String>) {
        self.all_allowed = all_allowed;
        self.touch();
    }

    /// Whether all calls are allowed in the open conversation.
    fn all_allowed(&self) -> Option<bool> {
        let active = self.book.active.as_ref()?;
        Some(self.all_allowed.iter().any(|id| id == active.as_str()))
    }

    /// The mode the status row says: the open conversation's workspace's,
    /// `ask` for one with no workspace, the configuration's with none
    /// open.
    fn shown_mode(&self) -> Mode {
        let open = self
            .book
            .active
            .as_ref()
            .and_then(|id| self.book.rows.iter().find(|r| &r.id == id));
        match open {
            Some(row) if row.workspace.is_none() => Mode::Ask,
            _ => self.workspace_mode().unwrap_or(self.mode),
        }
    }

    /// The open conversation's workspace's mode: the human's rules', else
    /// the configuration's, `ask` while the rules cannot be read; none
    /// with no workspace open.
    fn workspace_mode(&self) -> Option<Mode> {
        let id = self.book.active.as_ref()?;
        let row = self.book.rows.iter().find(|r| &r.id == id)?;
        let workspace = row.workspace.as_ref()?;
        Some(match &self.modes {
            None => Mode::Ask,
            Some(modes) => modes
                .iter()
                .rev()
                .find(|(of, _)| workspace.matches_key(id, of))
                .map_or(self.mode, |(_, mode)| *mode),
        })
    }

    /// The open conversation's model: the human's choice, else the
    /// default.
    pub fn model(&self) -> &str {
        if let Some(model) = &self.choice.0 {
            return model;
        }
        &self.default_model
    }

    /// The open conversation's reasoning effort: the human's choice, else
    /// the configuration's.
    pub fn effort(&self) -> &str {
        self.choice.1.as_deref().unwrap_or(&self.effort)
    }

    /// Whether `model` takes a reasoning effort, as far as the models list
    /// says; one it does not name may.
    fn reasoning(&self, model: &str) -> bool {
        self.offers
            .iter()
            .find(|o| o.id == model)
            .is_none_or(|o| o.reasoning)
    }

    /// The open conversation's routing: the latest asked for, else its
    /// log's, else the configuration's.
    pub fn routing(&self) -> &str {
        self.routing_asked
            .as_ref()
            .unwrap_or(&self.routing)
            .as_deref()
            .unwrap_or(&self.default_routing)
    }

    /// The routing a conversation with none of its own takes.
    pub fn set_default_routing(&mut self, routing: &str) {
        self.default_routing = routing.to_string();
        self.touch();
    }

    /// The models list as the picker offers it, and the configuration's
    /// reasoning effort.
    pub fn set_offers(&mut self, offers: Vec<Offer>, effort: &str) {
        self.offers = offers;
        self.effort = effort.to_string();
        self.touch();
    }

    /// The picker, the model's or the template's, while it is open.
    pub fn picker(&self) -> Option<&Picker> {
        self.picker.as_ref()
    }

    /// The directory chooser, while it is open.
    pub fn chooser(&self) -> Option<&Chooser> {
        self.chooser.as_ref()
    }

    /// The folder the directory chooser opens on.
    pub fn set_chooser_start(&mut self, folder: PathBuf) {
        self.chooser_start = Some(folder);
    }

    /// The sub-agents conversations' logs were read to have: each one the
    /// window has not heard of is listed; whether it runs is only ever
    /// heard, from the conversation's process, whose log the window hears
    /// from its start. A deleted conversation's are let go.
    pub fn set_sub_agents(&mut self, read: Vec<(Id, Vec<TaskStart>)>) {
        let mut added = false;
        for (id, starts) in read {
            if !self.book.rows.iter().any(|row| row.id == id) || starts.is_empty() {
                continue;
            }
            let known = &mut self.sub_agents.entry(id).or_default().starts;
            for start in starts {
                if let std::collections::btree_map::Entry::Vacant(entry) = known.entry(start.seq) {
                    entry.insert(start);
                    added = true;
                }
            }
        }
        if added {
            self.refresh_list();
        }
    }

    /// A conversation just started: its composer takes the focus, for its
    /// first message (DESIGN.md §4).
    pub fn focus_composer(&mut self) {
        self.composing = true;
        self.set_focus(Focus::Composer);
    }

    /// Why no workspace can be made, or none when they can.
    pub fn set_no_workspaces(&mut self, why: Option<String>) {
        self.no_workspaces = why;
        self.refresh_list();
    }

    /// Why there is no jail when only unconfined Empty and Directory…
    /// workspaces can be made (DESIGN.md §8), or none when the jail runs.
    pub fn set_jailless(&mut self, why: Option<String>) {
        self.jailless = why;
        self.refresh_list();
    }

    /// The configured templates, each a name and whether it names
    /// repositories.
    pub fn set_templates(&mut self, templates: Vec<(String, bool)>) {
        self.templates = templates;
        self.refresh_list();
    }

    /// The templates made in the window, by name, which Edit template…
    /// lists.
    pub fn set_saved_templates(&mut self, templates: Vec<crate::config::Template>) {
        self.saved_templates = templates;
    }

    /// The most recently active conversation's id, archived ones aside,
    /// when the list holds any.
    #[cfg(test)]
    pub fn most_recent(&self) -> Option<Id> {
        self.book.most_recent()
    }

    /// Conversation `id` is being deleted or archived, `doing` saying
    /// which in the list, its workspace asked what removing it would
    /// lose, or no longer: while it is, it does not open, takes no
    /// message, and is closed when it was open.
    pub fn set_closing(&mut self, id: &Id, doing: Option<&'static str>) {
        let was_open = self.book.active() == Some(id);
        self.book.set_closing(id, doing);
        if doing.is_some() {
            // Its process is ended with them, saying nothing more.
            self.processes.remove(id);
            if was_open {
                self.clear_transcript();
            }
        } else {
            self.removals.retain(|(of, _, _, _)| of != id);
        }
        self.refresh_list();
        self.touch();
    }

    /// Whether conversation `id` is being deleted or archived, its
    /// workspace asked.
    pub fn closing(&self, id: &Id) -> bool {
        self.book.closing(id)
    }

    /// The list's word for a conversation being deleted or archived.
    fn closing_word(&self, id: &Id) -> Option<&'static str> {
        self.book.closing_word(id)
    }

    /// Asks whether conversation `id`, titled `title`, is deleted, or
    /// archived when `archive`, though its workspace reports `lost`: a
    /// card, asked when nothing else is modal and until answered
    /// (`Request::Remove`).
    pub fn ask_removal(&mut self, id: Id, title: String, lost: Vec<String>, archive: bool) {
        self.removals.retain(|(of, _, _, _)| of != &id);
        self.removals.push((id, title, lost, archive));
        self.refresh_list();
        self.offer();
    }

    /// The conversation the open menu is the row menu of.
    pub fn menu_row(&self) -> Option<&Id> {
        self.menu_row.as_ref().filter(|_| self.menu.is_open())
    }

    /// Whether the list shows archived conversations.
    pub fn shows_archived(&self) -> bool {
        self.show_archived
    }

    pub fn shows_activity(&self) -> bool {
        self.show_activity
    }

    /// The open conversation's messages sent and not yet taken: shown
    /// above the todo list until its process takes each (DESIGN.md §4).
    pub fn set_queued(&mut self, queued: Vec<String>) {
        if queued != self.queued {
            self.queued = queued;
            self.place();
        }
    }

    /// A conversation's model asks the person `asked`: shown above the
    /// composer when it is the open conversation's, its row saying it asks.
    pub fn question(&mut self, asked: Asked) {
        self.questions
            .retain(|q| (&q.conversation, q.call) != (&asked.conversation, asked.call));
        self.questions.push(asked);
        self.refresh_list();
        self.place();
    }

    /// The open conversation's question's lines as drawn: the question,
    /// its options numbered, and how to answer.
    pub fn question_lines(&self) -> Vec<String> {
        let Some(asked) = self
            .book
            .active
            .as_ref()
            .and_then(|id| self.questions.iter().find(|q| &q.conversation == id))
        else {
            return Vec::new();
        };
        // Wrapped to the strip, at most `QUESTION_ROWS` rows of it.
        let columns = self
            .split
            .layout()
            .map_or(80, |layout| {
                layout.second.width as usize / (CELL_WIDTH * self.surface.scale.value()).max(1)
            })
            .saturating_sub(4)
            .max(20);
        let mut lines = wrap_words("question:", &asked.question, columns, QUESTION_ROWS);
        for (at, option) in asked.options.iter().take(tools::MAX_OPTIONS).enumerate() {
            lines.extend(wrap_words(&format!("  {}.", at + 1), option, columns, 2));
        }
        lines.push(if asked.options.is_empty() {
            "  write your answer and send it; Escape stops the turn".into()
        } else {
            "  send an option's number, or write your own answer; Escape stops the turn".into()
        });
        lines
    }

    /// The queued messages' lines as drawn, at most `QUEUED_ROWS`, the
    /// last saying how many more there are.
    pub fn queued_lines(&self) -> Vec<String> {
        let lead = if self.running() { "queued" } else { "sending" };
        let mut lines: Vec<String> = self
            .queued
            .iter()
            .take(QUEUED_ROWS)
            .map(|text| {
                let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                let first: String = tools::visible(first.trim()).chars().take(200).collect();
                format!("{lead}: {first}")
            })
            .collect();
        if self.queued.len() > QUEUED_ROWS {
            if let Some(last) = lines.last_mut() {
                *last = format!(
                    "\u{2026} {} more {lead}",
                    self.queued.len() - QUEUED_ROWS + 1
                );
            }
        }
        lines
    }

    /// Shows each tool call and result in the transcript, or folds each
    /// step's calls into its summary line again, as Conversation → Show
    /// tool activity does: the open conversation is drawn again.
    pub fn toggle_activity(&mut self) {
        self.show_activity = !self.show_activity;
        if self.book.active.is_some() {
            self.requests.push(Request::Redraw);
        }
        self.touch();
    }

    /// Shows archived conversations in the list, or hides them again, as
    /// Conversation → Show archived does.
    pub fn toggle_archived(&mut self) {
        self.show_archived = !self.show_archived;
        self.refresh_list();
    }

    /// Conversation `id` is archived, or back: the list hides an archived
    /// one unless archived ones show, and it is closed when it was open.
    pub fn set_archived(&mut self, id: &Id, archived: bool) {
        let was_open = self.book.active() == Some(id);
        self.book.set_archived(id, archived);
        if archived {
            // Its process is ended with them, saying nothing more.
            self.processes.remove(id);
            if was_open {
                self.clear_transcript();
            }
        }
        self.refresh_list();
    }

    /// Select this desktop model on the next opening.
    pub fn set_desktop_model(&mut self, model: String) {
        self.desktop_model = model;
    }

    pub(crate) fn desktop_progress(&mut self, id: Option<Id>, message: String) {
        self.desktop_progress = (id, message);
        self.touch();
    }

    /// The default model is now `model`.
    pub fn set_default_model(&mut self, model: &str) {
        self.default_model = model.to_string();
        self.touch();
    }

    /// The default model: the one a conversation with no model of its
    /// own uses.
    pub fn default_model(&self) -> &str {
        &self.default_model
    }

    /// What the open picker chooses: `default`, `conversation`,
    /// `template`, `edit-template`, or `none` when it is closed.
    pub fn picking(&self) -> &'static str {
        match (&self.picker, self.picking) {
            (None, _) => "none",
            (Some(_), Picking::Default) => "default",
            (Some(_), Picking::Desktop) => "desktop",
            (Some(_), Picking::Model) => "conversation",
            (Some(_), Picking::Template) => "template",
            (Some(_), Picking::Edit) => "edit-template",
            (Some(_), Picking::Prompt) => "prompt",
        }
    }

    /// The question before a deletion, while it is open.
    pub fn confirm(&self) -> Option<&Confirm> {
        self.confirm.as_ref()
    }

    /// Conversation `id` is deleted: its row goes, and the transcript with
    /// it when it was the one open.
    pub fn remove_row(&mut self, id: &Id) {
        let was_open = self.book.active() == Some(id);
        self.book.remove_row(id);
        self.processes.remove(id);
        self.sub_agents.remove(id);
        if was_open {
            self.clear_transcript();
        }
        self.refresh_list();
        self.touch();
    }

    /// The models the status row names, and their context lengths.
    pub fn set_models(&mut self, default: &str, contexts: Vec<(String, u64)>) {
        self.default_model = default.to_string();
        self.contexts = contexts;
        self.touch();
    }

    /// The key's credit as the status row says it.
    pub fn set_credit(&mut self, credit: Option<String>) {
        self.credit = credit;
        self.touch();
    }

    /// The spending limits the cost and today's total are shown against.
    pub fn set_limits(&mut self, limits: cost::Limits) {
        self.limits = limits;
        self.touch();
    }

    /// Where the key file is, which the key dialog names; `None` when
    /// there is nowhere to store one.
    pub fn set_key_path(&mut self, path: Option<String>) {
        self.key_path = path;
    }

    /// Whether there is a key; without one the status row says how to
    /// store one.
    pub fn set_keyed(&mut self, keyed: bool) {
        self.keyed = keyed;
        self.touch();
    }

    /// The key dialog, while it is open.
    pub fn dialog(&self) -> Option<&KeyDialog> {
        self.dialog.as_ref()
    }

    /// The template dialog, while it is open.
    pub fn template_dialog(&self) -> Option<&TemplateDialog> {
        self.template.as_ref()
    }

    /// Whether the menu is open.
    pub fn menu_open(&self) -> bool {
        self.menu.is_open()
    }

    /// What today has spent across conversations.
    pub fn set_today(&mut self, today: u64) {
        if self.today != Some(today) {
            self.today = Some(today);
            self.touch();
        }
    }

    // --- what the session tells it ----------------------------------

    /// Keeps `message` for the Messages window, which shows it at once
    /// when open; the status row counts it until then.
    pub fn note(&mut self, message: impl Into<String>) {
        let at = crate::store::now();
        let text = self.log.push(at, message.into()).to_string();
        if let Some(panel) = self.notes.as_mut().filter(|panel| panel.messages()) {
            self.log.read();
            panel.push(at, &text, &self.log);
        }
        self.touch();
    }

    /// The conversations the store holds, replacing the list's.
    pub fn set_rows(&mut self, rows: Vec<Row>) {
        self.book.set_rows(rows);
        self.refresh_list();
    }

    /// A conversation the session started, its process starting.
    pub fn add_row(&mut self, row: Row) {
        self.book.add_row(row);
        self.refresh_list();
    }

    /// Shows conversation `id`, its transcript empty until its process
    /// replays its log, and every other conversation closed.
    pub fn set_active(&mut self, id: Id) {
        // A modal opened over one conversation is not left over another.
        if self.picker.take().is_some() | self.confirm.take().is_some() {
            self.apply_focus();
        }
        // The conversation left goes on in the background while its turn
        // runs (its process is kept); the others keep what they showed.
        self.book.set_active(id.clone());
        self.show_opened(&id);
    }

    /// Conversation `id` has just become the one shown.
    fn show_opened(&mut self, id: &Id) {
        // The conversation opened shows in the list, its group unfolded.
        if let Some(row) = self.book.rows.iter().find(|r| &r.id == id) {
            let group = Group::of(row.workspace.as_ref(), &self.templates);
            self.folded.remove(&fold_key(&Item::Group(group)));
        }
        self.focus_task = None;
        self.transcript_task = None;
        self.clear_transcript();
        self.refresh_list();
        // The selection follows the conversation opened.
        self.list.select(self.shown_active(), true);
        // Its question, or none, changes the strip.
        self.place();
        self.offer();
    }

    /// The cards still asked.
    pub fn cards(&self) -> &[Card] {
        &self.cards
    }

    /// Conversation `card.conversation` asks the human `card`: shown at
    /// once if it is the open conversation's and nothing else is modal,
    /// else when it is.
    pub fn ask(&mut self, card: Card) {
        // One shown for the same call is closed, so what the human
        // answers is the card they see.
        let shown = self.confirm.as_ref().is_some_and(|confirm| {
            confirm.purpose().card() == Some((&card.conversation, card.call))
        });
        if shown {
            self.close_confirm();
        }
        self.cards
            .retain(|c| (&c.conversation, c.call) != (&card.conversation, card.call));
        self.cards.push(card);
        self.refresh_list();
        self.offer();
    }

    /// Conversation `conversation` withdrew its card for `call`, or every
    /// card it asked when `call` is none, as its process ended: its card
    /// is closed if shown.
    pub fn withdraw(&mut self, conversation: &Id, call: Option<u64>) {
        let asked = |q: &Asked| &q.conversation == conversation && call.is_none_or(|n| n == q.call);
        if self.questions.iter().any(asked) {
            self.questions.retain(|q| !asked(q));
            self.refresh_list();
            self.place();
        }
        let gone = |c: &Card| &c.conversation == conversation && call.is_none_or(|n| n == c.call);
        if !self.cards.iter().any(gone) {
            return;
        }
        self.cards.retain(|c| !gone(c));
        let shown = self.confirm.as_ref().is_some_and(|confirm| {
            confirm
                .purpose()
                .card()
                .is_some_and(|(of, n)| of == conversation && call.is_none_or(|call| call == n))
        });
        if shown {
            self.close_confirm();
        }
        self.refresh_list();
        self.offer();
    }

    /// Shows the open conversation's first card when nothing else is
    /// modal and the window has the keyboard. A card that cannot be drawn,
    /// in a window too small, say, waits, and that is said once; the
    /// human can still interrupt the turn, which withdraws it.
    fn offer(&mut self) {
        // A press the card made way for finishes first.
        if self.modal()
            || self.chooser_coming()
            || !self.focused
            || self.menu.is_open()
            || self.made_way
        {
            return;
        }
        if let Some((template, remotes)) = self.admission.take() {
            return self.ask_admission(template, remotes);
        }
        if let Some((id, title, lost, archive)) = self.removals.first().cloned() {
            self.cancel_pointer();
            self.press = None;
            self.confirm_revision = self.confirm_revision.wrapping_add(1);
            match Confirm::remove(
                self.surface,
                body(self.surface),
                id.clone(),
                &title,
                &lost,
                archive,
                self.confirm_revision,
            ) {
                Ok(confirm) => {
                    self.confirm = Some(confirm);
                    self.card_shown = Some(Instant::now());
                    self.removal_trouble = None;
                    self.apply_focus();
                    self.touch();
                }
                Err(e) => {
                    if self.removal_trouble.as_ref() != Some(&id) {
                        self.removal_trouble = Some(id);
                        self.note(format!(
                            "the loss card for {title:?} cannot be shown ({e}): make the window larger to answer it; until then it is neither archived, deleted nor opened"
                        ));
                    }
                }
            }
            return;
        }
        let Some(card) = self
            .book
            .active
            .as_ref()
            .and_then(|id| self.cards.iter().find(|c| &c.conversation == id))
            .cloned()
        else {
            return;
        };
        self.cancel_pointer();
        self.press = None;
        self.confirm_revision = self.confirm_revision.wrapping_add(1);
        let opened = if card.resume {
            Confirm::resume(
                self.surface,
                body(self.surface),
                card.conversation.clone(),
                card.call,
                &card.title,
                &card.details,
                self.confirm_revision,
            )
        } else {
            Confirm::approve(
                self.surface,
                body(self.surface),
                card.conversation.clone(),
                card.call,
                &card.title,
                &card.details,
                card.always.as_ref(),
                self.confirm_revision,
            )
        };
        match opened {
            Ok(confirm) => {
                self.confirm = Some(confirm);
                self.card_shown = Some(Instant::now());
                self.card_trouble = None;
                self.apply_focus();
                self.touch();
            }
            Err(e) => {
                let trouble = Some((card.conversation, card.call));
                if self.card_trouble != trouble {
                    self.card_trouble = trouble;
                    self.note(format!(
                        "a card cannot be shown ({e}); make the window larger to decide it, or interrupt the turn"
                    ));
                }
            }
        }
    }

    /// The human's decision on a card, sent and the card forgotten: `act`
    /// its action, or none for Cancel.
    fn decide(&mut self, conversation: Id, call: u64, act: Option<confirm::Act>) {
        let always = self
            .cards
            .iter()
            .find(|c| (&c.conversation, c.call) == (&conversation, call))
            .and_then(|c| c.always.clone());
        let answer = match (act, always) {
            (None, _) => Answer::Once(false),
            (Some(confirm::Act::Confirm), _) => Answer::Once(true),
            // The person's own, as a workspace's mode is: from the control seam,
            // this one call and no standing word.
            (Some(confirm::Act::AllowAll), _) if self.live => Answer::AllowAll,
            (Some(confirm::Act::AllowAll), _) => Answer::Once(true),
            (Some(act), Some(crate::rules::Offer::Rules(always))) => Answer::Always {
                allow: act == confirm::Act::AlwaysAllowHere && always.allow,
                everywhere: act == confirm::Act::AlwaysDenyEverywhere,
                bodies: always.bodies,
            },
            (Some(act), Some(crate::rules::Offer::Crossing { op, to })) => Answer::Crossing {
                allow: act == confirm::Act::AlwaysAllowHere,
                op,
                to,
            },
            // An "always" action on a card that offered none.
            (Some(act), None) => Answer::Once(act == confirm::Act::AlwaysAllowHere),
        };
        self.cards
            .retain(|c| (&c.conversation, c.call) != (&conversation, call));
        self.requests.push(Request::Decide {
            conversation,
            call,
            answer,
        });
        self.refresh_list();
    }

    /// The human's answer to a cold-resume card, sent and the card
    /// forgotten.
    fn resume(&mut self, conversation: Id, turn: u64, choice: crate::protocol::Resumed) {
        self.cards
            .retain(|c| (&c.conversation, c.call) != (&conversation, turn));
        self.requests.push(Request::Resume {
            conversation,
            turn,
            choice,
        });
        self.refresh_list();
    }

    fn clear_transcript(&mut self) {
        self.transcript.remove_first(self.transcript.len());
        self.messages.clear();
        self.exchanges.clear();
        self.turns.clear();
        self.reviews.clear();
        self.task_requests.clear();
        self.task_replies.clear();
        self.task_calls.clear();
        self.last_seq = 0;
        self.replaying_to = 0;
        self.meter = Meter::default();
        self.choice = (None, None);
        self.asked.clear();
        self.routing = None;
        self.routing_asked = None;
        self.system_shown = false;
        self.streaming = None;
        self.stream_text = String::new();
        self.restyled = (0, false);
        self.stream_plain = false;
        self.undrawn = None;
        if !self.todo.is_empty() {
            self.todo.clear();
            self.place();
        }
        self.touch();
    }

    /// A running conversation opened again: its log as read from the
    /// store, its process's later events to follow.
    pub fn replay(&mut self, prefix: Result<&str, &str>, events: Vec<Event>) {
        self.clear_transcript();
        self.book.replay(&events);
        self.replaying_to = events.last().map_or(0, |event| event.seq);
        // Counted again from the log.
        if let Some(id) = self.book.active.clone() {
            self.processes.remove(&id);
        }
        self.system(prefix, false);
        for event in events {
            self.event(event);
        }
        self.refresh_list();
        self.show_task();
    }

    /// What a conversation that is not open said: only its state and
    /// activity show, in its row; `now` is in milliseconds.
    pub fn background(&mut self, id: &Id, update: &Update, now: u64) {
        match update {
            Update::Up(Up::Event(event)) => {
                self.heard_process(id, event.seq, &event.kind);
            }
            // Its log, replayed next, counts them again; a failed process
            // took them with it.
            Update::Up(Up::Hello { last, .. }) => {
                self.processes.remove(id);
                self.read_back.insert(id.clone(), *last);
            }
            Update::Failed { .. } => {
                self.processes.remove(id);
            }
            _ => {}
        }
        self.book.background(id, update, now);
        let Some(row) = self.book.rows.iter().find(|r| &r.id == id) else {
            return;
        };
        // What td-agent tells the human there, such as a wake budget spent,
        // is said here too.
        let notice = match update {
            Update::Up(Up::Event(Event {
                seq,
                kind: Kind::Notice { text } | Kind::Notification { text, .. },
                ..
            })) if self.read_back.get(id).is_none_or(|last| seq > last) => {
                Some(format!("{}: {text}", row.title))
            }
            _ => None,
        };
        self.refresh_list();
        if let Some(notice) = notice {
            self.note(notice);
        }
    }

    /// What the open conversation's process said, or what became of it;
    /// `now` is in milliseconds.
    pub fn update(&mut self, update: Update, now: u64) {
        self.book.update(&update, now);
        match update {
            Update::Up(Up::Hello {
                torn,
                interrupted,
                prefix,
                last,
                ..
            }) => {
                // What follows may be heard once another is open.
                if let Some(id) = self.book.active.clone() {
                    self.read_back.insert(id, last);
                }
                self.clear_transcript();
                self.replaying_to = last;
                // Its log, replayed next, counts its processes again.
                if let Some(id) = self.book.active.clone() {
                    self.processes.remove(&id);
                }
                self.system(prefix.as_deref().ok_or(LONG_PREFIX), false);
                if let Some(bytes) = torn {
                    self.note(format!("dropped a torn final log line of {bytes} bytes"));
                }
                if !interrupted.is_empty() {
                    self.note(format!(
                        "a restart interrupted {} turn(s), request(s) or tool call(s); none is repeated",
                        interrupted.len()
                    ));
                }
                self.refresh_list();
            }
            Update::Up(Up::Event(event)) => {
                self.event(event);
                if self.list_stale && self.last_seq >= self.replaying_to {
                    self.refresh_list();
                }
                self.show_task();
            }
            // The window hands cards to `ask` and `withdraw`, questions to
            // `question`. The window says what the breaker did.
            Update::Up(
                Up::Ask { .. }
                | Up::Resume { .. }
                | Up::Withdraw { .. }
                | Up::Question { .. }
                | Up::Schedule { .. }
                | Up::Brake { .. },
            ) => {}
            Update::Up(Up::Delivered { .. } | Up::Title { .. }) => self.refresh_list(),
            Update::Refused {
                text: Some(text),
                reason,
                ..
            } => self.restore(&text, format!("refused: {reason}")),
            Update::Refused {
                text: None, reason, ..
            }
            | Update::Up(Up::Refused { reason, .. }) => self.note(format!("refused: {reason}")),
            // The window's ledger and post answer these; nothing shows.
            Update::Up(
                Up::Reserve { .. }
                | Up::Spent { .. }
                | Up::Send { .. }
                | Up::Query { .. }
                | Up::Fetch { .. }
                | Up::Refetch { .. }
                | Up::Stage { .. }
                | Up::Push { .. }
                | Up::Heads { .. }
                | Up::Prepared { .. }
                | Up::Waking,
            )
            | Update::Undeliverable { .. } => {}
            Update::Up(Up::Delta {
                request,
                reasoning,
                content,
            }) => self.delta(request, &reasoning, &content),
            Update::Restarting { reason } => {
                self.stream_died();
                self.note(format!(
                    "the conversation's process failed ({reason}); restarting it from its log"
                ));
                self.refresh_list();
            }
            Update::Failed { reason } => {
                self.stream_died();
                // Its background processes went with its process.
                if let Some(id) = self.book.active.clone() {
                    self.processes.remove(&id);
                }
                self.note(format!(
                    "the conversation's process failed ({reason}); open it again to retry"
                ));
                self.refresh_list();
            }
        }
    }

    /// One log event into the transcript.
    fn event(&mut self, event: Event) {
        if event.seq <= self.last_seq {
            return;
        }
        self.last_seq = event.seq;
        if let Some(id) = self.book.active.clone() {
            if self.heard_process(&id, event.seq, &event.kind) {
                self.relist();
            }
        }
        let owner = match &event.kind {
            Kind::Task { .. } => Some(event.seq),
            Kind::Request {
                purpose: Purpose::Task,
                prefix,
                ..
            } => {
                self.task_requests.insert(event.seq, *prefix);
                Some(*prefix)
            }
            Kind::Assistant { request, .. } => {
                let task = self.task_requests.get(request).copied();
                if let Some(task) = task {
                    self.task_replies.insert(event.seq, task);
                }
                task
            }
            Kind::ToolCall { reply, .. } => {
                let task = self.task_replies.get(reply).copied();
                if let Some(task) = task {
                    self.task_calls.insert(event.seq, task);
                }
                task
            }
            Kind::ToolResult { reply, .. } => self.task_replies.get(reply).copied(),
            Kind::Approval { call, .. } => self.task_calls.get(call).copied(),
            Kind::TaskNote { task, .. } => Some(*task),
            _ => None,
        };
        // Accounting and conversation state follow the whole log even
        // when only one task's transcript is open.
        let bookkeeping = matches!(
            event.kind,
            Kind::Request { .. }
                | Kind::Usage { .. }
                | Kind::Started { .. }
                | Kind::Finished { .. }
                | Kind::Interrupted { .. }
                | Kind::Todo { .. }
                | Kind::Choice { .. }
                | Kind::Routing { .. }
                | Kind::Pause { .. }
        );
        if owner != self.transcript_task && !bookkeeping {
            return self.touch();
        }
        // From the end: a turn's records follow its message closely, so a
        // replay finds each at once rather than scanning the whole log.
        let message_of = |messages: &[(u64, usize)], turns: &[(u64, u64)], started: u64| {
            let user = turns.iter().rev().find(|(s, _)| *s == started)?.1;
            messages
                .iter()
                .rev()
                .find(|(seq, _)| *seq == user)
                .map(|m| m.1)
        };
        match event.kind {
            Kind::User { text, pictures, .. } => {
                let pushed = Message::new(YOU)
                    .map(|m| m.side(Side::Right))
                    .and_then(|m| self.stamped(m, event.time))
                    .and_then(|m| typed_body(m, &text))
                    .and_then(|m| self.show_pictures(m, &pictures))
                    .map_err(|e| e.to_string())
                    .and_then(|m| self.push_message(m));
                match pushed {
                    Ok(index) => self.messages.push((event.seq, index)),
                    Err(e) => self.note(format!("the transcript refused a message: {e}")),
                }
            }
            Kind::Started { effect, of } => {
                // A compaction or a review is of no message the transcript
                // shows: 0, which no event is.
                let of = match effect {
                    crate::store::Effect::Turn => of,
                    crate::store::Effect::Compact | crate::store::Effect::Review => 0,
                };
                self.turns.push((event.seq, of));
                if effect == crate::store::Effect::Review {
                    self.reviews.push(event.seq);
                }
                // A compaction leaves a failed turn's retry as it was.
                if of != 0 {
                    self.meter.retry = false;
                }
                self.relist();
                if let Some(index) = message_of(&self.messages, &self.turns, event.seq) {
                    let _ = self
                        .transcript
                        .set_status(index, Some(("running", Tone::Neutral)));
                }
            }
            Kind::Finished {
                started,
                outcome,
                retry,
            } => {
                if !self.turns.iter().any(|(turn, _)| *turn == started) {
                    // A request's finish: its turn's says how it went. A
                    // reply it was streaming that never reached the log
                    // stays as drawn, marked.
                    if let Some(streaming) = self.streaming.take_if(|s| s.request == started) {
                        let _ = self
                            .transcript
                            .set_status(streaming.index, Some(("not logged", Tone::Bad)));
                    }
                    // A turn this view forgot, clearing itself, still ends.
                    if self.book.is_turn(started) {
                        self.relist();
                    }
                    return self.touch();
                }
                let compaction = self
                    .turns
                    .iter()
                    .any(|(turn, of)| *turn == started && *of == 0);
                if !compaction {
                    self.meter.retry = retry;
                }
                self.relist();
                let replied = outcome.starts_with("replied");
                // "no model" is how an older td-agent's turns ended.
                // A reply speaks for itself: only a turn that did not
                // reply is marked on the person's message.
                let status = if replied {
                    None
                } else if outcome == "no model" {
                    Some(("no model", Tone::Neutral))
                } else if outcome.starts_with(crate::conversation::LIMIT) {
                    // A limit the human set, reached: not a failure.
                    Some(("stopped at a limit", Tone::Neutral))
                } else {
                    Some(("not answered", Tone::Bad))
                };
                if let Some(index) = message_of(&self.messages, &self.turns, started) {
                    let _ = self.transcript.set_status(index, status);
                }
                // The summary says a compaction that stood; one that did
                // not says why here.
                let said = outcome == "replied"
                    || outcome == "no model"
                    || (compaction && outcome == "compacted")
                    || (self.reviews.contains(&started) && outcome.starts_with("reviewed "));
                if !said && self.transcript_task.is_none() {
                    let text = if retry {
                        format!("{outcome}\nC-r asks again.")
                    } else {
                        outcome
                    };
                    let effect = if self.reviews.contains(&started) {
                        "review"
                    } else if compaction {
                        "compaction"
                    } else {
                        "turn"
                    };
                    let pushed = divider(effect)
                        .and_then(|m| m.text(&text))
                        .map_err(|e| e.to_string())
                        .and_then(|m| self.push_message(m));
                    if let Err(e) = pushed {
                        self.note(format!("the transcript refused a notice: {e}"));
                    }
                }
            }
            Kind::Interrupted { started } => {
                let charged = self.meter.charged.contains(&started);
                if let Some((_, reserved)) = self.meter.request(started).filter(|_| !charged) {
                    self.meter.spent = self.meter.spent.saturating_add(reserved);
                }
                if self.book.is_turn(started) {
                    self.relist();
                }
                if let Some(index) = message_of(&self.messages, &self.turns, started) {
                    let _ = self
                        .transcript
                        .set_status(index, Some(("interrupted", Tone::Bad)));
                }
                // A compaction cut short is said, as no message shows it.
                if self
                    .turns
                    .iter()
                    .any(|(turn, of)| *turn == started && *of == 0)
                    && self.transcript_task.is_none()
                {
                    let pushed = divider("compaction")
                        .and_then(|m| {
                            m.text("the compaction was cut short by a restart; nothing it asked for stands")
                        })
                        .map_err(|e| e.to_string())
                        .and_then(|m| self.push_message(m));
                    if let Err(e) = pushed {
                        self.note(format!("the transcript refused a notice: {e}"));
                    }
                }
            }
            Kind::Request {
                purpose, reserved, ..
            } => self.meter.requests.push((event.seq, purpose, reserved)),
            // A compaction's summary, expandable at its divider.
            Kind::Assistant {
                request,
                content,
                finish,
                incomplete,
                calls,
                ..
            } if self.meter.request(request).map(|r| r.0) == Some(Purpose::Compact) => {
                // As `compact::in_force` decides whether it stands.
                let stands = !incomplete
                    && finish == "stop"
                    && calls.is_empty()
                    && content.as_deref().is_some_and(|c| !c.trim().is_empty());
                let (status, said) = if stands {
                    (
                        None,
                        "from here the model's view begins with this summary, the state carried over and its most recent steps",
                    )
                } else {
                    (
                        Some(("not compacted", Tone::Bad)),
                        "this summary does not stand; the model's view is as it was",
                    )
                };
                let pushed = divider(if stands { "compacted" } else { "compaction" })
                    .and_then(|m| match status {
                        Some((status, tone)) => m.status(status, tone),
                        None => Ok(m),
                    })
                    .and_then(|m| m.text(said))
                    .and_then(|m| m.section("summary", content.as_deref().unwrap_or_default(), true))
                    .map_err(|e| e.to_string())
                    .and_then(|m| self.push_message(m));
                if let Ok(index) = pushed {
                    self.exchange(request, index);
                }
                if let Err(e) = pushed {
                    self.note(format!("the transcript refused a summary: {e}"));
                }
            }
            Kind::Assistant {
                request,
                content,
                reasoning,
                details,
                finish,
                incomplete,
                calls,
                ..
            } => {
                let reasoning = reasoning.filter(|r| !r.trim().is_empty());
                let text = content.unwrap_or_default();
                // A reply with calls and no text stands on its reasoning's
                // summary, which the model may give where it gave no
                // sentence (DESIGN.md §4).
                let thought = (text.is_empty() && !calls.is_empty())
                    .then(|| {
                        crate::activity::reasoning_summary(details.as_deref(), reasoning.as_deref())
                    })
                    .flatten();
                let text = match (text.is_empty(), calls.is_empty(), &thought) {
                    (true, true, _) => "(no text)",
                    (true, false, Some(thought)) => thought,
                    (true, false, None) => "",
                    _ => &text,
                };
                // Each call whole while tool activity shows; else one line
                // for them all, the calls and their edits behind it.
                let (title, called, folded) = if self.show_activity {
                    let called = calls
                        .iter()
                        .map(|c| format!("{}({})", c.name, c.arguments))
                        .collect::<Vec<String>>()
                        .join("\n");
                    ("tool calls".to_string(), called, false)
                } else {
                    (
                        crate::activity::summary(&calls),
                        crate::activity::detail(&calls),
                        true,
                    )
                };
                let verdict = if incomplete {
                    Some(("incomplete", Tone::Bad))
                } else if finish == "stop" || (finish == "tool_calls" && !calls.is_empty()) {
                    // How a reply ends when it answers or calls tools.
                    None
                } else {
                    Some((finish.as_str(), Tone::Neutral))
                };
                let mut message = Message::new(self.author(request))
                    .map(|m| m.side(Side::Plain))
                    .and_then(|m| self.stamped(m, event.time));
                if let Some(reasoning) = &reasoning {
                    message = message.and_then(|m| m.section("reasoning", reasoning, true));
                }
                // A reply of calls alone has no body: its calls' line
                // says what it did.
                let message = message
                    .and_then(|m| match text {
                        "" => Ok(m),
                        text => reply_body(m, text),
                    })
                    .and_then(|m| match (calls.is_empty(), folded) {
                        (true, _) => Ok(m),
                        (false, true) => m.section(&title, &called, true),
                        (false, false) => m.excerpt(&title, &called),
                    })
                    .and_then(|m| match verdict {
                        Some((verdict, tone)) => m.verdict(verdict, tone),
                        None => Ok(m),
                    });
                if self.undrawn == Some(request) {
                    self.undrawn = None;
                }
                let shown = match message.map_err(|e| e.to_string()) {
                    Err(e) => Err(e),
                    Ok(message) => match self.streaming.filter(|s| s.request == request) {
                        Some(_) => {
                            // The calls are a section of their own, which a
                            // stream never draws: a reply with calls is
                            // always drawn again whole.
                            let sections: Vec<&str> = reasoning
                                .as_deref()
                                .into_iter()
                                .chain([text])
                                .chain((!calls.is_empty()).then_some(called.as_str()))
                                .collect();
                            self.settle_stream(&sections, verdict, event.time, message)
                        }
                        None => self.push_message(message),
                    },
                };
                match shown {
                    Ok(index) => {
                        self.meter.replies.push((request, index));
                        self.exchange(request, index);
                    }
                    Err(e) => self.note(format!("the transcript refused a reply: {e}")),
                }
            }
            Kind::Usage {
                request,
                tokens: counts,
                cost,
                ..
            } => {
                self.meter.charged.push(request);
                self.meter.spent = self.meter.spent.saturating_add(cost);
                if self.meter.request(request).map(|(p, _)| p) == Some(Purpose::Turn)
                    && counts.prompt > 0
                {
                    self.meter.context = Some(counts.prompt.saturating_add(counts.completion));
                }
                let index = self
                    .meter
                    .replies
                    .iter()
                    .rev()
                    .find(|(r, _)| *r == request)
                    .map(|(_, index)| *index);
                if let Some(index) = index {
                    let status = format!(
                        "in {} (cached {}, written {}) out {} {}",
                        tokens(counts.prompt),
                        tokens(counts.cached),
                        tokens(counts.cache_write),
                        tokens(counts.completion),
                        cost::show(cost)
                    );
                    let _ = self
                        .transcript
                        .set_status(index, Some((&status, Tone::Neutral)));
                }
            }
            Kind::Prefix { text } => self.system(Ok(&text), self.system_shown),
            // A sub-agent's own transcript starts with its prompt.
            Kind::Task {
                agent,
                model,
                prefix,
                prompt,
                ..
            } => {
                self.system(Ok(&prefix), false);
                let pushed = divider(&format!("{agent} sub-agent"))
                    .and_then(|m| m.text(&format!("the {agent} sub-agent runs on {model}")))
                    .and_then(|m| m.section("prompt", &prompt, true))
                    .map_err(|e| e.to_string())
                    .and_then(|m| self.push_message(m));
                match pushed {
                    Ok(index) => self.messages.push((event.seq, index)),
                    Err(e) => self.note(format!("the transcript refused a sub-agent: {e}")),
                }
            }
            // A review the person asked for, which the model reads as a
            // review, not as their words (DESIGN.md §15, `/review`).
            Kind::Review {
                revision,
                model,
                text,
                ..
            } => {
                let pushed = Message::new("review")
                    .and_then(|m| {
                        m.status(&format!("{model}'s review of {revision}"), Tone::Neutral)
                    })
                    .and_then(|m| m.text(&text))
                    .map_err(|e| e.to_string())
                    .and_then(|m| self.push_message(m));
                if let Err(e) = pushed {
                    self.note(format!("the transcript refused a review: {e}"));
                }
            }
            Kind::Title { .. } | Kind::ToolCall { .. } => {}
            // The model's copy of news of an MCP server; its `mcp` event
            // says it here.
            Kind::Notification { mcp: true, .. } => {}
            Kind::Notice { text } | Kind::Notification { text, .. } => self.notice_message(&text),
            Kind::TaskNote { .. } => {
                self.notice_message("the sub-agent was told its next request is its last, and asked, without calling a tool, where the work stands")
            }
            Kind::Message {
                from,
                role,
                text,
                status,
                held,
                ..
            } => {
                let header = match (role, &status) {
                    (Role::Orchestrator, _) => "the orchestrator".to_string(),
                    (Role::Conversation | Role::Desktop, None) => format!("conversation {}", self.named(&from)),
                    (Role::Conversation | Role::Desktop, Some(status)) => {
                        format!("report ({status}) from {}", self.named(&from))
                    }
                };
                let held = held.map(|held| match held {
                    Held::Paused => "held: paused",
                    Held::Budget => "held: wake budget",
                });
                let pushed = Message::new(&header)
                    .map(|m| m.side(Side::Left))
                    .and_then(|m| self.stamped(m, event.time))
                    .and_then(|m| m.text(&text))
                    .and_then(|m| match held {
                        Some(held) => m.verdict(held, Tone::Neutral),
                        None => Ok(m),
                    })
                    .map_err(|e| e.to_string())
                    .and_then(|m| self.push_message(m));
                match pushed {
                    Ok(index) => self.messages.push((event.seq, index)),
                    Err(e) => self.note(format!("the transcript refused a message: {e}")),
                }
            }
            Kind::Fired {
                schedule,
                author,
                text,
                skipped,
                ..
            } => {
                let header = match &author {
                    None => format!("schedule {schedule}"),
                    Some(author) => {
                        format!("schedule {schedule}, asked for by {}", self.named(author))
                    }
                };
                let skipped = skipped.map(|why| format!("skipped: {why}"));
                let pushed = Message::new(&header)
                    .and_then(|m| m.text(&text))
                    .and_then(|m| match &skipped {
                        Some(skipped) => m.verdict(skipped, Tone::Neutral),
                        None => Ok(m),
                    })
                    .map_err(|e| e.to_string())
                    .and_then(|m| self.push_message(m));
                match pushed {
                    Ok(index) => self.messages.push((event.seq, index)),
                    Err(e) => self.note(format!("the transcript refused a firing: {e}")),
                }
            }
            // Folded, a result says only that it failed, on one line, and
            // shows the pictures it returned; the step's line says what
            // was called.
            Kind::ToolResult {
                name,
                content,
                error,
                pictures,
                ..
            } if !self.show_activity && name != "task" => {
                if error {
                    let first = content.lines().next().unwrap_or_default();
                    let first: String = first.chars().take(300).collect();
                    self.notice_message(&format!(
                        "tool {} failed: {}",
                        crate::tools::visible(&name),
                        crate::tools::visible(&first)
                    ));
                }
                if !pictures.is_empty() {
                    let pushed = Message::new(&format!("tool {}", crate::tools::visible(&name)))
                        .and_then(|m| self.show_pictures(m, &pictures))
                        .map_err(|e| e.to_string())
                        .and_then(|m| self.push_message(m));
                    if let Err(e) = pushed {
                        self.note(format!("the transcript refused a tool's pictures: {e}"));
                    }
                }
            }
            Kind::ToolResult {
                name,
                content,
                error,
                pictures,
                ..
            } => {
                let source: std::sync::Arc<str> = std::sync::Arc::from(content.as_str());
                let mut message = Message::new(&format!("tool {name}"))
                    .and_then(|m| m.excerpt("result", &content))
                    .and_then(|m| m.source(source))
                    .and_then(|m| self.show_pictures(m, &pictures));
                if error {
                    message = message.and_then(|m| m.verdict("error", Tone::Bad));
                }
                let pushed = message
                    .map_err(|e| e.to_string())
                    .and_then(|m| self.push_message(m));
                if let Err(e) = pushed {
                    self.note(format!("the transcript refused a tool result: {e}"));
                }
            }
            // An older td-agent's step snapshots and undo: nothing now.
            Kind::Retired { .. } => {}
            // The `shell` call's result says it started.
            Kind::Process { .. } => {}
            // A start that listed what was listed before says nothing new,
            // as a conversation retired after each turn starts at each.
            Kind::Mcp {
                outcome: crate::store::Served::Same { .. },
                ..
            } => {}
            Kind::Mcp {
                server, outcome, ..
            } => self.notice_message(&crate::history::mcp(&server, &outcome)),
            Kind::Ended {
                number, how, held, ..
            } => self.notice_message(&format!(
                "background process p{number} ended: {how}{}",
                match held {
                    Some(Held::Paused) => "; held: paused",
                    Some(Held::Budget) => "; held: wake budget",
                    None => "",
                }
            )),
            Kind::Todo { items, cleared } => {
                if cleared && self.transcript_task.is_none() {
                    self.notice_message("you cleared the todo list");
                }
                let rows = self.todo_rows();
                self.todo = items;
                if self.todo_rows() != rows {
                    self.place();
                }
            }
            Kind::Routing { routing } => {
                if self.routing_asked.as_ref() == Some(&routing) {
                    self.routing_asked = None;
                }
                self.routing = routing;
                let said = format!("routing {}, from the next request", self.routing());
                if self.transcript_task.is_none() {
                    self.notice_message(&said);
                }
                self.touch();
            }
            Kind::Choice { model, effort } => {
                self.choice = (model, effort);
                // The process logs choices in the order they were asked.
                if self.asked.front() == Some(&self.choice) {
                    self.asked.pop_front();
                }
                let effort = if self.reasoning(self.model()) {
                    format!("reasoning effort {}", self.effort())
                } else {
                    "no reasoning".to_string()
                };
                let said = format!("model {}, {effort}, from the next request", self.model());
                if self.transcript_task.is_none() {
                    self.notice_message(&said);
                }
                self.touch();
            }
            Kind::Pause { paused } => {
                self.relist();
                if self.transcript_task.is_none() {
                    self.notice_message(if paused {
                        "paused: messages from other conversations wait, held, until you resume it (C-S-p) or write here"
                    } else {
                        "resumed"
                    });
                }
            }
            // Folded, a call allowed by the mode, a rule or the classifier
            // says nothing the step's line does not; the person's answer,
            // a refusal and a question are said.
            Kind::Approval { outcome, by, .. }
                if outcome == "allow" && by != "human" && !self.show_activity => {}
            Kind::Approval { outcome, by, .. } => {
                self.notice_message(&format!("approval: {outcome}, decided by {by}"));
            }
            // A divider where the model's view was compacted; the
            // transcript above it stays whole (DESIGN.md §14).
            Kind::Compaction {
                summary: Some(asked),
                ..
            } => self.notice_message(&format!(
                "compacting: a handoff summary is asked for, to stand in the model's view for what came before #{}; the transcript keeps it all",
                asked.tail
            )),
            Kind::Compaction { pruned, .. } => self.notice_message(&format!(
                "compacted: from here the model is sent {} older tool results as stubs, which history_read resolves",
                pruned.len()
            )),
        }
        self.touch();
    }

    /// The system context's message (DESIGN.md §4): the prefix in force
    /// from here, folded, or a notice of why the window has none.
    fn system(&mut self, prefix: Result<&str, &str>, replaced: bool) {
        if self.transcript_task.is_some() && self.last_seq == 0 {
            return;
        }
        let prefix = match prefix {
            Ok(prefix) => prefix,
            Err(why) => {
                self.system_shown = true;
                return self.notice_message(&format!("the system context is not shown: {why}"));
            }
        };
        let pushed = crate::system::message(prefix, replaced).and_then(|message| match message {
            Some(message) => self.push_message(message).map(|_| self.system_shown = true),
            None => Ok(()),
        });
        if let Err(e) = pushed {
            self.note(format!("the transcript refused the system context: {e}"));
        }
    }

    /// A notice of td-agent's in the transcript.
    fn notice_message(&mut self, text: &str) {
        let pushed = divider("notice")
            .and_then(|m| m.text(text))
            .map_err(|e| e.to_string())
            .and_then(|m| self.push_message(m));
        if let Err(e) = pushed {
            self.note(format!("the transcript refused a notice: {e}"));
        }
    }

    /// Conversation `id` as a message's header names it: its title, short,
    /// and the start of its id.
    pub fn named(&self, id: &Id) -> String {
        self.book.named(id)
    }

    /// The rows the todo list takes.
    fn todo_rows(&self) -> usize {
        match (self.todo.is_empty(), self.todo_open) {
            (true, _) => 0,
            (false, false) => 1,
            (false, true) => self.todo.len().min(TODO_ROWS),
        }
    }

    /// The rows the strip under the transcript takes: the open
    /// conversation's question's, the queued messages', then the todo
    /// list's.
    fn strip_rows(&self) -> usize {
        self.question_lines().len() + self.todo_rows() + self.queued.len().min(QUEUED_ROWS)
    }

    /// The todo list's lines as drawn: collapsed, the item in progress,
    /// or the first not done; open, every item that fits.
    pub fn todo_lines(&self) -> Vec<String> {
        let line = |item: &TodoItem| format!("{} {}", tools::mark(item.status), item.content);
        if self.todo.is_empty() {
            return Vec::new();
        }
        if !self.todo_open {
            let done = self
                .todo
                .iter()
                .filter(|i| i.status == Status::Done)
                .count();
            let current = self
                .todo
                .iter()
                .find(|i| i.status == Status::InProgress)
                .or_else(|| self.todo.iter().find(|i| i.status == Status::Pending))
                .map_or_else(|| "all done".to_string(), line);
            return vec![format!(
                "todo {done}/{}: {current} | C-t shows all, C-S-t clears",
                self.todo.len()
            )];
        }
        let shown = self.todo_rows();
        let mut lines: Vec<String> = self.todo.iter().take(shown).map(line).collect();
        if self.todo.len() > shown {
            if let Some(last) = lines.last_mut() {
                *last = format!("\u{2026} {} more", self.todo.len() - shown + 1);
            }
        }
        lines
    }

    /// Appends a message to the transcript. The list's bounds are smaller
    /// than a log's, so when one refuses it the oldest messages go, an
    /// eighth at a time, and the transcript keeps the most recent; the
    /// log still holds every one.
    fn push_message(&mut self, message: Message) -> Result<usize, String> {
        loop {
            match self.transcript.push(message.clone()) {
                Ok(index) => return Ok(index),
                Err(e) if self.transcript.is_empty() || e != MessagesError::Limit => {
                    return Err(e.to_string())
                }
                Err(_) => self.evict(),
            }
        }
    }

    /// Drops the transcript's oldest eighth, keeping the indices its
    /// turns, replies and a streaming reply find their messages by.
    fn evict(&mut self) {
        let count = (self.transcript.len() / 8).max(1);
        self.transcript.remove_first(count);
        for list in [
            &mut self.messages,
            &mut self.meter.replies,
            &mut self.exchanges,
        ] {
            list.retain(|(_, index)| *index >= count);
            for (_, index) in list.iter_mut() {
                *index = index.saturating_sub(count);
            }
        }
        self.streaming = self
            .streaming
            .filter(|s| s.index >= count)
            .map(|s| Streaming {
                index: s.index - count,
                ..s
            });
        self.note("the transcript shows the most recent messages; the log keeps every one");
    }

    /// What a streaming reply brought since the last, drawn into its
    /// message, which the request's first delta starts (DESIGN.md §4).
    /// Once the transcript cannot draw it, the rest waits for the log.
    fn delta(&mut self, request: u64, reasoning: &str, content: &str) {
        if self.task_requests.get(&request).copied() != self.transcript_task {
            return;
        }
        // A compaction's summary is shown whole, folded, when it comes.
        let summary = self.meter.request(request).map(|r| r.0) == Some(Purpose::Compact);
        // A reply already shown whole, as a redraw that read the log
        // before the stream's last frames came shows it, takes no more.
        let shown = self.meter.replies.iter().any(|(r, _)| *r == request);
        if (reasoning.is_empty() && content.is_empty())
            || self.undrawn == Some(request)
            || summary
            || shown
        {
            return;
        }
        let drawn = match self.streaming.filter(|s| s.request == request) {
            None => self.start_stream(request, reasoning, content),
            Some(streaming) => self.extend_stream(streaming, reasoning, content),
        };
        if let Err(e) = drawn {
            self.cut_stream(request, &e);
        }
        self.touch();
    }

    /// The transcript cannot draw request `request`'s reply as it comes:
    /// its deltas are dropped from here, and its reply shown once logged.
    fn cut_stream(&mut self, request: u64, e: &str) {
        self.undrawn = Some(request);
        self.restyled.1 = false;
        if let Some(streaming) = self.streaming.filter(|s| s.request == request) {
            let _ = self
                .transcript
                .set_status(streaming.index, Some(("cut short", Tone::Bad)));
        }
        self.note(format!(
            "the transcript cannot draw the reply as it comes ({e}); it shows it once whole"
        ));
    }

    /// The process died mid-stream: what was drawn stays, marked. The log
    /// never holds it; a restart shows the request interrupted.
    fn stream_died(&mut self) {
        // What came and waits for the clock is drawn first.
        if self.restyled.1 {
            let _ = self.restyle();
        }
        if let Some(streaming) = self.streaming.take() {
            let _ = self
                .transcript
                .set_status(streaming.index, Some(("interrupted", Tone::Bad)));
        }
        self.undrawn = None;
    }

    /// `edit` on the streaming message, room made as `push_message` makes
    /// it when the transcript is at its limit; the message's index after.
    fn edit_stream(
        &mut self,
        mut edit: impl FnMut(&mut messages::Controller, usize) -> Result<(), MessagesError>,
    ) -> Result<usize, String> {
        loop {
            let Some(index) = self.streaming.map(|s| s.index) else {
                return Err("its message was dropped from the transcript".into());
            };
            match edit(&mut self.transcript, index) {
                Ok(()) => return Ok(index),
                Err(e) if self.transcript.len() <= 1 || e != MessagesError::Limit => {
                    return Err(e.to_string())
                }
                Err(_) => self.evict(),
            }
        }
    }

    /// Whose reply request `request` brings: a sub-agent's is its own,
    /// not the conversation's (DESIGN.md §12, `task`).
    fn author(&self, request: u64) -> &'static str {
        match self.meter.request(request).map(|r| r.0) {
            Some(Purpose::Task) => "sub-agent",
            _ => "assistant",
        }
    }

    /// A streaming message: its reasoning section, when there is
    /// reasoning, then its text, as Markdown when `styled`.
    fn streaming_message(
        who: &str,
        reasoning: Option<&str>,
        text: &str,
        styled: bool,
    ) -> Result<Message, String> {
        let mut message = Message::new(who)
            .map(|m| m.side(Side::Plain))
            .and_then(|m| m.status("streaming", Tone::Neutral));
        if let Some(reasoning) = reasoning {
            message = message.and_then(|m| m.section("reasoning", reasoning, true));
        }
        message
            .and_then(|m| {
                if styled {
                    reply_body(m, text)
                } else {
                    m.text(text)
                }
            })
            .map_err(|e| e.to_string())
    }

    fn start_stream(&mut self, request: u64, reasoning: &str, content: &str) -> Result<(), String> {
        let has = !reasoning.is_empty();
        let message = Self::streaming_message(
            self.author(request),
            has.then_some(reasoning),
            content,
            true,
        )?;
        let index = self.push_message(message)?;
        self.streaming = Some(Streaming {
            request,
            index,
            reasoning: has,
        });
        self.stream_text.clear();
        self.stream_text.push_str(content);
        self.restyled = (self.clock, false);
        self.stream_plain = false;
        Ok(())
    }

    fn extend_stream(
        &mut self,
        streaming: Streaming,
        reasoning: &str,
        content: &str,
    ) -> Result<(), String> {
        if !reasoning.is_empty() {
            if streaming.reasoning {
                self.edit_stream(|list, index| list.append(index, 0, reasoning))?;
            } else {
                // Reasoning after text: drawn again with its section first.
                let text = self.stream_text.clone();
                let message = Self::streaming_message(
                    self.author(streaming.request),
                    Some(reasoning),
                    &text,
                    !self.stream_plain,
                )?;
                self.edit_stream(|list, index| list.replace(index, message.clone()))?;
                if let Some(drawn) = self.streaming.as_mut() {
                    drawn.reasoning = true;
                }
            }
        }
        if !content.is_empty() {
            if self.stream_text.len().saturating_add(content.len()) > td_ui::rich::MAX_BYTES {
                return Err("the reply is longer than the transcript shows".into());
            }
            self.stream_text.push_str(content);
            if self.stream_plain {
                let section = usize::from(self.streaming.is_some_and(|s| s.reasoning));
                self.edit_stream(|list, index| list.append(index, section, content))?;
            } else if self.stream_text.len() <= RESTYLE_EAGER_BYTES {
                self.restyle()?;
            } else {
                self.restyled.1 = true;
            }
        }
        Ok(())
    }

    /// Draws the streaming reply's text so far as Markdown, whole: a later
    /// delimiter may restyle what came before it. Past what styled text
    /// holds, the reply is drawn again as written and appended to from
    /// then on. A reply already cut short is not drawn.
    fn restyle(&mut self) -> Result<(), String> {
        self.restyled = (self.clock, false);
        let Some(streaming) = self
            .streaming
            .filter(|s| self.undrawn != Some(s.request) && !self.stream_plain)
        else {
            return Ok(());
        };
        let section = usize::from(streaming.reasoning);
        if let Some(rich) = crate::markdown::rich(&self.stream_text) {
            // Cloned per try: a try that makes room tries again.
            self.edit_stream(|list, index| list.set_rich(index, section, rich.clone()))?;
            return Ok(());
        }
        let drawn = self.transcript.message(streaming.index);
        let collapsed = drawn.is_some_and(|m| m.is_collapsed());
        let reasoning = streaming.reasoning.then(|| {
            drawn
                .and_then(|m| m.section_text(0))
                .unwrap_or_default()
                .to_string()
        });
        // Drawn again whole, folded as the person left it; its reasoning
        // is folded again.
        let message = Self::streaming_message(
            self.author(streaming.request),
            reasoning.as_deref(),
            &self.stream_text,
            false,
        )?
        .collapsed(collapsed);
        self.edit_stream(|list, index| list.replace(index, message.clone()))?;
        self.stream_plain = true;
        Ok(())
    }

    /// A streamed reply's message once the reply is logged: kept as drawn,
    /// its reasoning left open or closed as the human left it, when its
    /// sections are the logged reply's; else the logged reply replaces it,
    /// as when the window opened the conversation mid-stream or could not
    /// draw it all. A reply the transcript cannot hold stays as drawn,
    /// marked cut short.
    fn settle_stream(
        &mut self,
        sections: &[&str],
        verdict: Option<(&str, Tone)>,
        time: u64,
        logged: Message,
    ) -> Result<usize, String> {
        let (short, whole) = self.stamp(time);
        let same = self.streaming.is_some_and(|streaming| {
            self.transcript
                .message(streaming.index)
                .is_some_and(|drawn| {
                    drawn.sections() == sections.len()
                        && sections
                            .iter()
                            .enumerate()
                            .all(|(at, text)| drawn.section_text(at) == Some(*text))
                })
        });
        let settled = if same {
            self.edit_stream(|list, index| {
                list.set_status(index, None)
                    .and_then(|()| list.set_verdict(index, verdict))
                    .and_then(|()| list.set_time(index, Some((&short, &whole))))
            })
        } else {
            self.edit_stream(|list, index| list.replace(index, logged.clone()))
        };
        let Some(streaming) = self.streaming.take() else {
            // Its message was evicted to make room: the reply is pushed.
            return self.push_message(logged);
        };
        if let Err(e) = settled {
            // The verdict, which the usage that follows leaves alone.
            let _ = self
                .transcript
                .set_status(streaming.index, None)
                .and_then(|()| {
                    self.transcript
                        .set_verdict(streaming.index, Some(("cut short", Tone::Bad)))
                });
            self.note(format!(
                "the transcript could not show the whole reply: {e}"
            ));
        }
        Ok(streaming.index)
    }

    /// Builds the list's tree (DESIGN.md §4): the ways to start a
    /// conversation at the top, Empty, Directory… and each template in
    /// its configured order, then any template no longer configured that
    /// a conversation names, and conversations with no workspace; under
    /// each, its conversations, the most recently active first; under
    /// each conversation, its background processes. Without the jail only
    /// the groups conversations are in are listed, with no workspace
    /// last. A folded row keeps what is under it out of view. Each item
    /// keeps its id while it is listed, so the view stays where it was as
    /// rows come and go above it. The selected row stays selected while
    /// it is shown, so an update does not move the keyboard's place; a
    /// process that ended leaves its conversation selected; else the open
    /// conversation is.
    fn refresh_list(&mut self) {
        self.list_stale = false;
        let kept = self
            .list
            .selected()
            .and_then(|id| self.items.get(&id))
            .cloned();
        // Folds of conversations since deleted are let go.
        let ids: BTreeSet<&Id> = self.book.rows.iter().map(|row| &row.id).collect();
        self.folded
            .retain(|item| !matches!(item, Item::Conversation(id) if !ids.contains(id)));
        let show = self.show_archived;
        // Each shown conversation's group, once.
        let mut under: BTreeMap<Group, Vec<usize>> = BTreeMap::new();
        for (at, row) in self.book.rows.iter().enumerate() {
            if show || !row.archived {
                let group = Group::of(row.workspace.as_ref(), &self.templates);
                under.entry(group).or_default().push(at);
            }
        }
        let mut groups: Vec<Group> = vec![Group::Empty, Group::Directory];
        groups.extend(
            self.templates
                .iter()
                .map(|(name, _)| Group::Template(name.clone())),
        );
        // Without the jail none starts, so only those with conversations.
        let jailless = self.no_workspaces.is_some();
        if jailless {
            groups.retain(|group| under.contains_key(group));
        }
        groups.extend(
            under
                .keys()
                .filter(|group| matches!(group, Group::Unlisted(_)))
                .cloned(),
        );
        if jailless || under.contains_key(&Group::Bare) {
            groups.push(Group::Bare);
        }
        let mut next = self.next_item;
        let known = &self.item_ids;
        let mut ids: BTreeMap<Item, usize> = BTreeMap::new();
        let mut id_of = |item: &Item| {
            let id = known.get(item).copied().unwrap_or_else(|| {
                next = next.wrapping_add(1);
                next
            });
            ids.insert(item.clone(), id);
            id
        };
        let mut tree: Vec<TreeRow<usize>> = Vec::new();
        let mut items: BTreeMap<usize, Item> = BTreeMap::new();
        let mut labels: BTreeMap<usize, (String, Option<Lead>)> = BTreeMap::new();
        for group in groups {
            let conversations = under.get(&group).map_or(&[][..], Vec::as_slice);
            let item = Item::Group(group.clone());
            let open = !self.folded.contains(&fold_key(&item));
            let parent = id_of(&item);
            tree.push(TreeRow {
                id: parent,
                parent: None,
                depth: 0,
                children: !conversations.is_empty(),
                expanded: open && !conversations.is_empty(),
            });
            labels.insert(parent, (self.group_label(&group), None));
            items.insert(parent, item);
            if !open {
                continue;
            }
            for &at in conversations {
                let Some(row) = self.book.rows.get(at) else {
                    continue;
                };
                let running = self.processes.get(&row.id).filter(|p| !p.is_empty());
                let tasks = self
                    .sub_agents
                    .get(&row.id)
                    .filter(|t| !t.starts.is_empty());
                let under = running.is_some() || tasks.is_some();
                let item = Item::Conversation(row.id.clone());
                let open = !self.folded.contains(&item);
                let conversation = id_of(&item);
                tree.push(TreeRow {
                    id: conversation,
                    parent: Some(parent),
                    depth: 1,
                    children: under,
                    expanded: open && under,
                });
                let state = self.conversation_state(row);
                let label = state_label(state, &row.title);
                labels.insert(
                    conversation,
                    (
                        if row.unconfined {
                            format!("{label} {UNCONFINED_MARK}")
                        } else {
                            label
                        },
                        state_lead(state),
                    ),
                );
                items.insert(conversation, item);
                if !open {
                    continue;
                }
                for (number, command) in running.into_iter().flatten() {
                    let cut: String = command.chars().take(MAX_PROCESS_LABEL).collect();
                    let item = Item::Process(row.id.clone(), *number);
                    let process = id_of(&item);
                    tree.push(TreeRow {
                        id: process,
                        parent: Some(conversation),
                        depth: 2,
                        children: false,
                        expanded: false,
                    });
                    labels.insert(
                        process,
                        (
                            state_label(
                                "running",
                                &format!("p{number} {}", crate::tools::visible(&cut)),
                            ),
                            state_lead("running"),
                        ),
                    );
                    items.insert(process, item);
                }
                let starts = tasks.map(|t| &t.starts);
                let listed = starts.into_iter().flat_map(|s| s.values().rev());
                for start in listed.take(MAX_SUB_AGENT_ROWS) {
                    let item = Item::SubAgent(row.id.clone(), start.seq);
                    let task = id_of(&item);
                    tree.push(TreeRow {
                        id: task,
                        parent: Some(conversation),
                        depth: 2,
                        children: false,
                        expanded: false,
                    });
                    let running = tasks.is_some_and(|tasks| tasks.running.contains(&start.call))
                        && row.state == RowState::Running;
                    let title =
                        crate::tools::visible(&format!("{}: {}", start.agent, start.prompt));
                    let state = if running { "running" } else { "" };
                    labels.insert(task, (state_label(state, &title), state_lead(state)));
                    items.insert(task, item);
                }
                let more = starts
                    .map_or(0, BTreeMap::len)
                    .saturating_sub(MAX_SUB_AGENT_ROWS);
                if more > 0 {
                    let item = Item::Earlier(row.id.clone());
                    let earlier = id_of(&item);
                    tree.push(TreeRow {
                        id: earlier,
                        parent: Some(conversation),
                        depth: 2,
                        children: false,
                        expanded: false,
                    });
                    labels.insert(
                        earlier,
                        (format!("{more} earlier sub-agent(s), in its log"), None),
                    );
                    items.insert(earlier, item);
                }
            }
        }
        // The items and the drawn rows change together, or not at all: a
        // tree refused leaves both, and the ids, as they were.
        match Model::new(&tree, COLUMNS) {
            Ok(model) => {
                self.items = items;
                self.item_labels = labels;
                self.item_ids = ids;
                self.next_item = next;
                if let Err(e) = self.list.replace(model) {
                    self.note(format!("the list: {e}"));
                }
            }
            Err(e) => self.note(format!("the list: {e}")),
        }
        let selected = kept
            .and_then(|kept| {
                self.listed(&kept).or_else(|| match kept {
                    // A process that ended leaves its conversation selected.
                    Item::Process(id, _) | Item::SubAgent(id, _) | Item::Earlier(id) => {
                        self.listed(&Item::Conversation(id))
                    }
                    _ => None,
                })
            })
            .or_else(|| self.shown_active());
        self.list.select(selected, true);
        self.touch();
    }

    /// The list rebuilt, or, while a log is replayed, once it has been.
    fn relist(&mut self) {
        if self.last_seq < self.replaying_to {
            self.list_stale = true;
        } else {
            self.refresh_list();
        }
    }

    /// The list's id of `item`, when the list shows it.
    fn listed(&self, item: &Item) -> Option<usize> {
        self.item_ids.get(item).copied()
    }

    /// The workspace heading already identifies where its conversations work.
    fn group_label(&self, group: &Group) -> String {
        let name = match group {
            Group::Empty => crate::config::EMPTY.to_string(),
            Group::Directory => crate::config::DIRECTORY.to_string(),
            Group::Template(name) => name.clone(),
            Group::Unlisted(name) => format!("{name} (not configured)"),
            Group::Bare => "No workspace".to_string(),
        };
        crate::tools::visible(&name)
    }

    fn conversation_state(&self, row: &Row) -> &'static str {
        let id = &row.id;
        if self.removals.iter().any(|(of, _, _, _)| of == id) {
            ASKS
        } else if let Some(doing) = self.closing_word(id) {
            doing
        } else if self.cards.iter().any(|c| &c.conversation == id)
            || self.questions.iter().any(|q| &q.conversation == id)
        {
            ASKS
        } else {
            row.word()
        }
    }

    /// The list's row `id` activated: a way to start a conversation
    /// starts one, a conversation opens, a background process's output
    /// shows, and a sub-agent's conversation opens at its start, or,
    /// for those past the list's, at its end.
    fn activate(&mut self, id: usize) {
        match self.items.get(&id).cloned() {
            Some(Item::Process(id, number)) => {
                self.cancel_pointer();
                self.requests.push(Request::Output { id, number });
            }
            Some(Item::Conversation(id)) => self.open(id),
            Some(Item::SubAgent(id, seq)) => self.open_sub_agent(id, seq),
            Some(Item::Earlier(id)) => self.open(id),
            Some(Item::Group(group)) => self.start_in(group),
            None => {}
        }
    }

    /// A conversation started from group `group`'s row (DESIGN.md §4): at
    /// once, the composer then focused to write its first message, but
    /// for Directory…, which asks for the folder first; a template no
    /// longer configured, and any group while the jail cannot run but no
    /// workspace, or no workspace while it can, start none and say why.
    /// The same group's again within a double press's time is the same
    /// start, so a double press makes one.
    fn start_in(&mut self, group: Group) {
        self.cancel_pointer();
        let now = Instant::now();
        if self
            .started_in
            .as_ref()
            .is_some_and(|(at, of)| *of == group && now.duration_since(*at) <= DOUBLE_PRESS)
        {
            // Its press took the focus and the selection back to the list.
            if self.composing {
                self.list.select(self.shown_active(), false);
                self.set_focus(Focus::Composer);
            }
            return;
        }
        let again = group.clone();
        let started = match (&self.no_workspaces, group) {
            (Some(_), Group::Bare) => Some(Request::New),
            (Some(why), _) => {
                let why = why.clone();
                self.note(format!(
                    "no workspace can be made, so only a conversation with none starts: {why}"
                ));
                None
            }
            (None, Group::Empty) if self.jailless.is_some() => {
                self.ask_unconfine(None);
                None
            }
            (None, Group::Directory) if self.jailless.is_some() => {
                self.open_chooser_for(true);
                None
            }
            (None, Group::Template(_)) if self.jailless.is_some() => {
                self.note(format!(
                    "a template's workspace is always jailed, and there is no jail: {}",
                    self.jailless.clone().unwrap_or_default()
                ));
                None
            }
            (None, Group::Empty) => Some(Request::NewScratch(false)),
            (None, Group::Directory) => {
                self.open_chooser();
                None
            }
            (None, Group::Template(name)) => Some(Request::NewFrom(name)),
            (None, Group::Unlisted(name)) => {
                self.note(format!(
                    "template {} is no longer configured, so nothing starts from it; its conversations are kept",
                    crate::tools::visible(&name)
                ));
                None
            }
            (None, Group::Bare) => {
                self.note(
                    "a conversation with no workspace starts only when the jail cannot run; start one from a template",
                );
                None
            }
        };
        if let Some(request) = started {
            self.requests.push(request);
            self.started_in = Some((now, again));
            self.composing = false;
        }
        self.touch();
    }

    /// Opens sub-agent `seq`'s conversation `id`, its transcript then
    /// showing the sub-agent's start, the sub-agent's row kept selected:
    /// at once when the transcript has it, else once the log brings it.
    fn open_sub_agent(&mut self, id: Id, seq: u64) {
        if self.away.is_some() {
            return self.requests.push(Request::Open(id));
        }
        let item = Item::SubAgent(id.clone(), seq);
        self.open(id.clone());
        // Refused, it said why and selected the open conversation.
        if self.book.active.as_ref() != Some(&id) {
            return;
        }
        // Rebuild from the durable log even when switching views of the
        // same conversation. No child events are copied or discarded.
        if !self.requests.contains(&Request::Open(id.clone()))
            && !self.requests.contains(&Request::Redraw)
        {
            self.requests.push(Request::Redraw);
        }
        self.transcript_task = Some(seq);
        self.clear_transcript();
        self.focus_task = Some((id, seq));
        self.show_task();
        self.list.select(self.listed(&item), true);
        self.touch();
    }

    /// The sub-agent start the transcript is to show, shown once the log
    /// has been replayed, so the messages after it do not take the view
    /// on; one its log brought but the transcript no longer holds is said
    /// to be so.
    fn show_task(&mut self) {
        let Some((id, seq)) = self.focus_task.clone() else {
            return;
        };
        if self.book.active.as_ref() != Some(&id) {
            self.focus_task = None;
            return;
        }
        if self.last_seq < self.replaying_to {
            return;
        }
        match self.messages.iter().find(|(s, _)| *s == seq) {
            Some(&(_, index)) => {
                self.focus_task = None;
                self.transcript.focus_on(index);
                self.touch();
            }
            None if self.last_seq >= seq => {
                self.focus_task = None;
                self.note(
                    "the transcript no longer shows that sub-agent's start; the log keeps it",
                );
            }
            None => {}
        }
    }

    /// The open conversation's row in the list, when it shows it.
    fn shown_active(&self) -> Option<usize> {
        let id = self.book.active.as_ref()?;
        match self.transcript_task {
            Some(seq) => self.listed(&Item::SubAgent(id.clone(), seq)),
            None => self.listed(&Item::Conversation(id.clone())),
        }
    }

    /// The conversation of the list's row `id`, when it is one.
    fn conversation_at(&self, id: usize) -> Option<Id> {
        match self.items.get(&id) {
            Some(Item::Conversation(id)) => Some(id.clone()),
            _ => None,
        }
    }

    /// Folds away what is under the list's row `id`, or shows it again.
    fn fold(&mut self, id: usize, expanded: bool) {
        let Some(item) = self.items.get(&id).map(fold_key) else {
            return;
        };
        if expanded {
            self.folded.remove(&item);
        } else {
            self.folded.insert(item);
        }
        self.refresh_list();
    }

    // --- input ------------------------------------------------------

    /// A clock tick: the composer's caret blinks by it, a long streaming
    /// reply is drawn again by it, and a tooltip's delay runs by it, from
    /// the first tick its button is under the pointer.
    pub fn tick(&mut self, now: u64) {
        self.clock = now;
        if self.composer.event(PaneEvent::Tick(now)) == PaneOutcome::Changed {
            self.touch();
        }
        if self.prompt.as_mut().is_some_and(|prompt| prompt.tick(now)) {
            self.touch();
        }
        if self.restyled.1 && now.saturating_sub(self.restyled.0) >= RESTYLE_MS {
            let request = self.streaming.map(|s| s.request);
            if let (Err(e), Some(request)) = (self.restyle(), request) {
                self.cut_stream(request, &e);
            }
            self.touch();
        }
        self.retarget();
        if self.tip_target.is_some() && !self.tip_shown {
            let since = *self.tip_since.get_or_insert(now);
            if now.saturating_sub(since) >= TIP_DELAY_MS {
                self.tip_shown = true;
                self.touch();
            }
        }
    }

    /// The button the pointer rests on, as the transcript has it now,
    /// since streaming, a scroll or a resize moves buttons under a still
    /// pointer: a change starts the delay again. Under a modal or the open
    /// menu, nothing is lit or named.
    fn retarget(&mut self) {
        if (self.modal() || self.menu.is_open()) && self.transcript.hover(None) {
            self.touch();
        }
        let target = self
            .transcript
            .tip()
            .map(|tip| (tip.message, tip.target))
            .filter(|_| self.tip_held_at.is_none());
        if target != self.tip_target {
            self.tip_target = target;
            self.tip_since = None;
            if std::mem::take(&mut self.tip_shown) {
                self.touch();
            }
        }
    }

    /// Asks the window to open a reply's link, its target taken now,
    /// before a new drawing of a streaming reply may number its links
    /// anew; the click's repaint clears a selection it jittered.
    fn follow(&mut self, message: usize, section: usize, link: usize) {
        if let Some(target) = self.transcript.link(message, section, link) {
            self.requests.push(Request::OpenLink(target.to_string()));
        }
        self.touch();
    }

    /// The zone the transcript's times are shown in; UTC until the window
    /// gives the machine's.
    pub fn set_zone(&mut self, zone: td_civil::Zone) {
        self.zone = zone;
    }

    /// An event's time in the zone: its hour and minute, shown, and the
    /// whole date, its tooltip.
    fn stamp(&self, time: u64) -> (String, String) {
        let (civil, _) = self.zone.to_local(i64::try_from(time).unwrap_or(i64::MAX));
        (
            format!("{:02}:{:02}", civil.hour, civil.minute),
            td_civil::format_ymd_hms(&civil),
        )
    }

    /// `message` stamped with an event's `time`.
    fn stamped(&self, message: Message, time: u64) -> Result<Message, MessagesError> {
        let (short, whole) = self.stamp(time);
        message.time(&short, &whole)
    }

    /// Whether the face draws icons: the transcript's buttons are then
    /// icons with tooltips (DESIGN.md §4, the transcript's buttons).
    pub fn set_icons(&mut self, icons: bool) {
        if self.transcript.set_icons(icons) {
            self.touch();
        }
    }

    /// The prose faces a reply's styled text is measured and drawn in, or
    /// none for the cell (DESIGN.md §4, Markdown).
    pub fn set_prose(&mut self, faces: Option<Faces>) {
        // A refusal leaves the transcript no layout; placing the panes
        // lays it out again, letting the oldest messages go if it must,
        // and says so.
        let _ = self.transcript.set_prose(faces);
        self.place();
    }

    /// Where the pointer moves with no button held, or `None`: the
    /// transcript's button under it is lit, and its tooltip shows once
    /// the pointer has rested on it `TIP_DELAY_MS`. Under a modal or an
    /// open menu, nothing is.
    pub fn motion(&mut self, at: Option<(i64, i64)>) {
        let at = at.filter(|_| !self.modal() && !self.menu.is_open());
        self.pointer_at = at;
        // The window tells the place again at a release; only a move from
        // where the tooltip was put away lets one show again.
        if at.is_some() && at != self.tip_held_at {
            self.tip_held_at = None;
        }
        if self.transcript.hover(at) {
            self.touch();
        }
        self.retarget();
    }

    /// The tooltip shown, put away by a press, a key or the wheel, and not
    /// shown again until the pointer moves.
    fn put_tip_away(&mut self) {
        if let Some(at) = self.pointer_at {
            self.tip_held_at = Some(at);
        }
        self.tip_target = None;
        self.tip_since = None;
        if std::mem::take(&mut self.tip_shown) {
            self.touch();
        }
    }

    /// The surface changed size.
    pub fn resize(&mut self, surface: Surface) {
        self.surface = surface;
        self.capture = None;
        self.layout();
    }

    fn layout(&mut self) {
        let _ = self.split.event(split::Event::Resize {
            surface: self.surface,
            rect: body(self.surface),
        });
        let _ = self.menu.event(
            Some(self.menu_revision),
            td_ui::menus::Event::Resize(self.surface),
        );
        if let Some(picker) = self.picker.as_mut() {
            if !picker.resize(self.surface, body(self.surface)) {
                self.close_picker();
                self.note("the window is now too small for the picker, which is closed");
            }
        }
        // Too small for its list, it stays open and says so.
        if let Some(notes) = self.notes.as_mut() {
            notes.resize(self.surface, body(self.surface));
        }
        if let Some(chooser) = self.chooser.as_mut() {
            if !chooser.resize(self.surface, body(self.surface)) {
                self.close_chooser();
                self.note("the window is now too small for the directory chooser, which is closed");
            }
        }
        if let Some(confirm) = self.confirm.as_mut() {
            if !confirm.resize(self.surface, body(self.surface)) {
                let said = match confirm.purpose() {
                    confirm::Purpose::Admit { template, .. } => format!(
                        "the window is now too small for the admission card, which is closed: no conversation from template {template:?} was made"
                    ),
                    // A tool's card stays the conversation's, shown again
                    // when there is room (`offer`).
                    confirm::Purpose::Approve { .. } | confirm::Purpose::Resume { .. } => "the window is now too small for the card, which waits until there is room for it: nothing was decided".to_string(),
                    confirm::Purpose::Delete(_) => "the window is now too small for the question, which is closed: nothing was deleted".to_string(),
                    confirm::Purpose::Unconfine(_) => "the window is now too small for the question, which is closed: no conversation was started".to_string(),
                    // Asked again when there is room (`offer`), which says
                    // nothing more meanwhile.
                    confirm::Purpose::Remove(id) => {
                        self.removal_trouble = Some(id.clone());
                        "the window is now too small for the loss card, which waits until there is room for it: nothing was removed".to_string()
                    }
                };
                self.close_confirm();
                self.note(said);
            }
        }
        if let Some(dialog) = self.dialog.as_mut() {
            if !dialog.resize(self.surface) {
                self.close_dialog();
                self.note("the window is now too small for the key dialog, which is closed");
            }
        }
        if let Some(prompt) = self.prompt.as_mut() {
            if !prompt.resize(self.surface) {
                self.close_prompt();
                self.note("the window is now too small for the prompt dialog, which is closed; nothing was saved");
            }
        }
        if let Some(template) = self.template.as_mut() {
            if !template.resize(self.surface) {
                self.close_template();
                self.note("the window is now too small for the template dialog, which is closed; nothing is saved");
            }
        }
        self.place();
    }

    /// The panes where the split's layout puts them. A drag of the
    /// divider comes here alone: a resize of the split would end it.
    fn place(&mut self) {
        let todo_rows = self.strip_rows();
        self.regions = self.split.layout().map(|layout| {
            let s = self.surface.scale.value();
            let right = layout.second;
            let status_height = ((ROW * s) as u32).min(right.height);
            let rest = right.height - status_height;
            let wanted = Well::height(
                (COMPOSER_ROWS * CELL_HEIGHT * s + 2 * s) as u32,
                self.surface.scale,
            );
            // Half the column at most, but a text row whenever it fits.
            let least = Well::height((CELL_HEIGHT * s + 2 * s) as u32, self.surface.scale);
            let composer_height = wanted.min(rest / 2).max(least.min(rest));
            let above = rest - composer_height;
            let todo_height = ((todo_rows * ROW * s) as u32).min(above / 2);
            let transcript_height = above - todo_height;
            let at = |y: u32, height: u32| Rect {
                x: right.x,
                y: right.y + i64::from(y),
                width: right.width,
                height,
            };
            Regions {
                list: layout.first,
                transcript: at(0, transcript_height),
                todo: at(transcript_height, todo_height),
                composer: at(above, composer_height),
                status: at(rest, status_height),
            }
        });
        if let Some(regions) = self.regions {
            if let Err(e) = self.list.resize(self.surface, regions.list) {
                self.note(format!("the list: {e}"));
            }
            let width = (regions.list.width / self.surface.scale.value() as u32)
                .saturating_sub(td_ui::tree_table::GUTTER)
                .clamp(120, td_ui::tree_table::COLUMN_WIDTH);
            if let Err(e) = self.list.set_width(0, width) {
                self.note(format!("the list width: {e}"));
            }
            // A narrower transcript wraps to more rows than its bound
            // may hold: the oldest messages go until it fits.
            loop {
                match self.transcript.resize(self.surface, regions.transcript) {
                    Err(MessagesError::Limit) if !self.transcript.is_empty() => self.evict(),
                    Err(e) => {
                        self.note(format!("the transcript: {e}"));
                        break;
                    }
                    Ok(()) => break,
                }
            }
            let well = Well::new(regions.composer, self.surface.scale);
            self.composer.place(well.inner(), self.surface);
        }
        self.touch();
    }

    fn set_focus(&mut self, focus: Focus) {
        self.focus = focus;
        self.apply_focus();
    }

    /// Whether `f` has the keyboard: it is the focus, the window has it,
    /// and no modal dialog does, under which no widget shows focus.
    fn shows_focus(&self, f: Focus) -> bool {
        self.focused
            && self.dialog.is_none()
            && self.template.is_none()
            && self.prompt.is_none()
            && self.picker.is_none()
            && self.notes.is_none()
            && self.chooser.is_none()
            && self.confirm.is_none()
            && self.focus == f
    }

    /// Hands the keyboard focus to the focused widget, and takes it from
    /// the others, so exactly one shows a focused caret or selection.
    fn apply_focus(&mut self) {
        let on = |f: Focus| self.shows_focus(f);
        let list_focus = if on(Focus::List) {
            tree_table::Focus::Rows
        } else {
            tree_table::Focus::None
        };
        let (list, transcript, composer) = (list_focus, on(Focus::Transcript), on(Focus::Composer));
        let _ = self.list.set_focus(list);
        let notes_focus = self.focused
            && self.dialog.is_none()
            && self.template.is_none()
            && self.prompt.is_none();
        if let Some(notes) = self.notes.as_mut() {
            notes.focus(notes_focus);
        }
        self.transcript.event(
            messages::Event::Focus(transcript),
            &mut td_ui::window::NoClipboard,
        );
        self.composer.event(PaneEvent::Focus(composer));
        let focused = self.focused;
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.focus(focused);
        }
        self.touch();
    }

    /// The conversation `step` rows from the active one, opened.
    /// Archived conversations are passed over.
    fn switch(&mut self, step: isize) {
        let live: Vec<&Id> = self
            .book
            .rows
            .iter()
            .filter(|r| !r.archived && !self.closing(&r.id))
            .map(|r| &r.id)
            .collect();
        let at = self
            .book
            .active
            .as_ref()
            .and_then(|id| live.iter().position(|r| *r == id));
        let next = match at {
            Some(at) => at.checked_add_signed(step),
            None => Some(0),
        };
        if let Some(id) = next.and_then(|i| live.get(i)).map(|id| (*id).clone()) {
            self.open(id);
        }
    }

    /// Opens conversation `id`; opening the one already open again
    /// retries it when its process failed.
    pub(crate) fn open(&mut self, id: Id) {
        // Nothing here can show it: what is shown stays, and the far side not
        // being there is said.
        if self.away.is_some() {
            self.list.select(self.shown_active(), false);
            self.touch();
            return self.requests.push(Request::Open(id));
        }
        if let Some(row) = self.book.rows.iter().find(|r| r.id == id && r.archived) {
            let said = format!(
                "{:?} is archived: Unarchive in its row's menu opens it again",
                row.title
            );
            // The list's selection goes back to the open one.
            self.list.select(self.shown_active(), false);
            self.touch();
            return self.note(said);
        }
        if let Some((row, doing)) = self
            .book
            .rows
            .iter()
            .find(|r| r.id == id)
            .zip(self.closing_word(&id))
        {
            let said = format!(
                "{:?} does not open while td-agent is {doing} it: its workspace is being asked what removing it would lose",
                row.title
            );
            self.list.select(self.shown_active(), false);
            self.touch();
            return self.note(said);
        }
        if self.book.active.as_ref() != Some(&id) || self.active_failed() {
            self.set_active(id.clone());
            self.opening += 1;
            self.requests.push(Request::Open(id));
        } else {
            self.parent_transcript();
        }
    }

    /// A local view change never restarts the conversation process.
    fn parent_transcript(&mut self) {
        if self.transcript_task.take().is_none() {
            return;
        }
        self.focus_task = None;
        self.clear_transcript();
        if !self.requests.contains(&Request::Redraw) {
            self.requests.push(Request::Redraw);
        }
        self.list.select(self.shown_active(), true);
        self.touch();
    }

    /// Focuses and shows the person's message before the transcript's
    /// focused one, or after it, as `C-Up` and `C-Down` do: from the end
    /// with none focused, so the first `C-Up` finds the last. The
    /// keyboard stays where it was.
    fn jump_to_yours(&mut self, back: bool) {
        let len = self.transcript.len();
        let from = self.transcript.focused_message();
        let yours = |index: usize| {
            self.transcript
                .message(index)
                .is_some_and(|message| message.label() == YOU)
        };
        let found = if back {
            (0..from.unwrap_or(len)).rev().find(|&index| yours(index))
        } else {
            (from.map_or(len, |focused| focused + 1)..len).find(|&index| yours(index))
        };
        match found {
            Some(index) => {
                self.transcript.focus_on(index);
                self.touch();
            }
            None if back => self.note("no earlier message of yours"),
            None => self.note("no later message of yours"),
        }
    }

    /// Interrupts the open conversation's running turn, as `Escape` and
    /// Conversation → Stop turn do.
    fn stop(&mut self) {
        if !self.running() {
            return;
        }
        self.requests.push(Request::Interrupt);
        self.note("interrupting the turn");
    }

    /// Whether the open conversation is running a turn.
    fn running(&self) -> bool {
        self.book.active.as_ref().is_some_and(|active| {
            self.book
                .rows
                .iter()
                .any(|row| &row.id == active && row.state == RowState::Running)
        })
    }

    fn active_failed(&self) -> bool {
        self.book.active.as_ref().is_some_and(|active| {
            self.book
                .rows
                .iter()
                .any(|row| &row.id == active && row.state == RowState::Failed)
        })
    }

    /// A message the window could not hand on, back in the composer,
    /// empty or not, so nothing typed is lost.
    pub fn restore(&mut self, text: &str, why: String) {
        match self.composer.append(text) {
            Ok(true) => self.note(format!("{why}; the message is back in the composer")),
            refused => {
                // Not lost without a word: the whole message goes to
                // standard error, which the window always has.
                let e = refused
                    .err()
                    .unwrap_or_else(|| "the composer took nothing".into());
                logged!("td-agent: {why}; a message could not be put back ({e}):\n{text}");
                self.note(format!(
                    "{why}; the message could not be put back ({e}) and is on standard error"
                ));
            }
        }
    }

    fn desktop_tasks(&mut self, line: Option<String>) -> bool {
        let admission = td_alloc::Alloc::UNLIMITED;
        if td_alloc::push_in(&admission, &mut self.requests, Request::DesktopTasks(line)).is_err() {
            self.note("Cannot queue desktop task request.");
            return false;
        }
        true
    }

    /// An empty desktop message opens the prompt without starting a turn.
    fn send(&mut self) {
        let text = self.composer.text().to_string();
        if text.trim().is_empty() {
            // With the far side away it is how the person asks for it back, as the
            // status row says, and any request is that.
            if self.away.is_some() {
                self.requests.push(Request::Redraw);
                return;
            }
            if !text.is_empty()
                || !self
                    .book
                    .rows
                    .iter()
                    .any(|r| r.desktop && Some(&r.id) == self.active())
            {
                return;
            }
        }
        if text.len() > MAX_TEXT {
            self.note(format!(
                "a message is at most {} KiB; this one is {} bytes",
                MAX_TEXT / 1024,
                text.len()
            ));
            return;
        }
        let pictures = self.pictures_named(&text);
        if pictures.len() > crate::picture::MAX_PICTURES {
            self.note(format!(
                "a message carries at most {} pictures; this one names {}",
                crate::picture::MAX_PICTURES,
                pictures.len()
            ));
            return;
        }
        // Input addresses the parent, so its message and reply must show.
        self.parent_transcript();
        if crate::tasks::typed(&text).is_some() {
            if !pictures.is_empty() {
                self.note("Remove attachments before using /tasks.");
                return;
            }
            if !self.desktop_tasks(Some(text)) {
                return;
            }
            self.composer.fresh();
            self.attached.clear();
            self.apply_focus();
            self.touch();
            return;
        }
        // The schedule commands are the human's, not messages (§3), and
        // the window's, whatever the open conversation's process is.
        if let Some(command) = crate::schedule::command(&text) {
            match command {
                Ok(command) => {
                    self.composer.fresh();
                    self.attached.clear();
                    self.apply_focus();
                    self.requests.push(Request::Schedule(command));
                    self.touch();
                }
                Err(why) => self.note(why),
            }
            return;
        }
        // The person's commands (DESIGN.md §15): the window reads the
        // file, and sends the text as typed when there is none.
        let command = crate::commands::typed(&text);
        match &command {
            Some(Err(why)) => {
                self.note(why.clone());
                return;
            }
            Some(Ok(listing @ (crate::commands::Typed::List | crate::commands::Typed::Skills))) => {
                let request = match listing {
                    crate::commands::Typed::Skills => Request::Skills,
                    _ => Request::Commands,
                };
                self.composer.fresh();
                self.attached.clear();
                self.apply_focus();
                self.requests.push(request);
                self.touch();
                return;
            }
            _ => {}
        }
        if self.active_failed() {
            self.note(
                "the conversation's process failed; open it again (Return on its row) to retry",
            );
            return;
        }
        // `/compact` is the human's command, not a message (DESIGN.md §14).
        if let Some(focus) = crate::compact::command(&text) {
            if focus
                .as_ref()
                .is_some_and(|f| f.len() > crate::compact::FOCUS_BYTES)
            {
                self.note(format!(
                    "a compaction's focus is at most {} KiB",
                    crate::compact::FOCUS_BYTES / 1024
                ));
                return;
            }
            if self.book.active.is_none() {
                self.note("no conversation is open");
                return;
            }
            self.composer.fresh();
            self.attached.clear();
            self.apply_focus();
            self.compact(focus);
            return;
        }
        // So is `/review` (DESIGN.md §15, `/review`).
        if let Some(revision) = crate::commands::review(&text) {
            let revision = match revision {
                Ok(revision) => revision,
                Err(why) => {
                    self.note(why);
                    return;
                }
            };
            if self.book.active.is_none() {
                self.note("no conversation is open");
                return;
            }
            self.composer.fresh();
            self.attached.clear();
            self.apply_focus();
            self.requests.push(Request::Review(revision.clone()));
            self.note(format!("reviewing {revision}"));
            self.touch();
            return;
        }
        self.composer.fresh();
        self.attached.clear();
        self.apply_focus();
        let request = match command {
            Some(Ok(crate::commands::Typed::Run { name, args })) => Request::Command {
                name,
                args,
                typed: text,
                pictures,
            },
            _ => Request::Send(text, pictures),
        };
        self.requests.push(request);
        self.touch();
    }

    /// Asks the open conversation to compact itself, from the composer or
    /// the Conversation menu.
    pub fn compact(&mut self, focus: Option<String>) {
        if self.book.active.is_none() {
            self.note("no conversation is open");
            return;
        }
        if self.active_failed() {
            self.note(
                "the conversation's process failed; open it again (Return on its row) to retry",
            );
            return;
        }
        self.parent_transcript();
        self.requests.push(Request::Compact(focus));
        self.note("compacting");
        self.touch();
    }

    /// One input from td-ui's window, the live pointer's or the physical
    /// keyboard's, as `input`; true when it chose Help → Keys, which the
    /// window answers by showing its key list. The control seam delivers
    /// through `input` alone, so its choice of the item shows nothing:
    /// only a choice made inside this call is reported.
    pub fn input_live(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> bool {
        self.keys_chosen = false;
        self.live = true;
        self.input(input, clipboard);
        self.live = false;
        std::mem::take(&mut self.keys_chosen)
    }

    /// One input, with its clipboard: td-ui's window's through
    /// `input_live`, or the control seam's. A card waiting is shown once
    /// it has made way for it.
    pub fn input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) {
        let ended = matches!(
            input,
            Input::Pointer {
                phase: PointerPhase::Release,
                ..
            } | Input::CancelPointer
                | Input::Focus(false)
        );
        self.handle(input, clipboard);
        if ended {
            self.made_way = false;
        }
        self.offer();
    }

    fn handle(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) {
        // Something modal came first: the keys are its, and the person has gone on.
        if self.chooser_coming() && self.modal() {
            self.folders_asked = None;
        }
        if self.chooser_coming() {
            match input {
                // The press that asked for it, held.
                Input::Key { repeat: true, .. } => return,
                // Backing out, which is nothing else's: not a turn's interrupt.
                Input::Key {
                    chord: "Escape", ..
                } => {
                    self.folders_asked = None;
                    self.touch();
                    return;
                }
                // Meant for the chooser, not for what is behind it: a Return
                // here would send the draft, and letters go to the composer.
                // The status row says what is going on.
                Input::Key { .. } => return,
                // Aimed at something in sight, so the person has gone on.
                Input::Context { .. }
                | Input::Pointer {
                    phase: PointerPhase::Press,
                    ..
                } => self.folders_asked = None,
                _ => {}
            }
        }
        // Focus follows the pointer in, so its gain is no reason to.
        if !matches!(input, Input::Hover(_) | Input::Resize(_) | Input::Focus(_)) {
            self.put_tip_away();
        }
        if let Input::Paste(text) = input {
            return self.pasted(text);
        }
        if let Input::PasteImage { bytes, .. } = input {
            return self.pasted_picture(bytes);
        }
        // The dialog's paste that the clipboard gave up on (a focus loss,
        // a failed transfer, the device going away) never comes; td-ui hands a paste over only
        // after it stops saying one is in flight. Only the window's own
        // clipboard can say so: the control seam's has none, and its
        // inputs never release the dialog's paste.
        if self.dialog_paste.is_some() && clipboard.available() && !clipboard.pasting() {
            self.dialog_paste = None;
        }
        if self.dialog.is_some() {
            return self.dialog_input(input, clipboard);
        }
        if self.template.is_some() {
            return self.template_input(input, clipboard);
        }
        if self.prompt.is_some() {
            return self.prompt_input(input, clipboard);
        }
        if self.picker.is_some() {
            return self.picker_input(input);
        }
        if self.notes.is_some() {
            return self.notes_input(input, clipboard);
        }
        if self.chooser.is_some() {
            return self.chooser_input(input);
        }
        if self.confirm.is_some() && !self.card_makes_way(&input) {
            return self.confirm_input(input);
        }
        if self.menu.is_open() && self.menu_input(&input) {
            return;
        }
        match input {
            Input::Key { chord, repeat } => self.key(chord, repeat, clipboard),
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                ..
            } => self.pointer(phase, x, y, extend, clipboard),
            Input::CancelPointer => self.cancel_pointer(),
            Input::Hover(_) => {}
            Input::Context { x, y } => self.context(x, y),
            Input::Wheel { rows, columns } => {
                let changed = match self.focus {
                    Focus::List => {
                        self.list.event(tree_table::Event::Scroll {
                            rows: rows as i64,
                            columns: columns as i64,
                        }) != tree_table::Outcome::Ignored
                    }
                    Focus::Composer => self.composer.scroll(rows, columns),
                    Focus::Transcript => {
                        self.transcript
                            .event(messages::Event::Wheel { rows }, clipboard)
                            != messages::Outcome::Ignored
                    }
                };
                if changed {
                    self.touch();
                }
            }
            Input::Resize(surface) => self.resize(surface),
            Input::Focus(focused) => {
                self.focused = focused;
                if !focused {
                    self.cancel_pointer();
                }
                self.apply_focus();
            }
            Input::Close => {}
            // Text was taken above, by `pasted`; no picture is asked for.
            Input::Paste(_) | Input::PasteImage { .. } => {}
        }
    }

    /// The clipboard's text, for whoever asked: the key dialog's paste is
    /// its own, and dropped once it has closed; while the dialog is open
    /// no other paste goes anywhere; otherwise the focused composer
    /// takes it.
    fn pasted(&mut self, text: &str) {
        if matches!(self.dialog_paste, Some(Asker::Prompt)) && self.prompt.is_some() {
            self.dialog_paste = None;
            let live = self.live;
            if let Some(prompt) = self.prompt.as_mut() {
                if !live {
                    prompt.drive();
                }
                let reply = prompt.paste(text);
                self.prompt_reply(reply);
            }
            return;
        }
        // Only to the dialog that asked: a paste the masked key dialog
        // asked for never reaches the template dialog's plain fields.
        match (
            self.dialog_paste.take(),
            self.dialog.as_mut(),
            self.template.as_mut(),
        ) {
            (Some(Asker::Key), Some(dialog), _) => {
                let reply = dialog.paste(text);
                return self.reply(reply);
            }
            (Some(Asker::Template), _, Some(template)) => {
                if !self.live {
                    template.drive();
                }
                let reply = template.paste(text);
                return self.template_reply(reply);
            }
            (Some(_), _, _) => {
                return self.note("the dialog closed before its paste came; it is dropped")
            }
            (None, _, _) => {}
        }
        if self.dialog.is_some() {
            return self.note("a paste that came while the key dialog was open is dropped");
        }
        if self.prompt.is_some() {
            return self.note("a paste that came while the prompt dialog was open and had not asked for one is dropped");
        }
        if self.template.is_some() {
            return self.note("a paste that came while the template dialog was open is dropped");
        }
        if self.picker.is_some() {
            return self.note("a paste that came while the picker was open is dropped");
        }
        if let Some(panel) = &self.notes {
            let name = panel.name();
            return self.note(format!(
                "a paste that came while the {name} was open is dropped"
            ));
        }
        if self.chooser.is_some() {
            return self.note("a paste that came while the directory chooser was open is dropped");
        }
        if self.confirm.is_some() {
            return self.note("a paste that came while the deletion question was open is dropped");
        }
        if self.focus == Focus::Composer {
            match self.composer.insert(text) {
                Ok(true) => self.touch(),
                Ok(false) => {}
                Err(e) => self.note(e),
            }
        }
    }

    /// The clipboard's picture, which only the composer asks for: checked,
    /// named in the composer's text by a label of its own, `[image 1]`,
    /// and held until the message goes. Deleting the label from the text
    /// leaves the picture out.
    fn pasted_picture(&mut self, bytes: &[u8]) {
        if self.modal() || self.focus != Focus::Composer {
            return self.note("a picture that came while the composer was not focused is dropped");
        }
        // Those whose labels the draft no longer names are let go first.
        self.attached = self.pictures_named(self.composer.text());
        if self.attached.len() >= crate::picture::MAX_PICTURES {
            return self.note(format!(
                "a message carries at most {} pictures",
                crate::picture::MAX_PICTURES
            ));
        }
        let label = format!("image {}", self.next_picture());
        // One past the bounds a provider takes, or a JPEG its EXIF says to
        // turn, is written anew.
        let (bytes, rewritten) = match crate::picture::must_rewrite(bytes) {
            Ok(false) => (std::borrow::Cow::Borrowed(bytes), None),
            Ok(true) => match crate::picture::shrink(bytes) {
                Ok((bytes, was)) => (std::borrow::Cow::Owned(bytes), Some(was)),
                Err(why) => return self.note(format!("the picture is not taken: {why}")),
            },
            Err(why) => return self.note(format!("the picture is not taken: {why}")),
        };
        let reference = match crate::picture::check(&bytes, &label) {
            Ok(reference) => reference,
            Err(why) => return self.note(format!("the picture is not taken: {why}")),
        };
        match self.composer.insert(&reference.stand_in()) {
            Ok(true) => {
                let said = format!(
                    "pasted {}: {}x{} {}, {:.1} MB",
                    reference.stand_in(),
                    reference.width,
                    reference.height,
                    if reference.mime == crate::picture::PNG {
                        "PNG"
                    } else {
                        "JPEG"
                    },
                    reference.bytes as f64 / 1e6
                );
                self.note(match rewritten {
                    Some(was) => format!("{said}, {was}"),
                    None => said,
                });
                self.attached.push((reference, Arc::from(&*bytes)));
                self.touch();
            }
            Ok(false) => self.note("the composer took no picture"),
            Err(e) => self.note(e),
        }
    }

    /// The number the next pasted picture's label takes: one past the
    /// highest held.
    fn next_picture(&self) -> u32 {
        self.attached
            .iter()
            .filter_map(|(r, _)| r.label.strip_prefix("image ")?.parse::<u32>().ok())
            .max()
            .map_or(1, |n| n.saturating_add(1))
    }

    /// The held pictures `text` names, in the order it names them.
    fn pictures_named(&self, text: &str) -> Vec<Attached> {
        let mut named: Vec<(usize, &Attached)> = self
            .attached
            .iter()
            .filter_map(|held| Some((text.find(&held.0.stand_in())?, held)))
            .collect();
        named.sort_by_key(|(at, _)| *at);
        named.into_iter().map(|(_, held)| held.clone()).collect()
    }

    /// A message that did not go, back in the composer with the pictures
    /// it carried, as `restore` puts its text back. A returned picture
    /// whose label one the draft holds already has is labelled anew, past
    /// every label held or returned, and the returned text says the new
    /// label, so neither picture stands for the other.
    pub fn give_back(&mut self, text: &str, pictures: Vec<Attached>, why: String) {
        if text.is_empty() && pictures.is_empty() {
            self.note(why);
            return;
        }
        self.attached = self.pictures_named(self.composer.text());
        let number = |r: &Reference| {
            r.label
                .strip_prefix("image ")
                .and_then(|n| n.parse::<u32>().ok())
        };
        let mut next = pictures
            .iter()
            .filter_map(|(r, _)| number(r))
            .max()
            .map_or(1, |n| n.saturating_add(1))
            .max(self.next_picture());
        let mut text = text.to_string();
        for (mut reference, bytes) in pictures {
            if self
                .attached
                .iter()
                .any(|(r, _)| r.label == reference.label)
            {
                let label = format!("image {next}");
                next = next.saturating_add(1);
                text = text.replace(&reference.stand_in(), &format!("[{label}]"));
                reference.label = label;
            }
            self.attached.push((reference, bytes));
        }
        self.restore(&text, why);
    }

    /// Whether what is shown is as of a far broker now out of reach.
    pub fn set_away(&mut self, away: Option<String>) {
        // What was asked of it has no answer coming.
        if let Some(why) = away.as_ref().filter(|_| self.folders_asked.is_some()) {
            self.folders_asked = None;
            if let Some(chooser) = self.chooser.as_mut() {
                chooser.answered(Err(why.clone()), None);
            }
        }
        self.away = away;
        self.touch();
    }

    #[cfg(test)]
    fn holding_folders(&self) -> bool {
        self.folders_asked.is_some()
    }

    /// Whether a row may open.
    pub fn opens(&self, id: &Id) -> bool {
        self.book.opens(id)
    }

    /// Whether the person is in the middle of something a new `App` would end;
    /// the prompt dialog goes across, to save on the link that came back.
    pub fn holding_input(&self) -> bool {
        (self.modal() && self.prompt.is_none())
            || self.menu.is_open()
            || self.capture.is_some()
            || self.chooser_coming()
    }

    /// What a window on a connection that failed and came back keeps of the one
    /// it replaces, which the far side does not have: what the person has typed
    /// and been told, where the keyboard was and how the list was shown. The rest
    /// it is told anew.
    pub fn take_over_from(&mut self, old: &mut App) {
        self.folded = std::mem::take(&mut old.folded);
        self.show_archived = old.show_archived;
        self.show_activity = old.show_activity;
        self.set_focus(old.focus());
        self.attached = std::mem::take(&mut old.attached);
        let text = old.composer.text().to_string();
        if let Err(e) = self.composer.append(&text) {
            logged!(
                "td-agent: {e}; a message could not be kept:
{text}"
            );
            self.note(format!(
                "a message could not be kept ({e}) and is on standard error"
            ));
        }
        std::mem::swap(&mut self.log, &mut old.log);
        self.chooser_start = old.chooser_start.take();
        self.prompt = old.prompt.take();
        self.prompt_asks = old.prompt_asks;
        self.dialog_paste = old.dialog_paste.take();
        self.apply_focus();
    }

    /// The split as the person left it, when the session has it to say.
    pub fn set_share(&mut self, share: Option<(u32, u32)>) {
        if let Ok(split) = split_at(share, self.surface) {
            self.split = split;
            self.place();
        }
    }

    /// Whether a row opened here is yet to be answered.
    pub(crate) fn opening(&self) -> bool {
        self.opening > 0
    }

    /// The session answered a row opened here, with what it now holds.
    pub(crate) fn opened(&mut self, book: Book) {
        self.opening = self.opening.saturating_sub(1);
        if !self.opening() {
            let shown = self.book.active().cloned();
            self.book = book;
            match self.book.active().cloned() {
                // One this window did not open: it has just attached.
                Some(id) if shown.as_ref() != Some(&id) => self.show_opened(&id),
                _ => self.refresh_list(),
            }
        }
    }

    /// A conversation's update that came while the session had yet to hear this
    /// window open another. It is not drawn; what it says is not lost.
    pub(crate) fn heard_of_left(&mut self, of: Option<&Id>, update: Update, now: u64) {
        if let Some(of) = of {
            self.background(of, &update, now);
        }
        match update {
            Update::Refused {
                text: Some(text),
                reason,
                ..
            } => self.restore(&text, format!("refused: {reason}")),
            Update::Refused {
                text: None, reason, ..
            }
            | Update::Up(Up::Refused { reason, .. }) => self.note(format!("refused: {reason}")),
            Update::Restarting { reason } => self.note(format!(
                "the conversation's process failed ({reason}); restarting it from its log"
            )),
            Update::Failed { reason } => self.note(format!(
                "the conversation's process failed ({reason}); open it again to retry"
            )),
            _ => {}
        }
    }

    /// A conversation's log, read again while the session had yet to hear this
    /// window open another: what it counts holds, though it is not drawn.
    pub(crate) fn replayed_of_left(&mut self, of: Option<&Id>, events: &[Event]) {
        if let Some(of) = of {
            self.processes.remove(of);
            for event in events {
                self.heard_process(of, event.seq, &event.kind);
            }
            self.relist();
        }
    }

    /// What conversation `id`'s log has said of its processes and sub-agents,
    /// told to a window that has not seen that log.
    pub(crate) fn counted(&mut self, id: &Id, events: &[Event], ended: &[u64]) {
        self.processes.remove(id);
        for event in events {
            self.heard_process(id, event.seq, &event.kind);
        }
        if let Some(known) = self.sub_agents.get_mut(id) {
            for call in ended {
                known.running.remove(call);
            }
        }
        self.relist();
    }

    /// The configuration's mode, for a workspace with none of its own.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.touch();
    }

    /// Shows a message with the pictures the session sent with it.
    pub(crate) fn with_pictures(
        &mut self,
        pictures: crate::view::Pictures,
        show: impl FnOnce(&mut Self),
    ) {
        self.pictures = pictures;
        show(self);
        self.pictures.clear();
    }

    /// A message's pictures as the transcript shows them: each decoded
    /// from where its conversation keeps it, or a line saying why not.
    fn show_pictures(
        &self,
        mut message: Message,
        pictures: &[Reference],
    ) -> Result<Message, messages::Error> {
        for reference in pictures {
            match self.load_picture(reference) {
                Ok(picture) => message = message.picture(picture, &reference.stand_in())?,
                Err(why) => {
                    message =
                        message.text(&format!("{} is not shown: {why}", reference.stand_in()))?
                }
            }
        }
        Ok(message)
    }

    fn load_picture(&self, reference: &Reference) -> Result<td_ui::picture::Picture, String> {
        let bytes = self
            .pictures
            .get(&reference.digest)
            .ok_or("no store to read it from")?
            .as_ref()
            .map_err(String::clone)?;
        // A JPEG decoded at the scale that shows it at most this wide.
        let (width, height, rgba) = crate::picture::decode(reference.mime, bytes, SHOWN_AXIS)?;
        td_ui::picture::Picture::new(width, height, rgba).map_err(|e| e.to_string())
    }

    fn cancel_pointer(&mut self) {
        match self.capture.take() {
            Some(Capture::Split(_)) => {
                let _ = self.split.event(split::Event::FocusLost);
            }
            Some(Capture::List) => {
                self.list.event(tree_table::Event::FocusLost);
            }
            Some(Capture::Transcript) => {
                self.transcript
                    .event(messages::Event::Cancel, &mut td_ui::window::NoClipboard);
            }
            Some(Capture::Composer) => {
                self.composer.event(PaneEvent::CancelPointer);
            }
            None => {}
        }
        // The Messages window holds no capture of the window's: its drag
        // is its own list's.
        if let Some(notes) = self.notes.as_mut() {
            notes.cancel();
        }
        self.apply_focus();
    }

    // --- the menu and the key dialog ---------------------------------

    /// Opens the File menu.
    fn open_menu(&mut self) {
        self.cancel_pointer();
        self.refresh_menu();
        match self.menu.open_bar(0) {
            Ok(()) => self.touch(),
            Err(e) => self.note(format!("the menu: {e}")),
        }
    }

    /// An input while the menu is open, which is the menu's: its keys,
    /// every other chord consumed, the pointer, the wheel over its panel,
    /// and a right press, a focus loss or a resize closing it. True when
    /// the input went no further; a resize and a focus change are the
    /// window's as well.
    fn menu_input(&mut self, input: &Input<'_>) -> bool {
        use td_ui::menus::Event;
        let event = match *input {
            Input::Key { chord, repeat } => menu::event(chord, repeat),
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                ..
            } => Event::Press { x, y },
            Input::Pointer {
                phase: PointerPhase::Move,
                x,
                y,
                ..
            } => Event::Move { x, y },
            Input::Pointer {
                phase: PointerPhase::Release,
                ..
            } => Event::Release,
            Input::Wheel { rows, .. } => match self.menu.panel(0) {
                Some(panel) => Event::Wheel {
                    x: panel.x,
                    y: panel.y,
                    rows,
                },
                None => Event::Other,
            },
            Input::Focus(false) => Event::FocusLost,
            // A right press dismisses it, as a press outside it does.
            Input::Context { .. } => Event::Key {
                key: td_ui::menus::Key::Dismiss,
                repeated: false,
            },
            // Under the open menu, nothing shows hover.
            Input::Hover(_) => return true,
            Input::Resize(_)
            | Input::Focus(true)
            | Input::Close
            | Input::Paste(_)
            | Input::PasteImage { .. }
            | Input::CancelPointer => return false,
        };
        self.menu_event(event);
        !matches!(input, Input::Focus(false))
    }

    fn menu_event(&mut self, event: td_ui::menus::Event) {
        use td_ui::menus::Outcome;
        match self.menu.event(Some(self.menu_revision), event) {
            Ok(Outcome::Activated(action)) => {
                self.touch();
                self.menu_action(action);
            }
            Ok(Outcome::Dismissed | Outcome::Stale) => {
                self.menu_row = None;
                self.menu_process = None;
                self.touch();
            }
            Ok(Outcome::Changed) => self.touch(),
            Ok(Outcome::Ignored | Outcome::Consumed) => {}
            Err(e) => {
                self.menu.dismiss();
                self.note(format!("the menu: {e}"));
            }
        }
    }

    /// What a menu item does: what its chord does, or what only the menu
    /// offers.
    fn menu_action(&mut self, action: menu::Action) {
        match action {
            menu::Action::New => self.new_conversation(),
            menu::Action::Messages => self.open_messages(),
            menu::Action::Workspace => self.open_workspace(),
            menu::Action::SetKey => self.open_key_dialog(),
            menu::Action::NewTemplate => self.open_new_template(None),
            menu::Action::EditTemplate => self.open_edit_picker(),
            menu::Action::Prompts => self.open_prompts(),
            menu::Action::Export => self.export_diagnostics(),
            menu::Action::Quit => self.requests.push(Request::Quit),
            menu::Action::Model => self.open_picker(),
            menu::Action::Delete => self.open_delete(),
            menu::Action::Compact => self.compact(None),
            menu::Action::DefaultModel => self.open_default_picker(),
            menu::Action::DesktopModel => self.open_desktop_picker(),
            menu::Action::Tasks => {
                self.desktop_tasks(Some(String::new()));
            }
            menu::Action::AutoMode => {
                if let (true, Some(id), Some(mode)) =
                    (self.live, self.book.active.clone(), self.workspace_mode())
                {
                    let mode = match mode {
                        Mode::Auto => Mode::Ask,
                        Mode::Ask => Mode::Auto,
                    };
                    self.requests.push(Request::SetMode {
                        conversation: id,
                        mode,
                    });
                }
            }
            menu::Action::AllowAll => {
                if let (true, Some(id), Some(on)) =
                    (self.live, self.book.active.clone(), self.all_allowed())
                {
                    self.requests.push(Request::SetAllAllowed {
                        conversation: id,
                        on: !on,
                    });
                }
            }
            menu::Action::Effort(level) => self.choose(self.wanted().0, Some(level.to_string())),
            menu::Action::Routing(mode) => self.route(mode),
            // The list is the window's: `input_live` reports the choice.
            menu::Action::Keys => self.keys_chosen = true,
            menu::Action::ShowArchived => self.toggle_archived(),
            menu::Action::ShowActivity => self.toggle_activity(),
            menu::Action::Stop => self.stop(),
            menu::Action::Archive => self.archive_row(true),
            menu::Action::Unarchive => self.archive_row(false),
            menu::Action::DeleteRow => {
                if let Some(id) = self.menu_row.take() {
                    self.ask_delete(id);
                }
            }
            menu::Action::ExportRow => {
                if let Some(id) = self.menu_row.take() {
                    self.requests.push(Request::ExportConversation(id));
                    self.touch();
                }
            }
            menu::Action::ShowOutput => {
                if let Some((id, number)) = self.menu_process.take() {
                    self.requests.push(Request::Output { id, number });
                }
            }
            menu::Action::KillProcess => {
                if let Some((id, number)) = self.menu_process.take() {
                    self.requests.push(Request::Kill { id, number });
                    self.note(format!("killing p{number}"));
                }
            }
        }
    }

    /// The list's process row `index`: its conversation and number.
    fn process_item(&self, index: usize) -> Option<(Id, u64)> {
        match self.items.get(&index) {
            Some(Item::Process(id, number)) => Some((id.clone(), *number)),
            _ => None,
        }
    }

    /// What conversation `id`'s event `seq`, `kind`, says of the rows
    /// under it: a background process started or ended, or a sub-agent
    /// started or its result heard.
    fn heard_process(&mut self, id: &Id, seq: u64, kind: &Kind) -> bool {
        match kind {
            Kind::Task {
                call,
                agent,
                prompt,
                ..
            } => {
                if !self.book.rows.iter().any(|row| &row.id == id) {
                    return false;
                }
                let known = self.sub_agents.entry(id.clone()).or_default();
                known
                    .starts
                    .entry(seq)
                    .or_insert_with(|| crate::store::task_start(seq, *call, agent, prompt));
                known.running.insert(*call);
                true
            }
            Kind::ToolResult { call, .. } => self
                .sub_agents
                .get_mut(id)
                .is_some_and(|known| known.running.remove(call)),
            Kind::Process {
                number, command, ..
            } => {
                let running = self.processes.entry(id.clone()).or_default();
                if !running.iter().any(|(n, _)| n == number) {
                    running.push((*number, command.clone()));
                }
                true
            }
            Kind::Ended { number, .. } => {
                if let Some(running) = self.processes.get_mut(id) {
                    running.retain(|(n, _)| n != number);
                    if running.is_empty() {
                        self.processes.remove(id);
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Opens background process `number`'s row menu at `x`, `y`: Show
    /// output, then Kill.
    fn open_process_menu(&mut self, id: Id, number: u64, x: i64, y: i64) {
        self.cancel_pointer();
        let revision = self.menu_revision.wrapping_add(1);
        let opened = menu::process(self.surface, revision)
            .and_then(|mut menu| menu.open_context(x, y).map(|()| menu));
        match opened {
            Ok(menu) => {
                self.menu = menu;
                self.menu_revision = revision;
                self.menu_row = None;
                self.menu_process = Some((id, number));
                self.touch();
            }
            Err(e) => self.note(format!("the process's menu: {e}")),
        }
    }

    /// Shows the output of conversation `id`'s background process
    /// `number` as the session read it, read-only, over no modal: its
    /// last `output::READ_BYTES`, each line made visible.
    pub fn show_output(
        &mut self,
        id: &Id,
        number: u64,
        read: Result<crate::output::Output, String>,
    ) {
        if self.modal() {
            return;
        }
        let read = match read {
            Ok(read) => read,
            Err(why) => return self.note(format!("p{number}'s output: {why}")),
        };
        let lines: Vec<String> = read.text.split('\n').map(crate::tools::visible).collect();
        // A list entry holds a bounded run of lines, each headed by them,
        // the range ahead of the first, so a long output scrolls entry by
        // entry.
        let range = format!(
            "bytes {} to {} of {} written{}",
            read.from,
            read.to,
            read.total,
            if read.start > 0 {
                format!(", the first {} dropped", read.start)
            } else {
                String::new()
            }
        );
        let mut entries = Vec::new();
        for (n, chunk) in lines.chunks(OUTPUT_LINES).enumerate() {
            let first = n * OUTPUT_LINES + 1;
            let lines = format!("lines {first} to {}", first + chunk.len() - 1);
            let header = match n {
                0 => format!("{range}; {lines}"),
                _ => lines,
            };
            entries.push((header, chunk.join("\n")));
        }
        let command = self
            .processes
            .get(id)
            .and_then(|running| running.iter().find(|(n, _)| *n == number))
            .map(|(_, command)| {
                let cut: String = command.chars().take(80).collect();
                format!(": {}", crate::tools::visible(&cut))
            })
            .unwrap_or_default();
        match crate::notes::Panel::output(
            self.surface,
            body(self.surface),
            id.clone(),
            format!("p{number} output{command}"),
            &entries,
        ) {
            Ok(panel) => {
                self.notes = Some(panel);
                self.apply_focus();
                self.touch();
            }
            Err(why) => self.note(why),
        }
    }

    pub fn show_tasks(&mut self, refresh: bool, entries: &[(String, String)]) {
        if entries.is_empty() {
            return;
        }
        let open = self.notes.as_ref().is_some_and(|p| p.name() == "Tasks");
        if refresh && !open {
            return;
        }
        if self.other_modal() || (self.notes.is_some() && !open) || self.menu.is_open() {
            if !refresh {
                if let Some((label, body)) = entries.first() {
                    let a = td_alloc::Alloc::UNLIMITED;
                    self.note(crate::workspace_slot::error_in(
                        &a,
                        format_args!("{label} {body}"),
                    ));
                }
            }
            return;
        }
        self.cancel_pointer();
        match crate::notes::Panel::tasks(self.surface, body(self.surface), entries) {
            Ok(panel) => {
                self.notes = Some(panel);
                self.apply_focus();
                self.touch();
            }
            Err(why) => self.note(why),
        }
    }
    /// The schedules, listed read-only over the open conversation as its
    /// process output is; with none open, said as notes.
    pub fn show_schedules(&mut self, entries: &[(String, String)]) {
        self.show_listing(
            entries,
            "there are no schedules",
            format!("{} schedules; /unschedule ID removes one", entries.len()),
        );
    }

    /// The person's commands, by name with their first lines (DESIGN.md
    /// §15).
    pub fn show_commands(&mut self, commands: &[(String, String)], more: usize) {
        let mut entries: Vec<(String, String)> = commands
            .iter()
            .map(|(name, first)| (format!("/{name}"), first.clone()))
            .collect();
        if more > 0 {
            entries.push((
                format!("{more} more"),
                "not listed; the first by name are".into(),
            ));
        }
        self.show_listing(
            &entries,
            "there are no commands: each is a file NAME.md in the commands directory beside td-agent's configuration",
            format!(
                "{} commands; /NAME ARGS sends one's text, ARGS in place of $ARGUMENTS",
                commands.len() + more
            ),
        );
    }

    /// The person's skills, by name with what each is for, and the ones
    /// refused with why (DESIGN.md §12).
    pub fn show_skills(&mut self, found: &crate::skills::Found) {
        let mut entries: Vec<(String, String)> = found
            .skills
            .iter()
            .map(|skill| {
                (
                    skill.name.clone(),
                    crate::tools::visible(&skill.description),
                )
            })
            .chain(
                found
                    .refused
                    .iter()
                    .map(|(name, why)| (name.clone(), format!("refused: {why}"))),
            )
            .collect();
        if found.more > 0 {
            entries.push((
                format!("{} more", found.more),
                "not offered; the first by name are".into(),
            ));
        }
        self.show_listing(
            &entries,
            "there are no skills: each is a directory NAME with a SKILL.md in the skills directory beside td-agent's configuration",
            format!(
                "{} skills, offered to every conversation by what each is for",
                found.skills.len() + found.more
            ),
        );
    }

    /// A listing over the open conversation, read-only, or as notes
    /// when none is open.
    fn show_listing(&mut self, entries: &[(String, String)], none: &str, title: String) {
        if entries.is_empty() {
            self.note(none);
            return;
        }
        let Some(id) = self.book.active.clone() else {
            for (header, _) in entries {
                self.note(header.clone());
            }
            return;
        };
        match crate::notes::Panel::output(self.surface, body(self.surface), id, title, entries) {
            Ok(panel) => {
                self.notes = Some(panel);
                self.apply_focus();
                self.touch();
            }
            Err(why) => self.note(why),
        }
    }

    /// Archives the row menu's conversation, or brings it back.
    fn archive_row(&mut self, archived: bool) {
        if let Some(id) = self.menu_row.take() {
            self.requests.push(Request::Archive { id, archived });
            self.touch();
        }
    }

    /// Message `index`, which came of a request, gets its Debug button.
    fn exchange(&mut self, request: u64, index: usize) {
        // The icon first, so a refusal leaves no button at all.
        if let Err(e) = self
            .transcript
            .set_action_icon(index, Some((DEBUG_ICON, DEBUG_TIP)))
        {
            return self.note(format!("the transcript refused a Debug button: {e}"));
        }
        if let Err(e) = self.transcript.set_action(index, Some(DEBUG)) {
            let _ = self.transcript.set_action_icon(index, None);
            return self.note(format!("the transcript refused a Debug button: {e}"));
        }
        self.exchanges.push((request, index));
    }

    /// Asks the window for what the request message `index` came of
    /// carried; a message that came of none says so.
    fn debug(&mut self, index: usize) {
        let request = self
            .exchanges
            .iter()
            .rev()
            .find(|(_, at)| *at == index)
            .map(|(request, _)| *request);
        match (request, self.book.active.clone()) {
            (Some(request), Some(id)) => {
                self.requests.push(Request::Debug { id, request });
                self.touch();
            }
            _ => self.note("that message came of no request to show"),
        }
    }

    /// What request `request` of conversation `id` carried, from the
    /// window, in the read-only panel output shows in; why not, said.
    pub fn show_debug(
        &mut self,
        id: &Id,
        request: u64,
        view: Result<Vec<(String, String)>, String>,
    ) {
        if self.modal() {
            return;
        }
        let entries = match view {
            Ok(entries) => entries,
            Err(why) => return self.note(format!("request {request}: {why}")),
        };
        match crate::notes::Panel::debug(
            self.surface,
            body(self.surface),
            id.clone(),
            format!("request {request}: what it and its reply carried, the key never shown"),
            &entries,
        ) {
            Ok(panel) => {
                self.notes = Some(panel);
                self.apply_focus();
                self.touch();
            }
            Err(why) => self.note(why),
        }
    }

    /// A right press: over a conversation's or a background process's
    /// row, that row's menu at the pointer; anywhere else, nothing.
    fn context(&mut self, x: i64, y: i64) {
        // An open modal or menu has taken the press before this.
        if self.modal() || self.menu.is_open() {
            return;
        }
        let Some(tree_table::Target::Row(index)) = self.list.target(x, y) else {
            return;
        };
        if let Some((id, number)) = self.process_item(index) {
            return self.open_process_menu(id, number, x, y);
        }
        if let Some(id) = self.conversation_at(index) {
            self.open_row_menu(id, x, y);
        }
    }

    /// Opens a row's menu under its row, as a right press there does:
    /// with the list focused, the selected row's, so the keyboard reaches
    /// an archived one; else the open conversation's. At the list's
    /// corner when the row is out of view.
    pub fn open_key_row_menu(&mut self) {
        if self.modal() {
            return;
        }
        let selected = match self.focus {
            Focus::List => self.list.selected().filter(|id| {
                !matches!(
                    self.items.get(id),
                    Some(Item::Group(_) | Item::SubAgent(..) | Item::Earlier(_))
                )
            }),
            _ => None,
        };
        let Some(index) = selected.or_else(|| self.shown_active()) else {
            return self.note("no conversation is open or selected");
        };
        let Some(regions) = self.regions else {
            return;
        };
        let under = self
            .list
            .model()
            .find(index)
            .and_then(|at| self.list.geometry()?.row(at))
            .map(|rect| (rect.x, rect.y.saturating_add(i64::from(rect.height))));
        let (x, y) = under.unwrap_or((regions.list.x, regions.list.y));
        if let Some((id, number)) = self.process_item(index) {
            return self.open_process_menu(id, number, x, y);
        }
        let Some(id) = self.conversation_at(index) else {
            return;
        };
        self.open_row_menu(id, x, y);
    }

    /// Opens conversation `id`'s row menu at `x`, `y`, in the menu's
    /// controller: Archive, or Unarchive, then Delete….
    fn open_row_menu(&mut self, id: Id, x: i64, y: i64) {
        let Some(archived) = self
            .book
            .rows
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.archived)
        else {
            return;
        };
        self.cancel_pointer();
        let revision = self.menu_revision.wrapping_add(1);
        let opened = menu::row(self.surface, archived, revision)
            .and_then(|mut row| row.open_context(x, y).map(|()| row));
        match opened {
            Ok(row) => {
                self.menu = row;
                self.menu_revision = revision;
                self.menu_row = Some(id);
                self.touch();
            }
            Err(e) => self.note(format!("the row's menu: {e}")),
        }
    }

    /// Builds the menu again, closed, from the state of the moment and at
    /// a new revision: the open conversation's effort is checked, and its
    /// items are off with no conversation open.
    fn refresh_menu(&mut self) {
        if self.menu.is_open() {
            return;
        }
        let revision = self.menu_revision.wrapping_add(1);
        let model = self.model();
        let state = menu::State {
            open: self.book.active.is_some(),
            workspace: self.repositories().is_some(),
            effort: self.effort(),
            routing: self.routing(),
            reasoning: self.reasoning(model),
            show_archived: self.show_archived,
            show_activity: self.show_activity,
            running: self.running(),
            auto: self.workspace_mode().map(|mode| mode == Mode::Auto),
            all_allowed: self.all_allowed(),
        };
        match menu::menu(self.surface, state, revision) {
            Ok(menu) => {
                self.menu = menu;
                self.menu_revision = revision;
                self.menu_row = None;
                self.menu_process = None;
            }
            Err(e) => self.note(format!("the menu: {e}")),
        }
    }

    /// The choice the next one starts from: the last asked for, else the
    /// one logged.
    fn wanted(&self) -> (Option<String>, Option<String>) {
        self.asked
            .back()
            .cloned()
            .unwrap_or_else(|| self.choice.clone())
    }

    /// Asks for the open conversation's routing to be `mode`.
    fn route(&mut self, mode: &str) {
        if self.book.active.is_none() {
            return self.note("no conversation is open to choose for");
        }
        let routing = Some(mode.to_string());
        self.routing_asked = Some(routing.clone());
        self.requests.push(Request::Route { routing });
        self.touch();
    }

    /// Asks for the open conversation's model and effort to be these.
    fn choose(&mut self, model: Option<String>, effort: Option<String>) {
        if self.book.active.is_none() {
            return self.note("no conversation is open to choose for");
        }
        self.asked.push_back((model.clone(), effort.clone()));
        self.requests.push(Request::Choose { model, effort });
        self.touch();
    }

    /// Opens the model picker for the open conversation, modal over the
    /// window's body.
    pub fn open_picker(&mut self) {
        if self.modal() {
            return;
        }
        if self.book.active.is_none() {
            return self.note("no conversation is open to choose a model for");
        }
        let wanted = self.wanted().0;
        let current = wanted.unwrap_or_else(|| self.model().to_string());
        let opened = Picker::open(
            self.surface,
            body(self.surface),
            crate::picker::TITLE,
            &self.offers,
            &current,
        );
        self.show_picker(opened, Picking::Model);
    }

    pub fn open_desktop_picker(&mut self) {
        if self.modal() {
            return;
        }
        let current = if self.desktop_model.is_empty() {
            &self.default_model
        } else {
            &self.desktop_model
        };
        let opened = Picker::desktop(self.surface, body(self.surface), &self.offers, current);
        self.show_picker(opened, Picking::Desktop);
    }

    /// Opens the model picker for the default model, which a conversation
    /// with no model of its own uses (DESIGN.md §4).
    pub fn open_default_picker(&mut self) {
        if self.modal() {
            return;
        }
        let opened = Picker::open(
            self.surface,
            body(self.surface),
            crate::picker::DEFAULT_TITLE,
            &self.offers,
            &self.default_model,
        );
        self.show_picker(opened, Picking::Default);
    }

    /// Starts a new conversation, as `C-n` and File → New conversation…
    /// do: through the template chooser (DESIGN.md §7), Empty selected,
    /// or, when no workspace can be made, at once with none.
    pub fn new_conversation(&mut self) {
        if self.modal() {
            return;
        }
        if self.no_workspaces.is_some() {
            self.requests.push(Request::New);
            return self.touch();
        }
        let unconfined = [
            (
                crate::config::DIAGNOSE.to_string(),
                "runs as you".to_string(),
            ),
            (
                crate::config::DIRECTORY_UNCONFINED.to_string(),
                "folder, no jail".to_string(),
            ),
        ];
        if let Some(why) = &self.jailless {
            let note = format!(
                "there is no jail ({}), so a workspace is unconfined: its tools run with everything you have",
                crate::tools::visible(why)
            );
            let opened = Picker::templates(self.surface, body(self.surface), &unconfined, &note);
            return self.show_picker(opened, Picking::Template);
        }
        let mut rows = vec![
            (crate::config::EMPTY.to_string(), "scratch".to_string()),
            (crate::config::DIRECTORY.to_string(), "folder".to_string()),
        ];
        rows.extend(self.templates.iter().map(|(name, repos)| {
            let meta = self
                .networks
                .sandbox_for(&crate::workspace::Workspace::Template(name.clone()))
                .map(|sandbox| format!("sandbox {sandbox}"))
                .unwrap_or_else(|| {
                    if *repos {
                        "repositories".into()
                    } else {
                        "scratch".into()
                    }
                });
            (name.clone(), meta)
        }));
        rows.extend(unconfined);
        rows.push((
            crate::config::NEW_TEMPLATE.to_string(),
            "make one".to_string(),
        ));
        let note = if self.templates.iter().any(|(_, repos)| *repos) {
            "a repository template's worktrees are checked out in the background; a remote not yet admitted is asked about first"
        } else {
            "Empty is a private scratch directory; Directory\u{2026} is a folder of yours"
        };
        let opened = Picker::templates(self.surface, body(self.surface), &rows, note);
        self.show_picker(opened, Picking::Template);
    }

    /// Whether a modal is open: the picker, the Messages window, the
    /// chooser, the key, template or prompt dialog, or the question.
    fn modal(&self) -> bool {
        self.notes.is_some() || self.other_modal()
    }
    fn other_modal(&self) -> bool {
        self.picker.is_some()
            || self.chooser.is_some()
            || self.dialog.is_some()
            || self.template.is_some()
            || self.prompt.is_some()
            || self.confirm.is_some()
    }

    /// Opens the Messages window, as `C-S-m` and File → Messages… do:
    /// every note kept, whole and with its time, and none unread after.
    pub fn open_messages(&mut self) {
        if self.modal() {
            return;
        }
        self.cancel_pointer();
        self.menu.dismiss();
        match crate::notes::Panel::open(self.surface, body(self.surface), &self.log) {
            Ok(panel) => {
                self.notes = Some(panel);
                self.log.read();
                self.apply_focus();
                self.touch();
            }
            Err(why) => self.note(why),
        }
    }

    /// Asks for the open conversation's workspace card, as `C-S-w` and
    /// Conversation → Workspace card… do: the session reads what it
    /// shows and answers through `show_workspace`.
    pub fn open_workspace(&mut self) {
        if self.modal() {
            return;
        }
        let Some((id, _)) = self.repositories() else {
            return self.note("the open conversation has no repository workspace, so no card");
        };
        let id = id.clone();
        self.cancel_pointer();
        self.menu.dismiss();
        self.requests.push(Request::Workspace(id));
    }

    /// Shows conversation `id`'s workspace card from `record`, as the
    /// session read it: only while it is the open conversation, and over
    /// no modal. It is what was read then, opened again to read again.
    pub fn show_workspace(&mut self, id: &Id, record: &crate::card::Record) {
        let Some((open, repositories)) = self.repositories() else {
            return;
        };
        if open != id || self.modal() {
            return;
        }
        let (title, entries, trust) = (
            crate::card::title(repositories),
            crate::card::entries(repositories, record),
            crate::card::trust(repositories, record),
        );
        match crate::notes::Panel::card(
            self.surface,
            body(self.surface),
            id.clone(),
            title,
            &entries,
        ) {
            Ok(panel) => {
                self.notes = Some(panel);
                self.card_trust = trust.map(|trust| (id.clone(), trust));
                self.apply_focus();
                self.touch();
            }
            Err(why) => self.note(why),
        }
    }

    /// Shows conversation `id`'s workspace card again from `record`,
    /// once its trust mark changed: only while it is the card open.
    pub fn reshow_workspace(&mut self, id: &Id, record: &crate::card::Record) {
        let open = self.workspace_card().is_some()
            && self
                .card_trust
                .as_ref()
                .is_some_and(|(shown, _)| shown == id);
        // Replaced in place: a card waiting is offered only once it is
        // closed, not in between.
        if open {
            self.notes = None;
            self.card_trust = None;
            self.show_workspace(id, record);
            if self.notes.is_none() {
                self.close_messages();
            }
        }
    }

    /// The workspace card's chord, from the person's own keyboard only:
    /// trust the instructions it shows, or take the trust back.
    fn trust_card(&mut self) {
        if !self.live {
            return;
        }
        let Some((conversation, trust)) = self.card_trust.clone() else {
            return self.note("there are no project instructions on this card to trust");
        };
        let digest = match trust {
            crate::card::Trust::Trusted => None,
            crate::card::Trust::Untrusted(digest) => Some(digest),
        };
        self.requests.push(Request::Trust {
            conversation,
            digest,
        });
    }

    fn close_messages(&mut self) {
        self.notes = None;
        self.card_trust = None;
        self.apply_focus();
        self.touch();
        self.offer();
    }

    /// An input while the Messages window is open, which is its own, as
    /// the picker's are.
    fn notes_input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) {
        if self.notes.as_ref().is_some_and(|p| p.name() == "Tasks")
            && matches!(
                input,
                Input::Key {
                    chord: "r" | "R",
                    repeat: false
                }
            )
        {
            self.desktop_tasks(None);
            return;
        }
        match input {
            Input::Resize(surface) => return self.resize(surface),
            Input::Focus(focused) => {
                self.focused = focused;
                if !focused {
                    self.cancel_pointer();
                }
                return self.apply_focus();
            }
            _ => {}
        }
        if let Input::Key {
            chord: crate::card::TRUST,
            repeat: false,
        } = input
        {
            if self.workspace_card().is_some() {
                return self.trust_card();
            }
        }
        let clock = self.clock;
        let Some(notes) = self.notes.as_mut() else {
            return;
        };
        match notes.input(&input, clipboard, clock) {
            crate::notes::Reply::Stay(changed) => {
                if changed {
                    self.touch();
                }
            }
            crate::notes::Reply::Closed => self.close_messages(),
            crate::notes::Reply::Refused(why) => self.note(format!("copy: {why}")),
        }
    }

    /// Asks for the directory chooser, as the template chooser's Directory…
    /// does: modal over the window's body once the broker answers, on the
    /// folder it last chose from, else the broker's home directory.
    fn open_chooser(&mut self) {
        self.open_chooser_for(false);
    }

    /// `open_chooser`, for an unconfined workspace's folder when
    /// `unconfined` says so (DESIGN.md §8).
    fn open_chooser_for(&mut self, unconfined: bool) {
        if self.modal() {
            return;
        }
        if let Some(why) = self.no_workspaces.clone() {
            return self.note(why);
        }
        self.chooser_unconfined = unconfined;
        self.cancel_pointer();
        self.menu.dismiss();
        let start = self.chooser_start.iter().cloned().collect();
        self.ask_folders(start, true, None);
    }

    /// Asks the broker to list folders for the chooser; what is asked already,
    /// by a held key say, is not asked again.
    fn ask_folders(&mut self, candidates: Vec<PathBuf>, or_home: bool, from: Option<String>) {
        if self.folders_asked.as_ref() == Some(&candidates) {
            return;
        }
        self.folders_asked = Some(candidates.clone());
        self.touch();
        self.requests.push(Request::ListFolders {
            candidates,
            or_home,
            from,
        });
    }

    /// Whether the chooser has been asked for and the broker is yet to say:
    /// a card waits behind this as it would behind the chooser, rather than
    /// open first and leave Directory… undone.
    pub(crate) fn chooser_coming(&self) -> bool {
        self.chooser.is_none() && self.folders_asked.is_some()
    }

    /// What the broker says of the folders last asked for, it may be from a
    /// far machine: the chooser opens on them, or goes to them, or says why
    /// not. An answer to anything else, a folder since left or a chooser the
    /// person has gone on from, is dropped, as it is over another modal.
    pub fn folders(&mut self, answer: crate::chooser::FoldersAnswer) {
        if self.folders_asked.as_ref() != Some(&answer.asked) {
            return;
        }
        self.folders_asked = None;
        let crate::chooser::FoldersAnswer { from, read, .. } = answer;
        if let Some(chooser) = self.chooser.as_mut() {
            chooser.answered(read, from.as_deref());
            return self.touch();
        }
        if self.modal() {
            return;
        }
        let opened = read.and_then(|folders| {
            Chooser::open(self.surface, body(self.surface), &folders, from.as_deref())
        });
        match opened {
            Ok(chooser) => {
                self.chooser = Some(chooser);
                self.apply_focus();
                self.touch();
            }
            Err(e) => {
                let e = crate::tools::visible(&e);
                self.note(format!("the directory chooser: {e}"));
                self.offer();
            }
        }
    }

    fn close_chooser(&mut self) {
        self.chooser = None;
        self.folders_asked = None;
        self.apply_focus();
        self.touch();
        self.offer();
    }

    /// An input while the chooser is open, which is the chooser's, as the
    /// picker's are.
    fn chooser_input(&mut self, input: Input<'_>) {
        match input {
            Input::Resize(surface) => return self.resize(surface),
            Input::Focus(focused) => {
                self.focused = focused;
                if !focused {
                    self.cancel_pointer();
                }
                return self.apply_focus();
            }
            _ => {}
        }
        // What it shows is about to be replaced, and a key means what is coming:
        // Control+Return here would choose the folder being left.
        if self.folders_asked.is_some()
            && !matches!(
                input,
                Input::Key {
                    chord: "Escape",
                    ..
                } | Input::Wheel { .. }
                    | Input::Hover(_)
                    | Input::CancelPointer
                    | Input::Pointer {
                        phase: PointerPhase::Move | PointerPhase::Release,
                        ..
                    }
            )
        {
            return;
        }
        let Some(chooser) = self.chooser.as_mut() else {
            return;
        };
        match chooser.input(&input) {
            crate::chooser::Reply::Stay(changed) => {
                if changed {
                    self.touch();
                }
            }
            crate::chooser::Reply::Closed => self.close_chooser(),
            crate::chooser::Reply::List { folder, from } => {
                chooser.reading(&folder);
                self.ask_folders(vec![folder], false, from);
            }
            crate::chooser::Reply::Chosen(folder) => {
                self.chooser_start = folder.parent().map(std::path::Path::to_path_buf);
                if std::mem::take(&mut self.chooser_unconfined) {
                    // Straight on to its card, before a waiting one.
                    self.chooser = None;
                    self.folders_asked = None;
                    self.apply_focus();
                    self.touch();
                    self.ask_unconfine(Some(folder));
                    if self.confirm.is_none() {
                        self.offer();
                    }
                } else {
                    self.close_chooser();
                    self.requests.push(Request::NewIn(folder, false));
                }
            }
        }
    }

    fn show_picker(&mut self, opened: Result<Picker, String>, picking: Picking) {
        if self.modal() {
            return;
        }
        self.cancel_pointer();
        self.menu.dismiss();
        match opened {
            Ok(picker) => {
                self.picker = Some(picker);
                self.picking = picking;
                self.apply_focus();
                self.touch();
            }
            Err(e) => self.note(e),
        }
    }

    fn close_picker(&mut self) {
        self.picker = None;
        self.picking = Picking::Model;
        self.apply_focus();
        self.touch();
        self.offer();
    }

    /// An input while the picker is open, which is the picker's: every
    /// key and the pointer. A resize and the window's focus are the
    /// window's too.
    fn picker_input(&mut self, input: Input<'_>) {
        match input {
            Input::Resize(surface) => return self.resize(surface),
            Input::Focus(focused) => {
                self.focused = focused;
                if !focused {
                    self.cancel_pointer();
                }
                return self.apply_focus();
            }
            _ => {}
        }
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        match picker.input(&input) {
            crate::picker::Reply::Stay(changed) => {
                if changed {
                    self.touch();
                }
            }
            crate::picker::Reply::Closed => self.close_picker(),
            crate::picker::Reply::Chosen(name) => {
                let picking = self.picking;
                let onward = [
                    crate::config::DIRECTORY,
                    crate::config::NEW_TEMPLATE,
                    crate::config::DIAGNOSE,
                    crate::config::DIRECTORY_UNCONFINED,
                ];
                if picking == Picking::Edit
                    || picking == Picking::Prompt
                    || (picking == Picking::Template && onward.contains(&name.as_str()))
                {
                    self.picker = None;
                    self.picking = Picking::Model;
                    // Focus back where it was, should the chooser not open.
                    self.apply_focus();
                    self.touch();
                } else {
                    self.close_picker();
                }
                match picking {
                    Picking::Desktop | Picking::Default => {
                        let request = if picking == Picking::Desktop {
                            Request::SetDesktop(name)
                        } else {
                            Request::SetDefault(name)
                        };
                        self.requests.push(request);
                        self.touch();
                    }
                    Picking::Model => self.choose(Some(name), self.wanted().1),
                    Picking::Template if name == crate::config::EMPTY => {
                        self.requests.push(Request::NewScratch(false));
                        self.touch();
                    }
                    // Its card first: running without the jail is the
                    // person's decision, made knowing what it gives.
                    Picking::Template if name == crate::config::DIAGNOSE => {
                        self.ask_unconfine(None);
                        if self.confirm.is_none() {
                            self.offer();
                        }
                    }
                    Picking::Template if name == crate::config::DIRECTORY_UNCONFINED => {
                        self.open_chooser_for(true);
                        self.offer();
                    }
                    // Straight on to the folder chooser: a card that waited
                    // behind the picker waits behind the chooser too, and
                    // while it is coming, unless it was not asked for.
                    Picking::Template if name == crate::config::DIRECTORY => {
                        self.open_chooser();
                        self.offer();
                    }
                    // Straight on to the template dialog, as Directory… goes
                    // to the chooser.
                    Picking::Template if name == crate::config::NEW_TEMPLATE => {
                        self.open_new_template(None);
                        if self.template.is_none() {
                            self.offer();
                        }
                    }
                    Picking::Template => {
                        self.requests.push(Request::NewFrom(name));
                        self.touch();
                    }
                    // Straight on to the dialog, as an edited template goes.
                    Picking::Prompt => {
                        self.open_prompt(&name);
                        if self.prompt.is_none() {
                            self.offer();
                        }
                    }
                    // Straight on to the dialog, as New template… goes.
                    Picking::Edit => {
                        let found = self
                            .saved_templates
                            .iter()
                            .find(|t| t.name == name)
                            .cloned();
                        match found {
                            Some(template) => self.edit_template(template),
                            None => self
                                .note(format!("no template made in the window is named {name:?}")),
                        }
                        if self.template.is_none() {
                            self.offer();
                        }
                    }
                }
            }
        }
    }

    /// Asks whether to delete the open conversation, as Conversation →
    /// Delete conversation… does: modal over the window's body, `Cancel`
    /// first.
    pub fn open_delete(&mut self) {
        if self.modal() {
            return;
        }
        let Some(id) = self.book.active.clone() else {
            return self.note("no conversation is open to delete");
        };
        self.ask_delete(id);
    }

    /// Asks whether to make an unconfined workspace (DESIGN.md §8), a
    /// scratch one or in `folder`: its `Run without the jail` starts it.
    fn ask_unconfine(&mut self, folder: Option<PathBuf>) {
        if self.modal() {
            return;
        }
        self.cancel_pointer();
        self.menu.dismiss();
        self.confirm_revision = self.confirm_revision.wrapping_add(1);
        match Confirm::unconfine(
            self.surface,
            body(self.surface),
            folder,
            self.confirm_revision,
        ) {
            Ok(confirm) => {
                self.confirm = Some(confirm);
                self.card_shown = Some(Instant::now());
                self.apply_focus();
                self.touch();
            }
            Err(e) => self.note(e),
        }
    }

    /// Asks whether to delete conversation `id`, open or not, as its row
    /// menu's Delete… does.
    fn ask_delete(&mut self, id: Id) {
        if self.modal() {
            return;
        }
        let Some(row) = self.book.rows.iter().find(|r| r.id == id) else {
            return;
        };
        let (title, workspace) = (row.title.clone(), row.workspace.clone());
        self.cancel_pointer();
        self.menu.dismiss();
        self.confirm_revision = self.confirm_revision.wrapping_add(1);
        match Confirm::open(
            self.surface,
            body(self.surface),
            id,
            &title,
            workspace.as_ref(),
            self.confirm_revision,
        ) {
            Ok(confirm) => {
                self.confirm = Some(confirm);
                self.apply_focus();
                self.touch();
            }
            Err(e) => self.note(e),
        }
    }

    /// Closes the question or card; a card waiting is shown next.
    fn close_confirm(&mut self) {
        self.confirm = None;
        self.apply_focus();
        self.touch();
        self.offer();
    }

    /// A tool's card holds its own conversation, not the window: `F10`, or a
    /// press on the menu bar or the list, sets it aside as the window losing the
    /// keyboard does, undecided, and it comes back when nothing else is in the way.
    /// The card that comes back settles again, so what was meant for the menu
    /// decides nothing.
    fn card_makes_way(&mut self, input: &Input<'_>) -> bool {
        let Some(confirm) = self.confirm.as_ref() else {
            return false;
        };
        if !matches!(
            confirm.purpose(),
            confirm::Purpose::Approve { .. } | confirm::Purpose::Resume { .. }
        ) {
            return false;
        }
        let through = match *input {
            Input::Key { chord, repeat } => chord == menu::OPEN && !repeat,
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                ..
            } => {
                !confirm.contains(x, y)
                    && (menu::bar(self.surface).rect().contains(x, y)
                        || self.regions.is_some_and(|r| r.list.contains(x, y)))
            }
            _ => false,
        };
        if through {
            self.made_way = matches!(input, Input::Pointer { .. });
            self.confirm = None;
            self.apply_focus();
            self.touch();
        }
        through
    }

    /// An input while the question is open, which is the question's: every
    /// key and the pointer. A resize and the window's focus are the
    /// window's too.
    fn confirm_input(&mut self, input: Input<'_>) {
        match input {
            Input::Resize(surface) => return self.resize(surface),
            Input::Focus(focused) => {
                self.focused = focused;
                if !focused {
                    self.cancel_pointer();
                    // td-ui's question is closed when the window loses
                    // the keyboard: nothing is deleted, and a card is
                    // set aside, to be shown again when it comes back.
                    let closed = self.confirm.as_mut().and_then(|c| {
                        matches!(
                            c.input(&input),
                            confirm::Reply::Closed | confirm::Reply::SetAside
                        )
                        .then(|| c.purpose().clone())
                    });
                    if let Some(purpose) = closed {
                        self.confirm = None;
                        // An admission card is asked again when the
                        // keyboard comes back, as a tool's card is.
                        if let confirm::Purpose::Admit { template, remotes } = purpose {
                            self.admission = Some((template, remotes));
                        }
                        self.touch();
                    }
                }
                return self.apply_focus();
            }
            _ => {}
        }
        let Some(confirm) = self.confirm.as_mut() else {
            return;
        };
        let purpose = confirm.purpose().clone();
        // A card just shown takes no key or press yet: one meant for
        // what was there before is not a decision.
        let settling = matches!(
            purpose,
            confirm::Purpose::Approve { .. }
                | confirm::Purpose::Admit { .. }
                | confirm::Purpose::Remove(_)
                | confirm::Purpose::Resume { .. }
                | confirm::Purpose::Unconfine(_)
        ) && self
            .card_shown
            .is_some_and(|shown| shown.elapsed() < self.settle);
        if settling
            && matches!(
                input,
                Input::Key { .. }
                    | Input::Pointer {
                        phase: PointerPhase::Press,
                        ..
                    }
            )
        {
            // Settled only once nothing has come for that long.
            self.card_shown = Some(Instant::now());
            return;
        }
        match confirm.input(&input) {
            confirm::Reply::Stay(changed) => {
                if changed {
                    self.touch();
                }
            }
            confirm::Reply::SetAside => self.close_confirm(),
            // Cancel, or Escape, refuses a card's call.
            confirm::Reply::Closed => {
                match purpose {
                    confirm::Purpose::Approve { conversation, call } => {
                        self.decide(conversation, call, None)
                    }
                    confirm::Purpose::Admit { template, .. } => self.note(format!(
                        "no conversation from template {template:?}: its remotes were not admitted"
                    )),
                    confirm::Purpose::Delete(_) | confirm::Purpose::Unconfine(_) => {}
                    confirm::Purpose::Remove(id) => self.answer_removal(id, false),
                    confirm::Purpose::Resume { conversation, turn } => {
                        self.resume(conversation, turn, crate::protocol::Resumed::Stop)
                    }
                }
                self.close_confirm();
            }
            confirm::Reply::Confirmed(confirm::Purpose::Remove(id), _) => {
                self.answer_removal(id, true);
                self.close_confirm();
            }
            confirm::Reply::Confirmed(confirm::Purpose::Delete(id), _) => {
                self.close_confirm();
                self.requests.push(Request::Delete(id));
            }
            confirm::Reply::Confirmed(confirm::Purpose::Unconfine(folder), _) => {
                self.close_confirm();
                self.requests.push(match folder {
                    None => Request::NewScratch(true),
                    Some(folder) => Request::NewIn(folder, true),
                });
            }
            confirm::Reply::Confirmed(confirm::Purpose::Approve { conversation, call }, act) => {
                self.decide(conversation, call, Some(act));
                self.close_confirm();
            }
            confirm::Reply::Confirmed(confirm::Purpose::Resume { conversation, turn }, act) => {
                // Nothing unforeseen is taken for a paid answer.
                let choice = match act {
                    confirm::Act::Confirm => crate::protocol::Resumed::Compact,
                    confirm::Act::Resend => crate::protocol::Resumed::Resend,
                    _ => crate::protocol::Resumed::Stop,
                };
                self.resume(conversation, turn, choice);
                self.close_confirm();
            }
            confirm::Reply::Confirmed(confirm::Purpose::Admit { template, remotes }, _) => {
                self.close_confirm();
                self.requests.push(Request::Admit { template, remotes });
            }
        }
    }

    /// The human's answer to conversation `id`'s loss card, sent and the
    /// card forgotten.
    fn answer_removal(&mut self, id: Id, remove: bool) {
        self.removals.retain(|(of, _, _, _)| of != &id);
        self.refresh_list();
        self.requests.push(Request::Remove { id, remove });
    }

    /// Asks whether `remotes`, which template `template` names and no
    /// admission covers, are admitted (DESIGN.md §7): a card, modal, its
    /// `Admit` making the workspace (`Request::Admit`). With something
    /// else modal, or no room for it, nothing is made and that is said.
    pub fn ask_admission(&mut self, template: String, remotes: Vec<String>) {
        // The latest choice is the one asked; one set aside is dropped.
        self.admission = None;
        if self.modal() {
            return self.note(format!(
                "no conversation from template {template:?}: its remotes are not admitted, and another question is open"
            ));
        }
        self.cancel_pointer();
        self.menu.dismiss();
        self.press = None;
        self.confirm_revision = self.confirm_revision.wrapping_add(1);
        let named = format!("no conversation from template {template:?}");
        match Confirm::admit(
            self.surface,
            body(self.surface),
            template,
            remotes,
            self.confirm_revision,
        ) {
            Ok(confirm) => {
                self.confirm = Some(confirm);
                self.card_shown = Some(Instant::now());
                self.apply_focus();
                self.touch();
            }
            Err(e) => self.note(format!("{named}: {e}")),
        }
    }

    /// Asks for the diagnostics archive, as File → Export diagnostics does.
    pub fn export_diagnostics(&mut self) {
        self.requests.push(Request::Export);
        self.touch();
    }

    /// Opens the key dialog, modal over the window.
    pub fn open_key_dialog(&mut self) {
        if self.dialog.is_some() || self.template.is_some() || self.prompt.is_some() {
            return;
        }
        let Some(path) = self.key_path.clone() else {
            return self.note(
                "there is nowhere to store a key: neither XDG_CONFIG_HOME nor HOME is an absolute path",
            );
        };
        self.cancel_pointer();
        self.menu.dismiss();
        self.press = None;
        match KeyDialog::open(self.surface, &path) {
            Ok(dialog) => {
                // One modal at a time: the dialog replaces the picker, the
                // Messages window, the chooser and the question.
                self.picker = None;
                self.notes = None;
                self.card_trust = None;
                self.chooser = None;
                self.folders_asked = None;
                self.confirm = None;
                self.dialog = Some(dialog);
                self.apply_focus();
            }
            Err(e) => self.note(e),
        }
    }

    /// Opens the template dialog for a new template, as File → New
    /// template… and the chooser's row do, its remote `remote` when the
    /// folder chooser found a repository (DESIGN.md §7).
    pub fn open_new_template(&mut self, remote: Option<&str>) {
        if self.modal() {
            return self.note(match remote {
                Some(remote) => format!(
                    "File \u{2192} New template\u{2026} makes a template of {remote} once what is open closes"
                ),
                None => "the template dialog opens once what is open closes".into(),
            });
        }
        let opened = TemplateDialog::new_template(self.surface, remote);
        self.show_template(opened);
    }

    /// Lists the templates made in the window, as File → Edit template…
    /// does: the one chosen opens in the template dialog.
    pub fn open_edit_picker(&mut self) {
        if self.modal() {
            return;
        }
        if self.saved_templates.is_empty() {
            return self.note(
                "no template has been made in the window; File \u{2192} New template\u{2026} makes one",
            );
        }
        let rows: Vec<(String, String)> = self
            .saved_templates
            .iter()
            .map(|template| {
                let kind = template
                    .sandbox
                    .as_ref()
                    .map(|sandbox| format!("sandbox {sandbox}"))
                    .unwrap_or_else(|| {
                        if template.repos.is_empty() {
                            "scratch".into()
                        } else {
                            "repositories".into()
                        }
                    });
                (template.name.clone(), kind)
            })
            .collect();
        let opened = Picker::templates(
            self.surface,
            body(self.surface),
            &rows,
            "a template made in the window, to edit or remove; the configuration's are edited there",
        );
        self.show_picker(opened, Picking::Edit);
    }

    /// Opens `template`, made in the window, in the template dialog.
    pub fn edit_template(&mut self, template: crate::config::Template) {
        if self.modal() {
            return self.note("the template dialog opens once what is open closes");
        }
        let opened = TemplateDialog::edit(self.surface, template);
        self.show_template(opened);
    }

    fn show_template(&mut self, opened: Result<TemplateDialog, String>) {
        if self.modal() {
            return;
        }
        self.cancel_pointer();
        self.menu.dismiss();
        self.press = None;
        match opened {
            Ok(template) => {
                self.template = Some(template);
                self.apply_focus();
                self.touch();
            }
            Err(e) => self.note(e),
        }
    }

    fn close_template(&mut self) {
        self.template = None;
        self.apply_focus();
        self.offer();
        self.touch();
    }

    fn template_reply(&mut self, reply: TemplateReply) {
        match reply {
            TemplateReply::Stay(true) => self.touch(),
            TemplateReply::Stay(false) => {}
            TemplateReply::Closed => self.close_template(),
            TemplateReply::Save {
                template,
                replacing,
            } => {
                // Only the person makes, changes or renames a template, so
                // only the person gives a name its network (DESIGN.md §7,
                // §11): saved by the window's own keyboard or pointer, from
                // a dialog nothing else gave input to.
                if !self.live || self.template.as_ref().is_some_and(TemplateDialog::driven) {
                    return self.template_refused(
                        "this dialog took input from the control seam, which saves no template; close it, and make or edit the template at the window's own keyboard or pointer".into(),
                    );
                }
                self.requests.push(Request::SaveTemplate {
                    template,
                    replacing,
                });
                self.touch();
            }
            TemplateReply::Remove(name) => {
                self.requests.push(Request::RemoveTemplate(name));
                self.touch();
            }
        }
    }

    /// The template is kept, or removed, as `said` says: the dialog
    /// closes.
    pub fn template_saved(&mut self, said: String) {
        self.close_template();
        self.note(said);
    }

    /// The template is refused: the dialog stays, saying why.
    pub fn template_refused(&mut self, why: String) {
        match self.template.as_mut() {
            Some(template) => {
                template.refused(why);
                self.touch();
            }
            None => self.note(why),
        }
    }

    /// An input while the template dialog is open, which is the
    /// dialog's, as the key dialog's are.
    fn template_input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) {
        let Some(template) = self.template.as_mut() else {
            return;
        };
        if !self.live {
            template.drive();
        }
        let reply = match input {
            Input::Key { chord, repeat } => {
                self.press = None;
                let idle = !clipboard.pasting();
                let reply = template.key(chord, repeat, clipboard);
                if idle && clipboard.pasting() {
                    self.dialog_paste = Some(Asker::Template);
                }
                reply
            }
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                ..
            } => template.pointer(phase, x, y, extend),
            Input::Paste(_) | Input::PasteImage { .. } => return,
            Input::CancelPointer => {
                template.cancel_pointer();
                TemplateReply::Stay(true)
            }
            Input::Focus(focused) => {
                if !focused {
                    template.focus_lost();
                }
                self.focused = focused;
                self.apply_focus();
                TemplateReply::Stay(true)
            }
            Input::Resize(surface) => {
                self.resize(surface);
                return;
            }
            Input::Wheel { .. } | Input::Hover(_) | Input::Context { .. } | Input::Close => {
                TemplateReply::Stay(false)
            }
        };
        self.template_reply(reply);
    }

    /// Closes the key dialog, its entry cleared first.
    fn close_dialog(&mut self) {
        if let Some(mut dialog) = self.dialog.take() {
            dialog.close();
        }
        self.apply_focus();
        self.offer();
    }

    fn reply(&mut self, reply: Reply) {
        match reply {
            Reply::Stay(true) => self.touch(),
            Reply::Stay(false) => {}
            Reply::Closed => self.close_dialog(),
            Reply::Save { secret, replace } => {
                self.requests.push(Request::SaveKey { secret, replace });
                self.touch();
            }
        }
    }

    /// The chooser File → Prompts… opens: each prompt, and whether it is the
    /// person's own.
    /// The chooser's rows: each prompt and what it is.
    fn prompt_rows(&self) -> Vec<(String, String)> {
        self.prompts
            .iter()
            .map(|entry| {
                let meta = match (&entry.trouble, entry.custom) {
                    (Some(_), _) => "cannot be used",
                    (None, true) => "yours",
                    (None, false) => "shipped",
                };
                (entry.name.title().to_string(), meta.to_string())
            })
            .collect()
    }

    fn open_prompts(&mut self) {
        let rows = self.prompt_rows();
        let opened = Picker::prompts(self.surface, body(self.surface), &rows);
        self.show_picker(opened, Picking::Prompt);
        // A file may have moved on since it was last told.
        self.requests.push(Request::ListPrompts);
    }

    /// The dialog on the prompt the chooser calls `title`.
    fn open_prompt(&mut self, title: &str) {
        let Some(entry) = self.prompts.iter().find(|e| e.name.title() == title) else {
            return self.note(format!("no prompt is called {title}"));
        };
        match PromptDialog::open(self.surface, entry) {
            Ok(prompt) => {
                self.cancel_pointer();
                self.prompt = Some(prompt);
                self.apply_focus();
            }
            Err(why) => self.note(why),
        }
    }

    fn close_prompt(&mut self) {
        self.prompt = None;
        // A paste still on its way is this dialog's, no later one's.
        if matches!(self.dialog_paste, Some(Asker::Prompt)) {
            self.dialog_paste = None;
        }
        self.apply_focus();
    }

    /// Save `ask` is in force, as `said` says: the dialog waiting for that
    /// closes, and one opened since is no business of this answer.
    pub fn prompt_saved(&mut self, ask: u64, said: String) {
        if self
            .prompt
            .as_ref()
            .is_some_and(|prompt| prompt.waiting_for(ask))
        {
            self.close_prompt();
        }
        self.note(said);
        self.offer();
    }

    /// Save `ask` could not be kept: the dialog waiting for that stays with what
    /// was typed, saying why.
    pub fn prompt_refused(&mut self, ask: u64, why: String) {
        match self
            .prompt
            .as_mut()
            .filter(|prompt| prompt.waiting_for(ask))
        {
            Some(prompt) => {
                prompt.refused(why);
                self.touch();
            }
            None => self.note(why),
        }
    }

    /// The link ended, so no answer is coming to a dialog that waits for one: it
    /// takes input again, with what was typed.
    pub fn prompt_link_lost(&mut self, why: String) {
        if let Some(prompt) = self.prompt.as_mut().filter(|prompt| prompt.waiting()) {
            prompt.refused(why);
            self.touch();
        }
    }

    /// The prompts as the broker now holds them.
    pub fn set_prompts(&mut self, prompts: Vec<crate::prompts::Entry>) {
        let before = self.prompt_rows();
        self.prompts = prompts;
        let rows = self.prompt_rows();
        // The chooser asked when it opened; a filter being typed or a row moved
        // to is left alone.
        let shown = matches!(self.picking, Picking::Prompt)
            && self.picker.as_ref().is_some_and(|picker| {
                picker.query().is_empty()
                    && picker.selected() == before.first().map(|(name, _)| name.as_str())
            });
        if shown && rows != before {
            if let Ok(picker) = Picker::prompts(self.surface, body(self.surface), &rows) {
                self.picker = Some(picker);
                self.apply_focus();
                self.touch();
            }
        }
    }

    fn prompt_reply(&mut self, reply: PromptReply) {
        match reply {
            PromptReply::Stay(true) => self.touch(),
            PromptReply::Stay(false) => {}
            PromptReply::Closed => {
                self.close_prompt();
                self.offer();
            }
            PromptReply::Save { name, from, text } => {
                // What the classifier judges by, so the person's alone: saved by
                // the window's own keyboard or pointer, from a dialog nothing
                // else gave input to.
                if !self.live || self.prompt.as_ref().is_some_and(PromptDialog::driven) {
                    if let Some(prompt) = self.prompt.as_mut() {
                        prompt.refused(
                            "this dialog took input from the control seam, which saves no prompt"
                                .to_string(),
                        );
                    }
                    return self.touch();
                }
                self.prompt_asks += 1;
                let ask = self.prompt_asks;
                self.requests.push(Request::SetPrompt {
                    ask,
                    name,
                    from,
                    text,
                });
                if let Some(prompt) = self.prompt.as_mut() {
                    prompt.wait(ask);
                }
                self.touch();
            }
        }
    }

    /// An input while the prompt dialog is open, which is the dialog's: every
    /// key, the pointer, the wheel and the paste it asked for. A resize and the
    /// window's focus are the window's too.
    fn prompt_input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) {
        let live = self.live;
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        if !live {
            prompt.drive();
        }
        let reply = match input {
            Input::Key { chord, repeat } => {
                self.press = None;
                let idle = !clipboard.pasting();
                let reply = prompt.key(chord, repeat, clipboard);
                if idle && clipboard.pasting() {
                    self.dialog_paste = Some(Asker::Prompt);
                }
                reply
            }
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                ..
            } => prompt.pointer(phase, x, y, extend),
            Input::Wheel { rows, columns } => PromptReply::Stay(prompt.scroll(rows, columns)),
            Input::CancelPointer => {
                prompt.cancel_pointer();
                PromptReply::Stay(true)
            }
            Input::Focus(focused) => {
                if !focused {
                    prompt.cancel_pointer();
                }
                self.focused = focused;
                self.apply_focus();
                PromptReply::Stay(true)
            }
            Input::Resize(surface) => return self.resize(surface),
            Input::Paste(_)
            | Input::PasteImage { .. }
            | Input::Hover(_)
            | Input::Context { .. }
            | Input::Close => PromptReply::Stay(false),
        };
        self.prompt_reply(reply);
    }

    /// An input while the key dialog is open, which is the dialog's: every
    /// key, the pointer, and the paste it asked for. A resize and the
    /// window's focus are the window's too.
    fn dialog_input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let reply = match input {
            Input::Key { chord, repeat } => {
                self.press = None;
                let idle = !clipboard.pasting();
                let reply = dialog.key(chord, repeat, clipboard);
                // This key asked the clipboard for its text.
                if idle && clipboard.pasting() {
                    self.dialog_paste = Some(Asker::Key);
                }
                reply
            }
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                ..
            } => {
                if phase == PointerPhase::Press {
                    self.press = Some((x, y));
                }
                dialog.pointer(phase, x, y, extend)
            }
            // Text was taken first, by `input`; no picture is asked for.
            Input::Paste(_) | Input::PasteImage { .. } => return,
            Input::CancelPointer => {
                dialog.cancel_pointer();
                Reply::Stay(true)
            }
            Input::Focus(focused) => {
                if !focused {
                    dialog.focus_lost();
                }
                self.focused = focused;
                self.apply_focus();
                Reply::Stay(true)
            }
            Input::Resize(surface) => {
                self.resize(surface);
                return;
            }
            // A close never comes here: the window quits on it first.
            Input::Wheel { .. } | Input::Hover(_) | Input::Context { .. } | Input::Close => {
                Reply::Stay(false)
            }
        };
        self.reply(reply);
    }

    /// The key is stored at `path`: the dialog closes, cleared, and the
    /// status row stops asking for one.
    pub fn key_saved(&mut self, path: &str) {
        self.close_dialog();
        self.keyed = true;
        self.note(format!(
            "the key is stored in {path}; every conversation uses it from now on"
        ));
    }

    /// A key is stored already: the dialog asks whether to replace it.
    pub fn key_exists(&mut self) {
        let press = self.press;
        if let Some(dialog) = self.dialog.as_mut() {
            dialog.ask_replace(press);
            self.touch();
        }
    }

    /// The key was not stored, for the reason given, which the dialog
    /// shows; it stays open with its text.
    pub fn key_refused(&mut self, why: String) {
        match self.dialog.as_mut() {
            Some(dialog) => {
                dialog.refused(why);
                self.touch();
            }
            None => self.note(why),
        }
    }

    /// The key list's sections: the window's chords, from the driven
    /// table, then the focused widget's keys and the other widgets'.
    pub fn key_list(&self) -> Vec<Section> {
        let window = Section {
            title: "Global",
            rows: crate::control::BINDINGS
                .iter()
                .filter_map(|binding| {
                    Some(keys::Row {
                        keys: binding.chord?,
                        what: binding.help,
                    })
                })
                .collect(),
        };
        let mut widgets = vec![
            (Focus::List, Section::new("Conversation list", LIST_KEYS)),
            (
                Focus::Transcript,
                Section::new("Transcript", TRANSCRIPT_KEYS),
            ),
            (Focus::Composer, Section::new("Composer", COMPOSER_KEYS)),
        ];
        // Stable: the focused widget's first, the others in order.
        widgets.sort_by_key(|(focus, _)| *focus != self.focus);
        std::iter::once(window)
            .chain(widgets.into_iter().map(|(_, section)| section))
            .collect()
    }

    /// A key, by its chord: the window's own first, then the focused
    /// widget's.
    pub fn key(&mut self, chord: &str, repeat: bool, clipboard: &mut dyn Clipboard) {
        self.put_tip_away();
        // An open dialog, picker or menu has every key.
        if self.dialog.is_some() {
            return self.dialog_input(Input::Key { chord, repeat }, clipboard);
        }
        if self.template.is_some() {
            return self.template_input(Input::Key { chord, repeat }, clipboard);
        }
        if self.prompt.is_some() {
            return self.prompt_input(Input::Key { chord, repeat }, clipboard);
        }
        if self.picker.is_some() {
            return self.picker_input(Input::Key { chord, repeat });
        }
        if self.notes.is_some() {
            return self.notes_input(Input::Key { chord, repeat }, clipboard);
        }
        if self.chooser.is_some() {
            return self.chooser_input(Input::Key { chord, repeat });
        }
        if self.confirm.is_some() && !self.card_makes_way(&Input::Key { chord, repeat }) {
            return self.confirm_input(Input::Key { chord, repeat });
        }
        if self.menu.is_open() {
            return self.menu_event(menu::event(chord, repeat));
        }
        match chord {
            menu::OPEN if !repeat => return self.open_menu(),
            menu::ROW_MENU if !repeat => return self.open_key_row_menu(),

            "C-n" if !repeat => return self.new_conversation(),
            "C-S-m" if !repeat => return self.open_messages(),
            crate::card::CHORD if !repeat => return self.open_workspace(),
            "C-t" if !repeat => {
                if self.todo.is_empty() {
                    self.note("the conversation has no todo list");
                } else {
                    self.todo_open = !self.todo_open;
                    self.place();
                }
                return;
            }
            "C-S-t" if !repeat => {
                if !self.todo.is_empty() {
                    self.requests.push(Request::ClearTodo);
                }
                return;
            }
            "C-S-p" if !repeat => {
                let paused = self
                    .book
                    .active
                    .as_ref()
                    .and_then(|id| self.book.rows.iter().find(|r| &r.id == id))
                    .map(|r| r.paused);
                if let Some(paused) = paused {
                    self.requests.push(Request::Pause(!paused));
                    self.note(if paused { "resuming" } else { "pausing" });
                }
                return;
            }
            "C-PageUp" => return self.switch(-1),
            "C-PageDown" => return self.switch(1),
            "C-Up" => return self.jump_to_yours(true),
            "C-Down" => return self.jump_to_yours(false),
            "C-Return" if !repeat => return self.send(),
            "C-r" if !repeat => {
                if self.meter.retry {
                    self.meter.retry = false;
                    self.parent_transcript();
                    self.requests.push(Request::Retry);
                    self.touch();
                }
                return;
            }
            // While a turn runs, Escape is the window's; else the
            // focused widget's.
            "Escape" if !repeat && self.running() => return self.stop(),

            "F6" => {
                let next = match self.focus {
                    Focus::List => Focus::Transcript,
                    Focus::Transcript => Focus::Composer,
                    Focus::Composer => Focus::List,
                };
                return self.set_focus(next);
            }
            "S-F6" => {
                let next = match self.focus {
                    Focus::List => Focus::Composer,
                    Focus::Transcript => Focus::List,
                    Focus::Composer => Focus::Transcript,
                };
                return self.set_focus(next);
            }
            _ => {}
        }
        match self.focus {
            Focus::List => {
                let key = match chord {
                    "Up" => tree_table::Key::Up,
                    "Down" => tree_table::Key::Down,
                    "PageUp" => tree_table::Key::PageUp,
                    "PageDown" => tree_table::Key::PageDown,
                    "Home" => tree_table::Key::First,
                    "End" => tree_table::Key::Last,
                    "Left" => tree_table::Key::Left,
                    "Right" => tree_table::Key::Right,
                    "Return" => tree_table::Key::Activate,
                    _ => return,
                };
                match self.list.event(tree_table::Event::Key {
                    key,
                    repeated: repeat,
                }) {
                    tree_table::Outcome::Activate(index) => self.activate(index),
                    tree_table::Outcome::Disclosure { id, expanded } => self.fold(id, expanded),
                    tree_table::Outcome::Ignored => {}
                    _ => self.touch(),
                }
            }
            Focus::Transcript => {
                // Once a press: each reads the conversation's whole log.
                if chord == DEBUG_CHORD {
                    if let Some(index) = self.transcript.focused_message().filter(|_| !repeat) {
                        self.debug(index);
                    }
                    return;
                }
                if let Some(key) = messages::Key::from_chord(chord) {
                    match self
                        .transcript
                        .event(messages::Event::Key { key, repeat }, clipboard)
                    {
                        messages::Outcome::Ignored | messages::Outcome::Consumed => {}
                        messages::Outcome::Refused(why) => self.note(format!("copy: {why}")),
                        _ => self.touch(),
                    }
                }
            }
            Focus::Composer => match chord {
                // Return sends, as a chat's composer does; a held one
                // sends once and types nothing.
                "Return" => {
                    if !repeat {
                        self.send();
                    }
                }
                "S-Return" => {
                    if self.composer.chord("Return") {
                        self.touch();
                    }
                }
                "C-c" | "C-Insert" | "C-x" if !repeat => {
                    let Some(snapshot) = self.composer.selection() else {
                        return;
                    };
                    match clipboard.copy(snapshot.text()) {
                        Ok(()) if chord == "C-x" => {
                            self.composer.event(PaneEvent::Cut(snapshot));
                            self.touch();
                        }
                        Ok(()) => {}
                        Err(why) => self.note(format!("copy: {why}")),
                    }
                }
                "C-v" | "S-Insert" if !repeat => {
                    // A picture the selection offers comes before its
                    // text: a screenshot tool offers the picture alone, a
                    // browser's copied image the picture and a link.
                    let asked = if clipboard.has_image() {
                        clipboard.paste_image()
                    } else {
                        clipboard.paste()
                    };
                    if let Err(why) = asked {
                        self.note(format!("paste: {why}"));
                    }
                }
                _ => {
                    if self.composer.chord(chord) {
                        self.touch();
                    }
                }
            },
        }
    }

    fn pointer(
        &mut self,
        phase: PointerPhase,
        x: i64,
        y: i64,
        extend: bool,
        clipboard: &mut dyn Clipboard,
    ) {
        let Some(regions) = self.regions else {
            return;
        };
        let capture = match phase {
            PointerPhase::Press => {
                if menu::bar(self.surface).rect().contains(x, y) {
                    self.refresh_menu();
                    self.menu_event(td_ui::menus::Event::Press { x, y });
                    return;
                }
                let share = self.split.share();
                if self.split.event(split::Event::Press { x, y }) != Ok(split::Outcome::Ignored) {
                    self.capture = Some(Capture::Split(share));
                    self.touch();
                    return;
                }
                let target = if regions.list.contains(x, y) {
                    Some((Capture::List, Focus::List))
                } else if regions.transcript.contains(x, y) {
                    Some((Capture::Transcript, Focus::Transcript))
                } else if regions.composer.contains(x, y) {
                    Some((Capture::Composer, Focus::Composer))
                } else {
                    None
                };
                let Some((capture, focus)) = target else {
                    return;
                };
                self.capture = Some(capture);
                if self.focus != focus {
                    self.set_focus(focus);
                }
                capture
            }
            _ => match self.capture {
                Some(capture) => capture,
                None => return,
            },
        };
        if phase == PointerPhase::Release {
            self.capture = None;
        }
        match capture {
            Capture::Split(before) => {
                let event = match phase {
                    PointerPhase::Move => split::Event::Move { x, y },
                    _ => split::Event::Release { x, y },
                };
                if self.split.event(event) == Ok(split::Outcome::Changed) {
                    self.place();
                }
                if phase == PointerPhase::Release && self.split.share() != before {
                    let (first, total) = self.split.share().parts();
                    self.requests.push(Request::SaveShare(first, total));
                }
            }
            Capture::List => {
                let event = match phase {
                    PointerPhase::Press => tree_table::Event::Press { x, y },
                    PointerPhase::Move => tree_table::Event::Move { x, y },
                    PointerPhase::Release => tree_table::Event::Release { x, y },
                };
                let before = self.list.selected();
                match self.list.event(event) {
                    // A process row is chosen by a press, and its output
                    // shown by a press once it is: a double press does.
                    tree_table::Outcome::Selected(index)
                        if self.process_item(index).is_some() && before != Some(index) =>
                    {
                        self.touch()
                    }
                    tree_table::Outcome::Disclosure { id, expanded } => self.fold(id, expanded),
                    tree_table::Outcome::Selected(index) | tree_table::Outcome::Activate(index) => {
                        self.activate(index)
                    }
                    tree_table::Outcome::Ignored => {}
                    _ => self.touch(),
                }
            }
            Capture::Transcript => {
                let event = match phase {
                    PointerPhase::Press => messages::Event::Press {
                        x,
                        y,
                        extend,
                        at_ms: self.clock,
                    },
                    PointerPhase::Move => messages::Event::Move { x, y },
                    PointerPhase::Release => messages::Event::Release {
                        x,
                        y,
                        at_ms: self.clock,
                    },
                };
                match self.transcript.event(event, clipboard) {
                    messages::Outcome::Ignored | messages::Outcome::Consumed => {}
                    messages::Outcome::Refused(why) => self.note(format!("copy: {why}")),
                    messages::Outcome::Action(index) => self.debug(index),
                    messages::Outcome::Link {
                        message,
                        section,
                        link,
                    } => self.follow(message, section, link),
                    _ => self.touch(),
                }
            }
            Capture::Composer => {
                if self.composer.pointer(phase, x, y, extend) {
                    self.touch();
                }
            }
        }
    }

    // --- drawing ----------------------------------------------------

    /// The list has one column; labels are prepared outside painting.
    fn cell(&self, index: usize, column: usize) -> Cell<'_> {
        if column != 0 {
            return Cell::empty();
        }
        self.item_labels
            .get(&index)
            .and_then(|(label, lead)| {
                let cell = Cell::new(label).ok()?;
                Some(match lead {
                    Some(lead) => cell.with_lead(*lead),
                    None => cell,
                })
            })
            .unwrap_or_else(Cell::empty)
    }

    /// The queued messages, then the todo list, a line to an item, over
    /// the chrome.
    fn emit_todo(&self, rect: Rect, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let Some(clip) = rect.intersection(damage) else {
            return;
        };
        let s = self.surface.scale.value();
        sink(Draw {
            clip,
            primitive: Primitive::Fill {
                rect,
                color: CHROME,
            },
        });
        // The question first, then the queued messages: an open todo
        // list cut off at the strip's bound loses its last items, not
        // them.
        for (at, line) in self
            .question_lines()
            .into_iter()
            .chain(self.queued_lines())
            .chain(self.todo_lines())
            .enumerate()
        {
            raster::text_run(
                self.surface.scale,
                line.chars(),
                (
                    rect.x + (CELL_WIDTH * s) as i64,
                    rect.y + ((at * ROW + 4) * s) as i64,
                ),
                rect,
                GlyphStyle::regular(INK, CHROME),
                damage,
                sink,
            );
        }
    }

    fn emit_status(&self, rect: Rect, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let Some(clip) = rect.intersection(damage) else {
            return;
        };
        let s = self.surface.scale.value();
        sink(Draw {
            clip,
            primitive: Primitive::Fill {
                rect,
                color: CHROME,
            },
        });
        sink(Draw {
            clip,
            primitive: Primitive::Fill {
                rect: Rect {
                    height: (s as u32).min(rect.height),
                    ..rect
                },
                color: BORDER,
            },
        });
        let cells = (rect.width as usize / (CELL_WIDTH * s)).saturating_sub(2);
        let parts = self.status_fitted_parts(cells);
        if cells > 0 && parts.is_empty() {
            let warning = Segment {
                label: "",
                value: "status unavailable",
                emphasis: Emphasis::Alert,
                end: false,
                meter: None,
            };
            td_ui::chrome::segments(rect, self.surface.scale, &[warning], damage, sink);
            return;
        }
        let segments: Vec<Segment<'_>> = parts.iter().map(StatusPart::segment).collect();
        td_ui::chrome::segments(rect, self.surface.scale, &segments, damage, sink);
    }
}

impl Composition for App {
    fn surface(&self) -> Surface {
        self.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let bounds = self.surface.bounds();
        let Some(damage) = damage.intersection(bounds) else {
            return;
        };
        sink(Draw {
            clip: damage,
            primitive: Primitive::Fill {
                rect: bounds,
                color: PAPER,
            },
        });
        let Some(regions) = self.regions else {
            // Too small for the split: say so rather than draw over itself,
            // and still draw a modal that is open, which has the keys.
            raster::text_run(
                self.surface.scale,
                "window too small".chars(),
                (0, 0),
                bounds,
                GlyphStyle::regular(INK, PAPER),
                damage,
                sink,
            );
            return self.emit_modals(damage, sink);
        };
        self.split.emit(damage, sink);
        self.list.emit(
            None,
            damage,
            &mut |index, column| self.cell(index, column),
            sink,
        );
        self.transcript.emit(damage, sink);
        self.emit_todo(regions.todo, damage, sink);
        let well = Well::new(regions.composer, self.surface.scale);
        well.emit(self.shows_focus(Focus::Composer), damage, sink);
        if let Some(clip) = well.inner().intersection(damage) {
            self.composer.emit(Some(COMPOSER_HINT), clip, sink);
        }
        self.emit_status(regions.status, damage, sink);
        menu::bar(self.surface).emit(damage, sink);
        self.menu.emit(damage, sink);
        self.emit_modals(damage, sink);
        self.emit_tip(regions.transcript, damage, sink);
    }

    fn picture(&self, id: u64, with: &mut dyn FnMut(&td_ui::picture::Fitted)) {
        self.transcript
            .picture(&crate::picture::IMAGE_RESERVATIONS, id, with)
    }
}

impl App {
    /// The tooltip of the transcript's button the pointer rests on, over
    /// everything, inside the transcript's region.
    fn emit_tip(&self, region: Rect, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        if !self.tip_shown || self.modal() || self.menu.is_open() {
            return;
        }
        // Only the button its delay ran for: another under the pointer
        // waits for the next tick to start its own.
        let Some(tip) = self
            .transcript
            .tip()
            .filter(|tip| Some((tip.message, tip.target)) == self.tip_target)
        else {
            return;
        };
        // A link's target with its host first, cut to what the region
        // holds, so where it leads shows however long it is.
        let link;
        let text = if matches!(tip.target, Target::Link { .. }) {
            let cell = CELL_WIDTH * self.surface.scale.value();
            let room = (region.width as usize / cell.max(1))
                .saturating_sub(2)
                .min(td_ui::chrome::TOOLTIP_CHARS);
            link = crate::markdown::tip(tip.text, room);
            link.as_str()
        } else {
            tip.text
        };
        if let Some(tooltip) = td_ui::chrome::Tooltip::place(self.surface, text, tip.rect, region) {
            tooltip.emit(text, damage, sink);
        }
    }

    /// The modals over everything else, the one with the keys last.
    fn emit_modals(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        if let Some(picker) = &self.picker {
            picker.emit(damage, sink);
        }
        if let Some(chooser) = &self.chooser {
            chooser.emit(damage, sink);
        }
        if let Some(notes) = &self.notes {
            notes.emit(damage, sink);
        }
        if let Some(confirm) = &self.confirm {
            confirm.emit(damage, sink);
        }
        if let Some(dialog) = &self.dialog {
            dialog.emit(self.focused, damage, sink);
        }
        if let Some(prompt) = &self.prompt {
            prompt.emit(damage, sink);
        }
        if let Some(template) = &self.template {
            template.emit(self.focused, damage, sink);
        }
    }
}

/// Where the split goes: the surface under the menu bar.
fn body(surface: Surface) -> Rect {
    let bounds = surface.bounds();
    let bar = ((ROW * surface.scale.value()) as u32).min(bounds.height);
    if bar == bounds.height {
        return bounds;
    }
    Rect {
        y: bounds.y + i64::from(bar),
        height: bounds.height - bar,
        ..bounds
    }
}

#[cfg(test)]
pub mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::view::View;
    use std::path::Path;
    use td_ui::raster::Scale;
    use td_ui::window::NoClipboard;

    pub fn id(n: u8) -> Id {
        Id::parse(&format!("{n:032x}")).unwrap()
    }

    fn row(n: u8, activity: u64) -> Row {
        Row {
            id: id(n),
            title: format!("title {n}"),
            activity,
            state: RowState::Closed,
            paused: false,
            workspace: None,
            unconfined: false,
            desktop: false,
            archived: false,
        }
    }

    pub fn app() -> App {
        let surface = Surface::new(1024, 640, Scale::default()).unwrap();
        let mut app = App::new(surface, None, Mode::Auto).unwrap();
        app.set_models("m/default", vec![("m/default".into(), 200_000)]);
        app.set_offers(Vec::new(), "medium");
        app.set_rows(vec![row(2, 50), row(1, 100), row(3, 90)]);
        app.set_active(id(1));
        app
    }

    /// The status row's line in at most `cells` cells, as
    /// `status_fitted_parts` fits it.
    fn status_fitted(app: &App, cells: usize) -> String {
        let items: Vec<String> = app
            .status_fitted_parts(cells)
            .iter()
            .map(StatusPart::line)
            .collect();
        items.join(" | ")
    }

    fn key(app: &mut App, chord: &str) {
        app.key(chord, false, &mut NoClipboard);
    }

    /// The broker's part: what the app has asked of folders, read and told
    /// to it as the session would. What else it asked stays asked.
    fn answer_folders(app: &mut App) {
        for request in app.take_requests() {
            match request {
                Request::ListFolders {
                    candidates,
                    or_home,
                    from,
                } => {
                    let home = std::env::var_os("HOME").map(PathBuf::from);
                    app.apply(View::Folders(crate::chooser::FoldersAnswer {
                        read: crate::chooser::first_readable(&candidates, or_home, home),
                        asked: candidates,
                        from,
                    }));
                }
                other => app.requests.push(other),
            }
        }
    }

    fn text(app: &App) -> String {
        td_ui::driven::text(app).unwrap().2
    }

    fn user(seq: u64, text: &str) -> Update {
        Update::Up(Up::Event(Event {
            seq,
            time: 0,
            kind: Kind::User {
                pictures: Vec::new(),
                delivery: String::new(),
                text: text.into(),
            },
        }))
    }

    #[test]
    fn the_key_list_is_the_driven_table_then_the_focused_widget_first() {
        let mut app = app();
        let sections = app.key_list();
        let titles: Vec<&str> = sections.iter().map(|s| s.title).collect();
        assert_eq!(
            titles,
            ["Global", "Composer", "Conversation list", "Transcript"]
        );
        // Every chord the driven table binds, in its order and words; the
        // chordless menu items, `set-key` and `model`, are no key.
        let chorded: Vec<keys::Row> = crate::control::BINDINGS
            .iter()
            .filter_map(|b| {
                Some(keys::Row {
                    keys: b.chord?,
                    what: b.help,
                })
            })
            .collect();
        assert_eq!(sections[0].rows, chorded);
        let chorded_count = crate::control::BINDINGS
            .iter()
            .filter(|b| b.chord.is_some())
            .count();
        assert_eq!(sections[0].rows.len(), chorded_count);
        assert!(sections[0].rows.iter().any(|r| r.keys == "C-n"));
        assert!(sections[1].rows.iter().any(|r| r.keys == "C-v/S-Insert"));
        key(&mut app, "F6");
        let titles: Vec<&str> = app.key_list().iter().map(|s| s.title).collect();
        assert_eq!(
            titles,
            ["Global", "Conversation list", "Transcript", "Composer"]
        );
    }

    /// Every focus's list is spelled as td-ui's keymap spells chords, and
    /// Help → Keys adds no row: the window's own section lists `F1`.
    #[test]
    fn the_key_list_passes_the_check_under_every_focus() {
        let mut app = app();
        let mut seen = Vec::new();
        for _ in 0..3 {
            let sections = app.key_list();
            let problems = keys::check(&sections);
            assert!(problems.is_empty(), "{:?}: {problems:#?}", app.focus());
            assert!(!sections
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| r.keys == keys::CHORD || r.what.contains(keys::ITEM)));
            seen.push(app.focus());
            key(&mut app, "F6");
        }
        assert_eq!(
            seen,
            [Focus::Composer, Focus::List, Focus::Transcript],
            "every focus"
        );
    }

    #[test]
    fn the_list_is_the_most_recently_active_first() {
        let app = app();
        let order: Vec<&Id> = app.rows().iter().map(|r| &r.id).collect();
        assert_eq!(order, [&id(1), &id(3), &id(2)]);
        let shown = text(&app);
        let at = |title: &str| shown.find(title).unwrap();
        assert!(
            at("title 1") < at("title 3") && at("title 3") < at("title 2"),
            "{shown}"
        );
        assert_eq!(app.most_recent(), Some(id(1)));
    }

    #[test]
    fn status_storage_refusal_drops_every_partial_row() {
        let app = app();
        let mut parts = Vec::new();
        for attempts in 0..64 {
            let admission = td_alloc::Alloc::new(attempts);
            if app.collect_status(&admission, &mut parts).is_ok() {
                assert!(attempts > 0);
                let painted = parts
                    .iter()
                    .map(StatusPart::line)
                    .collect::<Vec<_>>()
                    .join(" | ");
                assert_eq!(painted, app.status_line());
                assert_eq!(status_fitted(&app, 4096), painted);
                return;
            }
            assert!(parts.is_empty());
        }
        panic!("status items never fit");
    }

    #[test]
    fn the_status_row_says_the_model_context_cost_and_credit() {
        let mut app = app();
        assert_eq!(
            app.status_line(),
            "starting | mode ask | network host; web off | m/default medium | ctx 0/200k | cost $0.0000 | no limits | 0 background"
        );
        app.update(
            Update::Up(Up::Hello {
                title: "Orchestrator".into(),
                torn: Some(7),
                interrupted: vec![],
                paused: false,
                prefix: Some(String::new()),
                last: 0,
            }),
            0,
        );
        app.set_today(cost::ONE / 4);
        app.set_credit(Some("credit $7.5000".into()));
        // The note is counted, not shown: the row keeps a fixed width.
        assert_eq!(
            app.notice(),
            Some("dropped a torn final log line of 7 bytes")
        );
        assert_eq!(
            app.status_line(),
            "idle | 1 new message: C-S-m | mode ask | network host; web off | m/default medium | ctx 0/200k \
             | cost $0.0000 | today $0.2500 | credit $7.5000 | no limits | 0 background"
        );
        // Each total against its limit, where one is set.
        app.set_limits(cost::Limits::default());
        assert!(
            app.status_line()
                .contains("| cost $0.0000/$10.0000 | today $0.2500/$25.0000 |"),
            "{}",
            app.status_line()
        );
        // Another conversation with no model of its own has the default.
        key(&mut app, "C-PageDown");
        assert!(
            app.status_line().contains("| m/default medium |"),
            "{}",
            app.status_line()
        );
        // The drawn row, narrower than the line, keeps the model whole,
        // its provider left off before anything is cut; its items stand
        // a ruled gap apart, drawn as no text.
        let shown = text(&app);
        assert!(
            shown.contains("network host; web off   default medium")
                && !shown.contains("m/default"),
            "{shown}"
        );
    }

    /// `/compact` in the composer, with or without a focus, and the
    /// Conversation menu's item ask the open conversation to compact;
    /// anything else is a message, and a focus past its bound is kept
    /// in the composer (DESIGN.md §14).
    #[test]
    fn compact_is_asked_from_the_composer_and_the_menu() {
        // With none open, the command is kept in the composer.
        let surface = Surface::new(1024, 640, Scale::default()).unwrap();
        let mut bare = App::new(surface, None, Mode::Auto).unwrap();
        assert!(bare.composer.insert("/compact").unwrap());
        key(&mut bare, "Return");
        assert!(bare.take_requests().is_empty());
        assert_eq!(bare.composed(), "/compact");
        let mut app = app();
        app.add_row(row(9, 1));
        app.set_active(id(9));
        assert!(app
            .composer
            .insert("/compact keep the failing test")
            .unwrap());
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Compact(Some("keep the failing test".into()))]
        );
        assert_eq!(app.composed(), "");
        assert!(app.composer.insert("/compact").unwrap());
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Compact(None)]);
        assert!(app.composer.insert("/compacting").unwrap());
        key(&mut app, "Return");
        // Not `/compact`: a command of the person's, or sent as typed.
        assert_eq!(
            app.take_requests(),
            [Request::Command {
                pictures: vec![],
                name: "compacting".into(),
                args: String::new(),
                typed: "/compacting".into(),
            }]
        );
        let long = format!("/compact {}", "f".repeat(crate::compact::FOCUS_BYTES + 1));
        assert!(app.composer.insert(&long).unwrap());
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.composed(), long);
        app.composer.fresh();
        app.menu_action(menu::Action::Compact);
        assert_eq!(app.take_requests(), [Request::Compact(None)]);
    }

    /// `/review` asks the open conversation for a review, of HEAD unless
    /// it names a revision; one that is not a revision's word is said
    /// and kept in the composer, as is any with none open.
    #[test]
    fn review_is_asked_from_the_composer() {
        let surface = Surface::new(1024, 640, Scale::default()).unwrap();
        let mut bare = App::new(surface, None, Mode::Auto).unwrap();
        assert!(bare.composer.insert("/review").unwrap());
        key(&mut bare, "Return");
        assert!(bare.take_requests().is_empty());
        assert_eq!(bare.composed(), "/review");
        let mut app = app();
        app.add_row(row(9, 1));
        app.set_active(id(9));
        assert!(app.composer.insert("/review").unwrap());
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Review("HEAD".into())]);
        assert_eq!(app.composed(), "");
        assert!(app.composer.insert("/review HEAD~1").unwrap());
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Review("HEAD~1".into())]);
        assert!(app.composer.insert("/review --repo=/etc").unwrap());
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.composed(), "/review --repo=/etc");
        assert!(app
            .log
            .last()
            .is_some_and(|n| n.contains("/review takes one revision")));
    }

    /// The schedule commands are the human's, asked of the session, not
    /// sent; a malformed one is said and kept in the composer (§3).
    #[test]
    fn the_schedule_commands_are_asked_from_the_composer() {
        let mut app = app();
        app.add_row(row(9, 1));
        app.set_active(id(9));
        assert!(app
            .composer
            .insert("/schedule 0 9 * * 1-5 check the build")
            .unwrap());
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Schedule(crate::schedule::Command::Add {
                when: "0 9 * * 1-5".into(),
                text: "check the build".into(),
                catch_up: false,
            })]
        );
        assert_eq!(app.composed(), "");
        assert!(app.composer.insert("/schedules").unwrap());
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Schedule(crate::schedule::Command::List)]
        );
        assert!(app.composer.insert("/schedule 0 9 * * 8 never").unwrap());
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.composed(), "/schedule 0 9 * * 8 never");
        assert!(app.log.last().is_some_and(|n| n.contains("outside 0 to 7")));
        // Listed over the open conversation, read-only.
        app.show_schedules(&[("schedule 0a1b2c3d".into(), "0 9 * * *\nto x".into())]);
        assert!(app.notes.is_some());
    }

    #[test]
    fn desktop_tasks_open_outside_chat_and_refresh_without_sending_messages() {
        let mut app = app();
        app.menu_action(menu::Action::Tasks);
        assert_eq!(
            app.take_requests(),
            [Request::DesktopTasks(Some(String::new()))]
        );
        app.show_tasks(false, &[("abcd".into(), "inspect news".into())]);
        app.note("unrelated");
        assert!(app.messages_window().is_none());
        assert_eq!(app.notes.as_ref().unwrap().len(), 1);
        key(&mut app, "r");
        assert_eq!(app.take_requests(), [Request::DesktopTasks(None)]);
        key(&mut app, "Escape");
        app.show_tasks(true, &[("stale".into(), "stale".into())]);
        assert!(app.notes.is_none());
        paste_picture(&mut app, [1, 2, 3]);
        assert!(!app.attached.is_empty());
        app.composer.fresh();
        assert!(app.composer.insert("/tasks pause abcd").unwrap());
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::DesktopTasks(Some("/tasks pause abcd".into()))]
        );
        assert!(app.attached.is_empty());
        app.set_offers(
            vec![crate::picker::Offer {
                id: "m/one".into(),
                price: String::new(),
                usable: true,
                reasoning: false,
                desktop: true,
            }],
            "medium",
        );
        app.open_desktop_picker();
        assert!(app.picker.is_some());
        app.show_tasks(false, &[("Result".into(), "paused".into())]);
        assert!(app.notes.is_none());
        assert!(app.picker.is_some());
    }

    /// `/NAME ARGS` asks the window for the person's command, which sends
    /// the text as typed when there is none; `/commands` lists them.
    #[test]
    fn the_persons_commands_are_asked_of_the_window() {
        let mut app = app();
        app.add_row(row(9, 1));
        app.set_active(id(9));
        assert!(app.composer.insert("/triage PR 12").unwrap());
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Command {
                pictures: vec![],
                name: "triage".into(),
                args: "PR 12".into(),
                typed: "/triage PR 12".into(),
            }]
        );
        assert_eq!(app.composed(), "");
        assert!(app.composer.insert("/usr/bin is gone").unwrap());
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Send("/usr/bin is gone".into(), vec![])]
        );
        assert!(app.composer.insert("/commands").unwrap());
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Commands]);
        assert!(app.composer.insert("/commands all").unwrap());
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.composed(), "/commands all");
        app.composer.fresh();
        app.show_commands(&[], 0);
        assert!(app
            .log
            .last()
            .is_some_and(|n| n.contains("there are no commands")));
        app.show_commands(&[("triage".into(), "Triage the PR.".into())], 1);
        assert!(app.notes.is_some());
        app.notes = None;
        assert!(app.composer.insert("/skills").unwrap());
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Skills]);
        app.show_skills(&crate::skills::Found::default());
        assert!(app
            .log
            .last()
            .is_some_and(|n| n.contains("there are no skills")));
        app.show_skills(&crate::skills::Found {
            skills: vec![crate::skills::Skill {
                name: "pdf".into(),
                description: "Forms.".into(),
            }],
            refused: vec![("bad".into(), "it has no SKILL.md".into())],
            more: 0,
        });
        assert!(app.notes.is_some());
    }

    /// A firing shows under its schedule, the conversation that asked for
    /// it named, and a skipped one says why.
    #[test]
    fn a_firing_shows_in_the_transcript_with_why_it_was_skipped() {
        let mut app = app();
        app.add_row(row(3, 1));
        app.update(
            at(
                1,
                Kind::Fired {
                    delivery: "d".into(),
                    schedule: "0a1b2c3d".into(),
                    author: Some(id(3)),
                    text: "the nightly check".into(),
                    skipped: Some("a turn was still running".into()),
                },
            ),
            0,
        );
        let shown = text(&app);
        for said in [
            "schedule 0a1b2c3d, asked for by",
            "the nightly check",
            "skipped: a turn was still running",
        ] {
            assert!(shown.contains(said), "{said} in {shown}");
        }
    }

    /// A clipboard offering a picture: `C-v` asks for it, not the text.
    struct PictureClipboard {
        asked: Vec<&'static str>,
    }

    impl Clipboard for PictureClipboard {
        fn available(&self) -> bool {
            true
        }
        fn has_text(&self) -> bool {
            true
        }
        fn pasting(&self) -> bool {
            false
        }
        fn copy(&mut self, _: Arc<str>) -> Result<(), td_ui::window::Refusal> {
            Ok(())
        }
        fn paste(&mut self) -> Result<(), td_ui::window::Refusal> {
            self.asked.push("text");
            Ok(())
        }
        fn has_image(&self) -> bool {
            true
        }
        fn paste_image(&mut self) -> Result<(), td_ui::window::Refusal> {
            self.asked.push("picture");
            Ok(())
        }
    }

    /// A pasted picture is named in the composer's text and goes with
    /// the message that still names it; one whose label was deleted, or
    /// that is not a picture, does not.
    #[test]
    fn a_pasted_picture_goes_with_the_message_that_names_it() {
        let mut app = app();
        let mut clipboard = PictureClipboard { asked: Vec::new() };
        app.key("C-v", false, &mut clipboard);
        assert_eq!(clipboard.asked, ["picture"]);
        let bytes = crate::picture::tests::png(2, 2, [1, 2, 3]);
        let pasted = |app: &mut App, bytes: &[u8]| {
            app.input(
                Input::PasteImage {
                    mime: "image/png",
                    bytes,
                },
                &mut NoClipboard,
            )
        };
        for chord in ["s", "e", "e", " "] {
            key(&mut app, chord);
        }
        pasted(&mut app, &bytes);
        assert_eq!(app.composed(), "see [image 1]");
        pasted(&mut app, &crate::picture::tests::png(1, 1, [0; 3]));
        assert_eq!(app.composed(), "see [image 1][image 2]");
        // The second's label deleted: it is left out.
        for _ in 0.."[image 2]".len() {
            key(&mut app, "Backspace");
        }
        key(&mut app, "Return");
        let mut requests = app.take_requests();
        assert_eq!(requests.len(), 1);
        let Some(Request::Send(text, pictures)) = requests.pop() else {
            panic!("not sent")
        };
        assert_eq!(text, "see [image 1]");
        assert_eq!(pictures.len(), 1);
        assert_eq!(
            pictures[0].0,
            crate::picture::check(&bytes, "image 1").unwrap()
        );
        assert_eq!(&*pictures[0].1, &bytes[..]);
        // Bytes that are no picture are said and not taken; the next
        // message carries nothing held before.
        pasted(&mut app, b"not a picture");
        assert_eq!(app.composed(), "");
        key(&mut app, "x");
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Send("x".into(), vec![])]);
    }

    fn paste_picture(app: &mut App, rgb: [u8; 3]) -> Vec<u8> {
        let bytes = crate::picture::tests::png(1, 1, rgb);
        app.input(
            Input::PasteImage {
                mime: "image/png",
                bytes: &bytes,
            },
            &mut NoClipboard,
        );
        bytes
    }

    /// A picture past the bounds a provider takes is shrunk as it is
    /// pasted, and goes as the JPEG it became.
    #[test]
    fn a_pasted_picture_past_the_bounds_goes_shrunk() {
        let mut app = app();
        let wide = crate::picture::tests::png(crate::picture::MAX_PICTURE_AXIS + 2, 3, [7; 3]);
        app.input(
            Input::PasteImage {
                mime: "image/png",
                bytes: &wide,
            },
            &mut NoClipboard,
        );
        assert_eq!(app.composed(), "[image 1]");
        key(&mut app, "Return");
        let mut requests = app.take_requests();
        let Some(Request::Send(_, pictures)) = requests.pop() else {
            panic!("not sent")
        };
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].0.mime, crate::picture::JPEG);
        assert_eq!((pictures[0].0.width, pictures[0].0.height), (2001, 1));
        let said = app.notice().unwrap_or_default();
        assert!(
            said.starts_with("pasted [image 1]: 2001x1 JPEG")
                && said.contains(", shrunk from 8002x3 PNG, "),
            "{said}"
        );
    }

    /// A refused message comes back with its pictures; one whose label a
    /// picture pasted since holds is labelled anew, in the returned text
    /// too, so each label still stands for its own picture.
    #[test]
    fn a_returned_picture_whose_label_is_taken_is_labelled_anew() {
        let mut app = app();
        let first = paste_picture(&mut app, [1, 1, 1]);
        key(&mut app, "Return");
        let mut requests = app.take_requests();
        let Some(Request::Send(text, sent)) = requests.pop() else {
            panic!("not sent")
        };
        assert_eq!(text, "[image 1]");
        // Pasted while the first waits: `image 1` again.
        let second = paste_picture(&mut app, [2, 2, 2]);
        assert_eq!(app.composed(), "[image 1]");
        app.give_back(&format!("see {text}"), sent, "refused: busy".into());
        assert_eq!(app.composed(), "[image 1]\nsee [image 2]\n");
        key(&mut app, "Return");
        let mut requests = app.take_requests();
        let Some(Request::Send(_, pictures)) = requests.pop() else {
            panic!("not sent")
        };
        let held: Vec<(&str, &[u8])> = pictures
            .iter()
            .map(|(r, b)| (r.label.as_str(), &**b))
            .collect();
        assert_eq!(held, [("image 1", &second[..]), ("image 2", &first[..])]);
    }

    /// A message names at most eight pictures, said before anything
    /// leaves the composer; a deleted label's picture no longer counts
    /// against the next paste; and a command typed with pictures carries
    /// them to what it expands to.
    #[test]
    fn a_messages_pictures_are_bounded_and_follow_its_text() {
        let mut app = app();
        // Pasted and deleted, nine times: each frees its place.
        for _ in 0..9 {
            paste_picture(&mut app, [3, 3, 3]);
            assert_eq!(app.composed(), "[image 1]");
            for _ in 0.."[image 1]".len() {
                key(&mut app, "Backspace");
            }
        }
        for n in 0..8u8 {
            paste_picture(&mut app, [n; 3]);
        }
        assert_eq!(app.composed().matches("[image ").count(), 8);
        paste_picture(&mut app, [9; 3]);
        assert_eq!(app.composed().matches("[image ").count(), 8);
        // A ninth, given back with a message, is refused at sending.
        let ninth =
            crate::picture::check(&crate::picture::tests::png(1, 1, [9; 3]), "image 1").unwrap();
        let bytes = crate::picture::tests::png(1, 1, [9; 3]);
        app.give_back(
            "[image 1]",
            vec![(ninth, Arc::from(&bytes[..]))],
            "refused".into(),
        );
        let draft = app.composed().to_string();
        assert!(draft.ends_with("[image 9]\n"), "{draft}");
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.composed(), draft);
        // A command with one picture carries it.
        for _ in 0..draft.len() {
            key(&mut app, "Backspace");
        }
        assert!(app.composer.insert("/describe ").unwrap());
        let one = paste_picture(&mut app, [4; 3]);
        key(&mut app, "Return");
        let mut requests = app.take_requests();
        let Some(Request::Command { name, pictures, .. }) = requests.pop() else {
            panic!("no command")
        };
        assert_eq!(name, "describe");
        assert_eq!(pictures.len(), 1);
        assert_eq!(&*pictures[0].1, &one[..]);
    }

    #[test]
    fn desktop_empty_return_opens_only_the_desktop_prompt() {
        let mut app = app();
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        app.set_rows(vec![Row {
            desktop: true,
            ..row(1, 100)
        }]);
        app.desktop_progress(Some(id(2)), "wrong row".into());
        assert!(!status_fitted(&app, 100).contains("wrong row"));
        app.desktop_progress(Some(id(1)), "Desktop step 1 · app_search".into());
        assert!(status_fitted(&app, 100).contains("app_search"));
        app.desktop_progress(None, String::new());
        assert!(!status_fitted(&app, 100).contains("app_search"));
        paste_picture(&mut app, [1, 2, 3]);
        app.composer.fresh();
        assert!(!app.attached.is_empty());
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Send(String::new(), Vec::new())]
        );
        key(&mut app, "x");
        app.give_back("", vec![], "refused".into());
        assert_eq!(app.composed(), "x");
    }

    #[test]
    fn return_sends_and_empties_the_composer_and_s_return_is_a_newline() {
        let mut app = app();
        for chord in ["h", "i", "S-Return", "t", "h", "e", "r", "e"] {
            key(&mut app, chord);
        }
        assert_eq!(app.composed(), "hi\nthere");
        assert!(app.take_requests().is_empty(), "S-Return sends nothing");
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Send("hi\nthere".into(), vec![])]
        );
        assert_eq!(app.composed(), "");
        // C-Return sends too; a held Return sends once and types nothing.
        key(&mut app, "x");
        key(&mut app, "C-Return");
        assert_eq!(app.take_requests(), [Request::Send("x".into(), vec![])]);
        key(&mut app, "y");
        app.key("Return", true, &mut NoClipboard);
        assert!(app.take_requests().is_empty());
        assert_eq!(app.composed(), "y");
        // A held S-Return types a line break each time.
        app.key("S-Return", true, &mut NoClipboard);
        assert_eq!(app.composed(), "y\n");
        // An empty or blank composer sends nothing.
        app.composer.fresh();
        key(&mut app, "Return");
        key(&mut app, "Space");
        assert_eq!(app.composed(), " ");
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
    }

    #[test]
    fn local_echo_shows_the_message_and_its_turn() {
        let mut app = app();
        app.update(user(1, "hello there"), 0);
        let started = |seq, of| {
            Update::Up(Up::Event(Event {
                seq,
                time: 0,
                kind: Kind::Started {
                    effect: crate::store::Effect::Turn,
                    of,
                },
            }))
        };
        app.update(started(2, 1), 0);
        assert!(text(&app).contains("running"));
        app.update(
            Update::Up(Up::Event(Event {
                seq: 3,
                time: 0,
                kind: Kind::Finished {
                    started: 2,
                    outcome: "no model".into(),
                    retry: false,
                },
            })),
            0,
        );
        assert_eq!(app.transcript().len(), 1);
        let shown = text(&app);
        assert!(shown.contains("you"), "{shown}");
        assert!(shown.contains("hello there"), "{shown}");
        assert!(!shown.contains("running"), "{shown}");
        // A restart's hello starts the transcript over for the replay.
        app.update(
            Update::Up(Up::Hello {
                title: "Orchestrator".into(),
                torn: None,
                interrupted: vec![2],
                paused: false,
                prefix: Some(String::new()),
                last: 0,
            }),
            0,
        );
        assert_eq!(app.transcript().len(), 0);
        assert!(app
            .notice()
            .is_some_and(|n| n.contains("interrupted 1 turn")));
    }

    /// The prefix opens the transcript as one folded system message,
    /// and a `prefix` event adds the one in force from there.
    #[test]
    fn the_system_context_opens_the_transcript_folded() {
        let mut app = app();
        let hello = |prefix: Option<String>| {
            Update::Up(Up::Hello {
                title: "Orchestrator".into(),
                torn: None,
                interrupted: vec![],
                paused: false,
                prefix,
                last: 0,
            })
        };
        let prefix = crate::prompt::prefix(0);
        app.update(hello(Some(prefix.clone())), 0);
        assert_eq!(app.transcript().len(), 1);
        let system = app.transcript().message(0).unwrap();
        assert_eq!(system.label(), crate::system::HEADER);
        assert!(system.is_collapsed());
        assert!(system.section_text(0).unwrap().contains("You are td-agent"));
        // Folded, it shows its header and none of its text.
        let shown = text(&app);
        assert!(shown.contains(crate::system::HEADER), "{shown}");
        assert!(!shown.contains("system prompt"), "{shown}");
        app.update(user(1, "hi"), 0);
        app.update(
            at(
                2,
                Kind::Prefix {
                    text: r#"[{"role":"system","content":"be brief"}]"#.into(),
                },
            ),
            0,
        );
        assert_eq!(app.transcript().len(), 3);
        let replaced = app.transcript().message(2).unwrap();
        assert_eq!(replaced.section_text(0), Some("be brief"));
        assert!(text(&app).contains(crate::system::REPLACED));
        // A prefix the process did not send is said to be missing.
        app.update(hello(None), 0);
        assert_eq!(app.transcript().len(), 1);
        assert!(text(&app).contains("the system context is not shown"));
        // That prefix was in force, unshown: the next replaces it.
        app.update(
            at(
                1,
                Kind::Prefix {
                    text: prefix.clone(),
                },
            ),
            0,
        );
        assert!(text(&app).contains(crate::system::REPLACED));
        // The replay of an adopted conversation shows it too, or why not.
        app.replay(Ok(&prefix), vec![]);
        assert_eq!(
            app.transcript().message(0).map(|m| m.label()),
            Some(crate::system::HEADER)
        );
        app.replay(Err("no such file"), vec![]);
        assert!(text(&app).contains("the system context is not shown: no such file"));
        // After an empty prefix, the first prefix event replaces nothing.
        app.update(hello(Some(String::new())), 0);
        assert_eq!(app.transcript().len(), 0);
        app.update(at(1, Kind::Prefix { text: prefix }), 0);
        assert!(!text(&app).contains(crate::system::REPLACED));
    }

    #[test]
    fn c_n_asks_for_a_conversation_and_c_page_keys_switch() {
        let mut app = app();
        app.set_no_workspaces(Some("no workspace jail".into()));
        key(&mut app, "C-n");
        assert_eq!(app.take_requests(), [Request::New]);
        key(&mut app, "C-PageDown");
        assert_eq!(app.take_requests(), [Request::Open(id(3))]);
        assert_eq!(app.active(), Some(&id(3)));
        key(&mut app, "C-PageDown");
        key(&mut app, "C-PageDown");
        assert_eq!(app.take_requests(), [Request::Open(id(2))], "no wrap");
        key(&mut app, "C-PageUp");
        assert_eq!(app.take_requests(), [Request::Open(id(3))]);
        let states: Vec<RowState> = app.rows().iter().map(|r| r.state).collect();
        assert_eq!(
            states,
            [RowState::Closed, RowState::Starting, RowState::Closed]
        );
    }

    #[test]
    fn f6_moves_the_focus_and_the_list_opens_on_activate() {
        let mut app = app();
        assert_eq!(app.focus(), Focus::Composer);
        key(&mut app, "F6");
        assert_eq!(app.focus(), Focus::List);
        key(&mut app, "Down");
        assert!(app.take_requests().is_empty(), "moving opens nothing");
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Open(id(3))]);
        key(&mut app, "S-F6");
        assert_eq!(app.focus(), Focus::Composer);
        key(&mut app, "S-F6");
        assert_eq!(app.focus(), Focus::Transcript);
    }

    #[test]
    fn a_click_on_a_row_opens_it() {
        let mut app = app();
        // The third conversation's row, under its group.
        let (x, y) = row_at(&app, 3);
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            app.input(
                Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: false,
                    follow: false,
                },
                &mut NoClipboard,
            );
        }
        assert_eq!(app.focus(), Focus::List);
        assert_eq!(app.take_requests(), [Request::Open(id(3))]);
    }

    #[test]
    fn dragging_the_divider_asks_for_the_share_to_be_saved() {
        let mut app = app();
        let divider = app.split.layout().unwrap().divider;
        let (x, y) = (divider.x + 2, divider.y + 100);
        let pointer = |app: &mut App, phase, x| {
            app.input(
                Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: false,
                    follow: false,
                },
                &mut NoClipboard,
            )
        };
        // Two moves: the drag goes on past the first one.
        pointer(&mut app, PointerPhase::Press, x);
        pointer(&mut app, PointerPhase::Move, x + 40);
        pointer(&mut app, PointerPhase::Move, x + 100);
        pointer(&mut app, PointerPhase::Release, x + 100);
        let requests = app.take_requests();
        assert!(
            matches!(requests.as_slice(), [Request::SaveShare(first, total)]
                if *first == divider.x as u32 + 100 && *total > *first),
            "{requests:?}"
        );
        // A saved share lays the split out where it was.
        let (first, total) = app.split.share().parts();
        let again = App::new(app.surface, Some((first, total)), Mode::Ask).unwrap();
        assert_eq!(again.split.layout(), app.split.layout());
        assert!(text(&again).contains("mode ask"));
    }

    #[test]
    fn a_message_past_the_bound_is_kept_and_refused() {
        let mut app = app();
        let long = "x".repeat(MAX_TEXT + 1);
        assert!(app.composer.insert(&long).unwrap());
        key(&mut app, "C-Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.composed().len(), MAX_TEXT + 1, "nothing is lost");
        assert!(app.notice().is_some_and(|n| n.contains("at most 128 KiB")));
    }

    #[test]
    fn a_failed_conversation_keeps_the_message_and_opens_again() {
        let mut app = app();
        // Opening the open conversation again does nothing while it runs.
        app.open(id(1));
        assert!(app.take_requests().is_empty());
        app.update(Update::Failed { reason: "x".into() }, 0);
        key(&mut app, "h");
        key(&mut app, "C-Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.composed(), "h", "nothing is lost");
        assert!(app.notice().is_some_and(|n| n.contains("open it again")));
        // Once failed, opening it again retries it.
        app.open(id(1));
        assert_eq!(app.take_requests(), [Request::Open(id(1))]);
    }

    #[test]
    fn a_message_the_window_could_not_send_comes_back() {
        let mut app = app();
        app.restore("hello", "no conversation is open".into());
        assert_eq!(app.composed(), "hello");
        assert!(app
            .notice()
            .is_some_and(|n| n.contains("back in the composer")));
        // Over a newer draft it goes after it, on a line of its own, and a
        // selection in the draft is left, not replaced.
        key(&mut app, "C-a");
        app.restore("again", "no conversation is open".into());
        assert_eq!(app.composed(), "hello\nagain\n");
    }

    #[test]
    fn a_refused_message_comes_back_with_why() {
        let mut app = app();
        app.update(
            Update::Refused {
                pictures: Vec::new(),
                text: Some("long ago".into()),
                reason: "the conversation's log is full".into(),
            },
            0,
        );
        assert_eq!(app.composed(), "long ago");
        assert!(app
            .notice()
            .is_some_and(|n| n.starts_with("refused: the conversation's log is full")));
    }

    #[test]
    fn the_wheel_scrolls_the_focused_composer() {
        let mut app = app();
        assert_eq!(app.focus(), Focus::Composer);
        let lines: Vec<String> = (0..40).map(|n| format!("line {n}")).collect();
        assert!(app.composer.insert(&lines.join("\n")).unwrap());
        let _ = text(&app);
        let before = app.generation();
        app.input(
            Input::Wheel {
                rows: -5,
                columns: 0,
            },
            &mut NoClipboard,
        );
        assert_ne!(app.generation(), before, "the composer scrolled");
    }

    #[test]
    fn a_long_conversation_keeps_its_most_recent_messages_in_view() {
        let mut app = app();
        // Past the list's byte bound: 140 messages of 64 KiB, each held
        // as its source and its styled text.
        let big = "x".repeat(MAX_TEXT / 2);
        for n in 0..140u64 {
            app.update(user(n * 3 + 1, &big), 0);
            app.update(
                Update::Up(Up::Event(Event {
                    seq: n * 3 + 2,
                    time: 0,
                    kind: Kind::Started {
                        effect: crate::store::Effect::Turn,
                        of: n * 3 + 1,
                    },
                })),
                0,
            );
        }
        let kept = app.transcript.len();
        assert!(kept < 140 && kept > 100, "{kept}");
        assert!(app.notice().is_some_and(|n| n.contains("most recent")));
        // The newest message is the transcript's last, and the indices
        // its turn's records find it by moved with the eviction.
        let last = app.messages.last().copied().unwrap();
        assert_eq!(last, (139 * 3 + 1, kept - 1));
        let first = app.messages.first().copied().unwrap();
        assert_eq!(first, ((140 - kept as u64) * 3 + 1, 0));
        assert_eq!(app.messages.len(), kept);
    }

    fn at(seq: u64, kind: Kind) -> Update {
        Update::Up(Up::Event(Event { seq, time: 0, kind }))
    }

    fn turn(app: &mut App, user: u64, text: &str) {
        app.update(
            at(
                user,
                Kind::User {
                    pictures: Vec::new(),
                    delivery: String::new(),
                    text: text.into(),
                },
            ),
            0,
        );
        app.update(
            at(
                user + 1,
                Kind::Started {
                    effect: crate::store::Effect::Turn,
                    of: user,
                },
            ),
            0,
        );
    }

    fn request(turn: u64, reserved: u64) -> Kind {
        Kind::Request {
            turn,
            purpose: Purpose::Turn,
            prefix: 0,
            head: String::new(),
            bytes: 0,
            reserved,
        }
    }

    /// One turn and its reply from `base` on, the reply with a Debug
    /// button.
    fn exchange_at(app: &mut App, base: u64) {
        turn(app, base + 1, "hello");
        app.update(at(base + 3, request(base + 2, 900)), 0);
        app.update(
            at(
                base + 4,
                Kind::Assistant {
                    request: base + 3,
                    content: Some("hi there".into()),
                    reasoning: None,
                    details: None,
                    finish: "stop".into(),
                    incomplete: false,
                    calls: Vec::new(),
                },
            ),
            0,
        );
    }

    /// Where the face has icons, a reply's Debug button is a bug and its
    /// copy button two squares. The pointer resting on one shows its
    /// tooltip from the tick half a second after the first it rested
    /// there; moving onto another starts again; a press, its release
    /// telling the same place, or a key puts it away until the pointer
    /// moves; a modal shows none and lights nothing; another button moved
    /// under a still pointer waits its own delay; without icons, the
    /// captions keep their tooltips.
    #[test]
    fn a_pointer_resting_on_an_icon_shows_its_tooltip() {
        let mut app = app();
        app.set_icons(true);
        exchange_at(&mut app, 0);
        let (_, reply) = *app.exchanges.last().unwrap();
        let debug = app.transcript.action_button(reply).unwrap();
        let copy = app.transcript.copy_button(reply).unwrap();
        assert_eq!(debug.width, copy.width, "both icons");
        let on_debug = (debug.x + 2, debug.y + 2);
        let on_copy = (copy.x + 2, copy.y + 2);
        let copy_tip = td_ui::messages::COPY_TIP;
        let tip = |app: &App| text(app).contains(DEBUG_TIP);
        // Entering onto it, with focus following the pointer in.
        app.motion(Some(on_debug));
        app.input(Input::Focus(true), &mut NoClipboard);
        app.tick(1_000);
        app.tick(1_400);
        assert!(!tip(&app), "not before the delay");
        app.tick(1_500);
        assert!(tip(&app), "{}", text(&app));
        // Onto the copy button: its own, after its own delay.
        app.motion(Some(on_copy));
        assert!(!tip(&app) && !text(&app).contains(copy_tip));
        app.tick(1_600);
        app.tick(2_000);
        assert!(!text(&app).contains(copy_tip));
        app.tick(2_100);
        assert!(text(&app).contains(copy_tip));
        // A press and its release, as the window tells them: none after,
        // until the pointer moves.
        let click = |app: &mut App, (x, y): (i64, i64)| {
            for phase in [PointerPhase::Press, PointerPhase::Release] {
                app.input(
                    Input::Pointer {
                        phase,
                        x,
                        y,
                        extend: false,
                        follow: false,
                    },
                    &mut NoClipboard,
                );
                app.motion((phase == PointerPhase::Release).then_some((x, y)));
            }
        };
        click(&mut app, on_copy);
        assert!(!text(&app).contains(copy_tip));
        app.tick(3_000);
        app.tick(9_000);
        assert!(!text(&app).contains(copy_tip), "held at the click");
        app.motion(Some((on_copy.0 + 1, on_copy.1)));
        app.tick(9_100);
        app.tick(9_600);
        assert!(text(&app).contains(copy_tip), "moved");
        // A key puts it away; the modal it opens shows none and lights
        // nothing, the pointer moving or not.
        key(&mut app, "C-S-m");
        assert!(app.modal());
        assert!(!text(&app).contains(copy_tip));
        app.motion(Some(on_debug));
        app.tick(10_000);
        app.tick(11_000);
        assert!(!tip(&app) && app.transcript.tip().is_none());
        key(&mut app, "C-S-m");
        assert!(!app.modal());
        app.motion(Some(on_debug));
        app.tick(12_000);
        app.tick(12_500);
        assert!(tip(&app));
        app.motion(None);
        assert!(!tip(&app));
        // Without icons, the captions, and their tooltips still.
        app.set_icons(false);
        let debug = app.transcript.action_button(reply).unwrap();
        assert!(debug.width > copy.width);
        app.motion(Some((debug.x + 2, debug.y + 2)));
        app.tick(13_000);
        app.tick(13_500);
        assert!(tip(&app));
    }

    /// Streaming moves buttons under a still pointer: the tooltip shown is
    /// only ever its own button's, and another's under the pointer waits
    /// its own delay.
    #[test]
    fn a_button_moved_under_a_still_pointer_waits_its_own_delay() {
        let mut app = app();
        app.set_icons(true);
        for k in 0..12 {
            exchange_at(&mut app, 10 * k);
        }
        let (_, last) = *app.exchanges.last().unwrap();
        let debug = app.transcript.action_button(last).unwrap();
        let on_debug = (debug.x + 2, debug.y + 2);
        app.motion(Some(on_debug));
        app.tick(1_000);
        app.tick(1_500);
        assert!(text(&app).contains(DEBUG_TIP));
        assert_eq!(app.tip_target, Some((last, Target::Action)));
        // Another exchange: the view follows the end, and the newest
        // reply's Debug is now under the pointer.
        exchange_at(&mut app, 200);
        let (_, newest) = *app.exchanges.last().unwrap();
        assert_eq!(
            app.transcript.tip().map(|tip| (tip.message, tip.target)),
            Some((newest, Target::Action))
        );
        assert!(!text(&app).contains(DEBUG_TIP), "not the old one's");
        app.tick(1_550);
        assert!(!text(&app).contains(DEBUG_TIP));
        app.tick(2_000);
        assert!(!text(&app).contains(DEBUG_TIP), "its own delay");
        app.tick(2_050);
        assert!(text(&app).contains(DEBUG_TIP));
        assert_eq!(app.tip_target, Some((newest, Target::Action)));
    }

    /// A reply gets a Debug button, a user's message none; its press, or
    /// the chord on the focused message, asks the window for what that
    /// request carried, shown read-only, or says why not.
    #[test]
    fn a_replys_debug_button_asks_for_its_request() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(at(3, request(2, 900)), 0);
        app.update(
            at(
                4,
                Kind::Assistant {
                    request: 3,
                    content: Some("hi there".into()),
                    reasoning: None,
                    details: None,
                    finish: "stop".into(),
                    incomplete: false,
                    calls: Vec::new(),
                },
            ),
            0,
        );
        let (_, user) = app.messages[0];
        assert!(app.transcript.action_button(user).is_none());
        let (request, reply) = *app.exchanges.last().unwrap();
        assert_eq!(request, 3);
        let button = app.transcript.action_button(reply).unwrap();
        let _ = app.take_requests();
        press(&mut app, button.x + 2, button.y + 2);
        let id = app.active().unwrap().clone();
        assert_eq!(
            app.take_requests(),
            [Request::Debug {
                id: id.clone(),
                request: 3
            }]
        );
        // The chord, on the focused message, which the press focused.
        app.set_focus(Focus::Transcript);
        key(&mut app, DEBUG_CHORD);
        assert_eq!(
            app.take_requests(),
            [Request::Debug {
                id: id.clone(),
                request: 3
            }]
        );
        // Held, it asks once.
        app.key(DEBUG_CHORD, true, &mut NoClipboard);
        assert!(app.take_requests().is_empty());
        // On a user's message it says there is nothing to show.
        app.debug(user);
        assert!(app.take_requests().is_empty());
        assert!(app.notice().unwrap().contains("came of no request"));
        // The window's answer opens the read-only panel, or says why not.
        app.show_debug(&id, 3, Err("request 3 is not in the log".into()));
        assert!(app.notes.is_none());
        assert!(app.notice().unwrap().contains("not in the log"));
        app.show_debug(
            &id,
            3,
            Ok(vec![("request".into(), "POST https://h/v1".into())]),
        );
        assert!(app.notes.is_some());
    }

    #[test]
    fn a_reply_shows_with_its_reasoning_usage_and_cost() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        assert_eq!(app.rows()[0].state, RowState::Running);
        app.update(at(3, request(2, 900)), 0);
        app.update(
            at(
                4,
                Kind::Assistant {
                    request: 3,
                    content: Some("hi there".into()),
                    reasoning: Some("the person greets".into()),
                    details: Some("[]".into()),
                    finish: "stop".into(),
                    incomplete: false,
                    calls: Vec::new(),
                },
            ),
            0,
        );
        app.update(
            at(
                5,
                Kind::Usage {
                    request: 3,
                    tokens: cost::Tokens {
                        prompt: 12_000,
                        completion: 30,
                        cached: 11_000,
                        cache_write: 0,
                        reasoning: 10,
                    },
                    cost: 12_345_600_000,
                    basis: crate::store::Basis::Reported,
                },
            ),
            0,
        );
        app.update(
            at(
                6,
                Kind::Finished {
                    started: 3,
                    outcome: "stop".into(),
                    retry: false,
                },
            ),
            0,
        );
        app.update(
            at(
                7,
                Kind::Finished {
                    started: 2,
                    outcome: "replied".into(),
                    retry: false,
                },
            ),
            0,
        );
        assert_eq!(app.transcript().len(), 2, "the message and the reply");
        let shown = text(&app);
        assert!(shown.contains("assistant"), "{shown}");
        assert!(shown.contains("hi there"), "{shown}");
        assert!(shown.contains("reasoning"), "{shown}");
        assert!(
            shown.contains("in 12k (cached 11k, written 0) out 30 $0.0123"),
            "{shown}"
        );
        // A turn that replied leaves the person's message unmarked, its
        // `running` taken off.
        assert!(
            !shown.contains("replied") && !shown.contains("you  running"),
            "{shown}"
        );
        assert!(app.status_line().contains("ctx 12k/200k | cost $0.0123"));
        assert_eq!(app.rows()[0].state, RowState::Idle);
        // The same events again, as a reopened conversation's process may
        // send what the log already gave: shown once.
        app.update(at(7, Kind::Notice { text: "dup".into() }), 0);
        assert_eq!(app.transcript().len(), 2);
    }

    fn delta(request: u64, reasoning: &str, content: &str) -> Update {
        Update::Up(Up::Delta {
            request,
            reasoning: reasoning.into(),
            content: content.into(),
        })
    }

    fn reply(request: u64, reasoning: &str, content: &str, incomplete: bool) -> Kind {
        Kind::Assistant {
            request,
            content: Some(content.into()),
            reasoning: Some(reasoning.into()),
            details: None,
            finish: if incomplete { "unknown" } else { "stop" }.into(),
            calls: Vec::new(),
            incomplete,
        }
    }

    /// A cold-resume card is answered compact first, its action, resend
    /// whole, or neither, its Cancel (DESIGN.md §14).
    #[test]
    fn a_cold_resume_card_is_answered_three_ways() {
        use crate::protocol::Resumed;
        let card = |turn| Card {
            conversation: id(1),
            call: turn,
            title: "Resume cold".into(),
            details: vec!["Resend whole: at most $0.30.".into()],
            always: None,
            resume: true,
        };
        let mut app = app();
        app.settle = Duration::ZERO;
        let mut answered = Vec::new();
        for (turn, focus) in [(2, "compact first"), (3, "resend whole"), (4, "cancel")] {
            app.ask(card(turn));
            assert!(matches!(
                app.confirm().map(|c| c.purpose()),
                Some(confirm::Purpose::Resume { turn: t, .. }) if *t == turn
            ));
            for _ in 0..8 {
                if app.confirm().is_some_and(|c| c.focus() == focus) {
                    break;
                }
                key(&mut app, "Tab");
            }
            assert_eq!(app.confirm().map(|c| c.focus()), Some(focus));
            key(&mut app, "Return");
            assert!(app.confirm().is_none());
            answered.extend(app.take_requests());
        }
        let resumed = |turn, choice| Request::Resume {
            conversation: id(1),
            turn,
            choice,
        };
        assert_eq!(
            answered,
            [
                resumed(2, Resumed::Compact),
                resumed(3, Resumed::Resend),
                resumed(4, Resumed::Stop)
            ]
        );
        // Withdrawn, as when the turn is interrupted, it closes.
        app.ask(card(5));
        app.withdraw(&id(1), Some(5));
        assert!(app.confirm().is_none() && app.cards().is_empty());
    }

    /// A `/review` shows its text under the reviewer's name, and nothing
    /// more when it reviewed; one that did not says why under "review",
    /// never as a compaction's or a turn's.
    #[test]
    fn a_review_shows_its_text_or_why_it_did_not() {
        let mut app = app();
        let review = || Kind::Started {
            effect: crate::store::Effect::Review,
            of: 0,
        };
        app.update(at(1, review()), 0);
        app.update(
            at(
                2,
                Kind::Review {
                    request: 1,
                    revision: "HEAD".into(),
                    model: "a/model".into(),
                    text: "REVIEWING: x\nNo findings.".into(),
                },
            ),
            0,
        );
        app.update(
            at(
                3,
                Kind::Finished {
                    started: 1,
                    outcome: "reviewed HEAD with a/model for $0.0100".into(),
                    retry: false,
                },
            ),
            0,
        );
        assert_eq!(app.transcript().len(), 1, "{}", text(&app));
        let shown = text(&app);
        assert!(shown.contains("a/model's review of HEAD"), "{shown}");
        assert!(shown.contains("No findings."), "{shown}");
        app.update(at(4, review()), 0);
        app.update(
            at(
                5,
                Kind::Finished {
                    started: 4,
                    outcome: "the review of HEAD did not run: why".into(),
                    retry: false,
                },
            ),
            0,
        );
        assert_eq!(app.transcript().len(), 2);
        let shown = text(&app);
        assert!(shown.contains("did not run: why"), "{shown}");
        // The composer's hint says Return, which is no turn.
        let shown = shown.replace(COMPOSER_HINT, "");
        assert!(
            shown.contains("review") && !shown.contains("compaction") && !shown.contains("turn"),
            "{shown}"
        );
    }

    /// The human's compaction marks no message running or unanswered,
    /// though it names one; one that stood says nothing more than its
    /// summary, and one that could not be says why.
    #[test]
    fn a_compaction_is_no_messages_turn() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(
            at(
                3,
                Kind::Finished {
                    started: 2,
                    outcome: "replied".into(),
                    retry: false,
                },
            ),
            0,
        );
        let compaction = || Kind::Started {
            effect: crate::store::Effect::Compact,
            of: 1,
        };
        app.update(at(4, compaction()), 0);
        // The row runs; the message stays as its turn left it, a reply
        // marking it no more.
        let shown = text(&app);
        assert!(
            !shown.contains("you  running") && !shown.contains("you  replied"),
            "{shown}"
        );
        app.update(
            at(
                5,
                Kind::Finished {
                    started: 4,
                    outcome: "compacted".into(),
                    retry: false,
                },
            ),
            0,
        );
        assert_eq!(app.transcript().len(), 1, "{}", text(&app));
        app.update(at(6, compaction()), 0);
        app.update(
            at(
                7,
                Kind::Finished {
                    started: 6,
                    outcome: "the conversation could not be compacted: why".into(),
                    retry: false,
                },
            ),
            0,
        );
        assert_eq!(app.transcript().len(), 2);
        let shown = text(&app);
        assert!(shown.contains("could not be compacted: why"), "{shown}");
        assert!(
            shown.contains("compaction") && !shown.contains("not answered"),
            "{shown}"
        );
        // A failed turn's retry outlasts a compaction, and one cut short
        // by a restart is said.
        turn(&mut app, 8, "again");
        app.update(
            at(
                10,
                Kind::Finished {
                    started: 9,
                    outcome: "error 502: bad gateway".into(),
                    retry: true,
                },
            ),
            0,
        );
        app.update(at(11, compaction()), 0);
        app.update(
            at(
                12,
                Kind::Finished {
                    started: 11,
                    outcome: "compacted".into(),
                    retry: false,
                },
            ),
            0,
        );
        app.update(at(13, compaction()), 0);
        app.update(at(14, Kind::Interrupted { started: 13 }), 0);
        assert!(
            text(&app).contains("the compaction was cut short by a restart"),
            "{}",
            text(&app)
        );
        key(&mut app, "C-r");
        assert_eq!(app.take_requests(), [Request::Retry]);
    }

    /// A compaction's summary is not drawn as it streams; it arrives
    /// folded, marked as standing only when it does (DESIGN.md §14).
    #[test]
    fn a_summary_is_shown_folded_once_whole() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        let compact = |reserved| Kind::Request {
            turn: 2,
            purpose: Purpose::Compact,
            prefix: 0,
            head: String::new(),
            bytes: 0,
            reserved,
        };
        app.update(at(3, compact(900)), 0);
        app.update(delta(3, "", "SUMMARY: so far"), 0);
        assert_eq!(app.transcript().len(), 1, "nothing drawn as it comes");
        app.update(at(4, reply(3, "", "SUMMARY: so far", false)), 0);
        assert_eq!(app.transcript().len(), 2);
        let shown = app.transcript().message(1).unwrap();
        assert_eq!(shown.section_text(1), Some("SUMMARY: so far"));
        let shown = text(&app);
        assert!(
            shown.contains("compacted") && !shown.contains("not compacted"),
            "{shown}"
        );
        app.update(at(5, compact(900)), 0);
        // Whole, but cut short at its `max_tokens`.
        let mut cut = reply(5, "", "SUMMARY: half", false);
        if let Kind::Assistant { finish, .. } = &mut cut {
            *finish = "length".into();
        }
        app.update(at(6, cut), 0);
        let last = app.transcript().message(2).unwrap();
        assert_eq!(
            last.section_text(0),
            Some("this summary does not stand; the model's view is as it was")
        );
    }

    /// The person's message shows as typed, its code styled: its lines
    /// kept, accidental Markdown left as it is, a copy the text as typed.
    #[test]
    fn the_persons_text_shows_as_typed_with_its_code_styled() {
        let mut app = app();
        let typed = "see `x` and **y**\n- a\n# b";
        app.update(user(1, typed), 0);
        let shown = text(&app);
        for row in ["see x and **y**", "- a", "# b"] {
            assert!(shown.contains(row), "{row}: {shown}");
        }
        let last = app.transcript().len() - 1;
        let message = app.transcript().message(last).unwrap();
        assert_eq!(message.section_text(0), Some(typed));
        assert_eq!(&*app.transcript().message_text(last).unwrap(), typed);
    }

    /// The person's messages sit on the right, a bubble in from the
    /// edge, and replies across the list on the paper, each with its
    /// event's time, in the window's zone, and the whole date its
    /// tooltip; a streamed reply gets its time as it settles; a notice is
    /// a divider across the list, its header ruled.
    #[test]
    fn messages_sit_on_their_sides_with_their_times() {
        let mut app = app();
        let stamped = |seq, time, kind| Update::Up(Up::Event(Event { seq, time, kind }));
        let user = Kind::User {
            pictures: Vec::new(),
            delivery: String::new(),
            text: "hello".into(),
        };
        app.update(stamped(1, 1_760_000_000, user), 0);
        app.update(
            at(
                2,
                Kind::Started {
                    effect: crate::store::Effect::Turn,
                    of: 1,
                },
            ),
            0,
        );
        app.update(at(3, request(2, 900)), 0);
        app.update(delta(3, "", "hi"), 0);
        assert!(text(&app).contains("08:53") && !text(&app).contains("08:54"));
        app.update(stamped(4, 1_760_000_060, reply(3, "", "hi", false)), 0);
        app.update(
            stamped(
                5,
                1_760_000_120,
                Kind::Notice {
                    text: "a notice".into(),
                },
            ),
            0,
        );
        let shown = text(&app);
        assert!(
            shown.contains("08:53") && shown.contains("08:54"),
            "{shown}"
        );
        assert!(!shown.contains("08:55"), "a notice has none: {shown}");
        let headers: Vec<Rect> = app
            .transcript
            .shown()
            .filter(|(_, shown)| matches!(shown, td_ui::messages::Shown::Header { .. }))
            .map(|(rect, _)| rect)
            .collect();
        let list = app.transcript.rect();
        let view_right = list.x + i64::from(list.width) - 16;
        let [mine, reply, notice] = headers[..] else {
            panic!("three headers: {headers:?}");
        };
        // Mine a bubble on the right, in from the edge; the reply and the
        // notice across the list.
        assert_eq!(mine.x + i64::from(mine.width), view_right - 8);
        assert!(mine.x > list.x);
        for across in [reply, notice] {
            assert_eq!(
                (across.x, across.x + i64::from(across.width)),
                (list.x, view_right)
            );
        }
        // The reply's header on the paper, unbanded and unruled; the
        // notice a divider labelled by what it is, ruled.
        assert_eq!(app.transcript().message(2).unwrap().label(), "notice");
        let mut draws = Vec::new();
        app.transcript
            .emit(app.surface.bounds(), &mut |draw| draws.push(draw));
        let last_fill = |(x, y): (i64, i64)| {
            draws.iter().rev().find_map(|draw| match draw.primitive {
                Primitive::Fill { rect, color }
                    if rect.contains(x, y) && draw.clip.contains(x, y) =>
                {
                    Some(color)
                }
                _ => None,
            })
        };
        assert_eq!(last_fill((reply.x + 2, reply.y + 2)), Some(PAPER));
        assert_eq!(last_fill((reply.x + 2, reply.y)), Some(PAPER));
        let middle = notice.y + i64::from(notice.height) / 2;
        assert_eq!(last_fill((notice.x + 2, notice.y + 2)), Some(PAPER));
        assert_eq!(
            last_fill((notice.x + 20 * td_ui::CELL_WIDTH as i64, middle)),
            Some(BORDER)
        );
        assert_ne!(
            last_fill((
                reply.x + 20 * td_ui::CELL_WIDTH as i64,
                reply.y + i64::from(reply.height) / 2
            )),
            Some(BORDER)
        );
        // The time before mine, its tooltip the whole date.
        let cell = td_ui::CELL_WIDTH as i64;
        assert!(app.transcript.hover(Some((mine.x - 3 * cell, mine.y + 6))));
        let tip = app.transcript.tip().unwrap();
        assert_eq!(
            (tip.target, tip.text),
            (Target::Time, "2025-10-09 08:53:20")
        );
        // Rested on, its tooltip shows the whole date.
        app.motion(Some((mine.x - 3 * cell, mine.y + 6)));
        app.tick(1_000);
        app.tick(1_500);
        assert!(text(&app).contains("2025-10-09 08:53:20"), "{}", text(&app));
    }

    /// A reply that ends `tool_calls` without calls says so, as any end
    /// other than `stop` does; with calls it is the usual end, unsaid.
    #[test]
    fn a_reply_says_an_unusual_end() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(at(3, request(2, 900)), 0);
        app.update(
            at(
                4,
                Kind::Assistant {
                    request: 3,
                    content: Some("odd".into()),
                    reasoning: None,
                    details: None,
                    finish: "tool_calls".into(),
                    incomplete: false,
                    calls: Vec::new(),
                },
            ),
            0,
        );
        let shown = text(&app);
        assert!(shown.contains("tool_calls"), "{shown}");
        // A reply logged without a stream lies on the paper too: its
        // header unbanded.
        let header = app
            .transcript
            .shown()
            .filter(|(_, shown)| matches!(shown, td_ui::messages::Shown::Header { message: 1 }))
            .map(|(rect, _)| rect)
            .next()
            .unwrap();
        let mut ground = None;
        app.transcript.emit(app.surface.bounds(), &mut |draw| {
            if let Primitive::Fill { rect, color } = draw.primitive {
                if rect.contains(header.x + 2, header.y + 2) {
                    ground = Some(color);
                }
            }
        });
        assert_eq!(ground, Some(PAPER));
    }

    /// Deltas draw the reply into one message as they come; the logged
    /// reply then settles it, kept as drawn (its reasoning left as the
    /// human opened it) when it matches, replaced when it does not.
    #[test]
    fn a_streamed_reply_is_drawn_as_it_comes_and_settled_once_logged() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(at(3, request(2, 900)), 0);
        app.update(delta(3, "the person ", ""), 0);
        app.update(delta(3, "greets", "hi "), 0);
        app.update(delta(3, "", "there"), 0);
        assert_eq!(app.transcript().len(), 2, "the message and one reply");
        let drawn = app.transcript().message(1).unwrap();
        assert_eq!(drawn.section_text(0), Some("the person greets"));
        assert_eq!(drawn.section_text(1), Some("hi there"));
        assert!(text(&app).contains("streaming"), "{}", text(&app));
        app.transcript.set_section_collapsed(1, 0, false).unwrap();
        app.update(at(4, reply(3, "the person greets", "hi there", false)), 0);
        assert_eq!(app.transcript().len(), 2);
        let shown = text(&app);
        assert!(!shown.contains("streaming"), "{shown}");
        assert!(shown.contains("the person greets"), "still open: {shown}");
        // Text before reasoning: drawn again with its reasoning first; a
        // reply cut short keeps what was drawn, marked incomplete.
        turn(&mut app, 5, "again");
        app.update(at(7, request(6, 900)), 0);
        app.update(delta(7, "", "par"), 0);
        app.update(delta(7, "late thought", "tial"), 0);
        let drawn = app.transcript().message(3).unwrap();
        assert_eq!(drawn.section_text(0), Some("late thought"));
        assert_eq!(drawn.section_text(1), Some("partial"));
        app.update(at(8, reply(7, "late thought", "partial", true)), 0);
        assert!(text(&app).contains("incomplete"), "{}", text(&app));
        assert_eq!(app.transcript().len(), 4);
        // Opened mid-stream, the window drew only the end: the logged
        // reply replaces it whole.
        turn(&mut app, 9, "once more");
        app.update(at(11, request(10, 900)), 0);
        app.update(delta(11, "", "the end"), 0);
        app.update(
            at(
                12,
                reply(11, "all of it", "from the start to the end", false),
            ),
            0,
        );
        let settled = app.transcript().message(5).unwrap();
        assert_eq!(settled.section_text(1), Some("from the start to the end"));
        // A process that fails mid-stream, not restarted, leaves what was
        // drawn, marked; a later delta of its request starts nothing.
        turn(&mut app, 13, "last");
        app.update(at(15, request(14, 900)), 0);
        app.update(delta(15, "", "half"), 0);
        assert!(text(&app).contains("streaming"), "{}", text(&app));
        app.update(Update::Failed { reason: "x".into() }, 0);
        let shown = text(&app);
        assert!(!shown.contains("streaming"), "{shown}");
        assert!(shown.contains("interrupted"), "{shown}");
        assert_eq!(app.transcript().len(), 8);
    }

    /// A reply is drawn as Markdown as it streams, whole each time, so a
    /// delimiter that closes later restyles what came before; its copy is
    /// the Markdown; a click on a link asks the window to open it.
    #[test]
    fn a_reply_is_drawn_as_markdown_and_its_links_open() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(at(3, request(2, 900)), 0);
        app.update(delta(3, "thinking", "**bo"), 0);
        assert!(text(&app).contains("**bo"), "{}", text(&app));
        app.update(delta(3, "", "ld** see [docs](https://e.x/d)"), 0);
        let shown = text(&app);
        assert!(shown.contains("bold see docs"), "{shown}");
        assert!(!shown.contains("**"), "{shown}");
        let source = "**bold** see [docs](https://e.x/d)";
        let drawn = app.transcript().message(1).unwrap();
        assert_eq!(drawn.section_text(1), Some(source));
        // The link under the pointer is named by its tip; a click there
        // asks for it to be opened.
        let row = app
            .transcript()
            .shown()
            .find_map(|(rect, shown)| match shown {
                td_ui::messages::Shown::Text { text, .. } if text.contains("docs") => Some(rect),
                _ => None,
            })
            .unwrap();
        let y = row.y + 2;
        let x = (row.x..row.x + i64::from(row.width))
            .find(|&x| {
                app.motion(Some((x, y)));
                app.transcript()
                    .tip()
                    .is_some_and(|tip| matches!(tip.target, Target::Link { .. }))
            })
            .unwrap();
        assert_eq!(app.transcript().tip().unwrap().text, "https://e.x/d");
        app.take_requests();
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            app.input(
                Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: false,
                    follow: false,
                },
                &mut NoClipboard,
            );
        }
        assert_eq!(
            app.take_requests(),
            [Request::OpenLink("https://e.x/d".into())]
        );
        // Logged as drawn, it settles as it is.
        app.update(at(4, reply(3, "thinking", source, false)), 0);
        let shown = text(&app);
        assert!(
            shown.contains("bold see docs") && !shown.contains("**"),
            "{shown}"
        );
        assert_eq!(app.transcript().len(), 2);
        // A reply first seen in the log is drawn as Markdown too.
        turn(&mut app, 5, "again");
        app.update(at(7, request(6, 900)), 0);
        app.update(at(8, reply(7, "", "- *one*\n- two", false)), 0);
        let shown = text(&app);
        assert!(shown.contains("one") && shown.contains("two"), "{shown}");
        assert!(
            !shown.contains("*one*") && !shown.contains("- two"),
            "{shown}"
        );
    }

    /// A long streaming reply is drawn again by the clock, at most once a
    /// `RESTYLE_MS`, not at each delta.
    #[test]
    fn a_long_streaming_reply_is_drawn_by_the_clock() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(at(3, request(2, 900)), 0);
        let long = "word ".repeat(RESTYLE_EAGER_BYTES / 5 + 1);
        app.tick(1_000);
        app.update(delta(3, "", &long), 0);
        let drawn = |app: &App| {
            app.transcript()
                .message(1)
                .and_then(|m| m.section_text(0))
                .map(str::len)
        };
        assert_eq!(drawn(&app), Some(long.len()), "the first delta draws");
        app.update(delta(3, "", " **more**"), 0);
        assert_eq!(drawn(&app), Some(long.len()), "waits for the clock");
        app.tick(1_000 + RESTYLE_MS - 1);
        assert_eq!(drawn(&app), Some(long.len()));
        app.tick(1_000 + RESTYLE_MS);
        assert_eq!(drawn(&app), Some(long.len() + " **more**".len()));
        let shown = text(&app);
        assert!(
            shown.contains("more") && !shown.contains("**"),
            "restyled: {shown}"
        );
    }

    /// A streaming reply past what styled text holds is drawn again as
    /// written and appended to from then on, not cut short; a process
    /// that dies first draws the text that waited for the clock.
    #[test]
    fn a_streaming_reply_past_styled_text_goes_on_plain() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(at(3, request(2, 900)), 0);
        app.update(delta(3, "thinking", "**a** "), 0);
        // Lines enough to pass the styled text's records.
        let lines = "a\n".repeat(td_ui::rich::MAX_RECORDS / 2);
        app.transcript.set_collapsed(1, true).unwrap();
        app.update(delta(3, "", &lines), 0);
        app.tick(RESTYLE_MS);
        let whole = format!("**a** {lines}");
        let drawn = |app: &App| {
            app.transcript()
                .message(1)
                .and_then(|m| m.section_text(1))
                .map(str::to_string)
        };
        assert_eq!(drawn(&app).as_deref(), Some(whole.as_str()));
        assert_eq!(
            app.transcript().message(1).unwrap().section_text(0),
            Some("thinking")
        );
        app.update(delta(3, "", "end"), 0);
        assert_eq!(drawn(&app), Some(format!("{whole}end")));
        assert!(
            app.transcript().message(1).unwrap().is_collapsed(),
            "folded as left"
        );
        let shown = text(&app);
        assert!(!shown.contains("cut short"), "{shown}");
        // The append itself shows it plain: a styled section refuses one.
        // Text waiting for the clock when the process dies is drawn.
        turn(&mut app, 5, "again");
        app.update(at(7, request(6, 900)), 0);
        let long = "word ".repeat(RESTYLE_EAGER_BYTES / 5 + 1);
        app.update(delta(7, "", &long), 0);
        app.update(delta(7, "", "tail"), 0);
        app.update(Update::Failed { reason: "x".into() }, 0);
        let last = app.transcript().len() - 1;
        assert_eq!(
            app.transcript().message(last).unwrap().section_text(0),
            Some(format!("{long}tail").as_str())
        );
    }

    /// A transcript at its limit mid-stream makes room as a pushed message
    /// does, and a reply it still cannot hold is marked, not left streaming.
    #[test]
    fn a_stream_at_the_transcripts_limit_makes_room() {
        let mut app = app();
        // Messages of just under half a mebibyte, each held as its source
        // and its styled text: the transcript's 16 MiB all but full.
        let big = "x".repeat((messages::MAX_TEXT_BYTES - 1024) / 2);
        let empty = app.transcript().storage_bytes();
        app.update(user(1, &big), 0);
        let cost = app.transcript().storage_bytes() - empty;
        let full = (messages::MAX_TOTAL_BYTES / cost) as u64;
        for seq in 2..=full {
            app.update(user(seq, &big), 0);
        }
        assert_eq!(app.transcript().len() as u64, full);
        turn(&mut app, full + 1, "hello");
        let request = full + 3;
        app.update(at(request, self::request(full + 2, 900)), 0);
        let piece = "y".repeat(64 * 1024);
        for _ in 0..8 {
            app.update(delta(request, "", &piece), 0);
        }
        // A reply this long is drawn by the clock.
        app.tick(RESTYLE_MS);
        assert!(app.transcript().len() as u64 <= full, "evicted");
        let last = app.transcript().len() - 1;
        let whole = piece.repeat(8);
        assert_eq!(
            app.transcript().message(last).unwrap().section_text(0),
            Some(whole.as_str()),
            "drawn whole"
        );
        app.update(at(request + 1, reply(request, "", &whole, false)), 0);
        assert_eq!(app.transcript().len() - 1, last, "kept as drawn");
        let shown = text(&app);
        assert!(!shown.contains("streaming"), "settled");
        assert!(!shown.contains("cut short"), "settled");
    }

    /// While a turn runs the status row says Escape stops it, and
    /// Conversation → Stop turn does what Escape does; messages sent and
    /// not yet taken show under the transcript until taken.
    #[test]
    fn a_running_turn_can_be_seen_stopped_and_written_to() {
        let mut app = app();
        assert!(!app.status_line().contains("Escape stops"));
        app.menu_action(menu::Action::Stop);
        assert!(app.take_requests().is_empty());
        turn(&mut app, 1, "hello");
        assert!(app.status_line().contains("running | Escape stops"));
        app.menu_action(menu::Action::Stop);
        assert_eq!(app.take_requests(), [Request::Interrupt]);
        assert_eq!(app.notice(), Some("interrupting the turn"));
        let before = app.regions.unwrap().transcript.height;
        app.set_queued(vec!["\n  and also\u{1b} this\nmore".into()]);
        assert_eq!(app.queued_lines(), ["queued: and also<U+001B> this"]);
        assert!(app.regions.unwrap().transcript.height < before);
        assert!(text(&app).contains("queued: and also"));
        app.set_queued((0..5).map(|n| format!("m{n}")).collect());
        assert_eq!(
            app.queued_lines(),
            ["queued: m0", "queued: m1", "\u{2026} 3 more queued",]
        );
        app.set_queued(Vec::new());
        assert!(app.queued_lines().is_empty());
        assert_eq!(app.regions.unwrap().transcript.height, before);
    }

    /// A long question and option wrap to the strip, a question at most
    /// six rows of it.
    #[test]
    fn a_long_question_wraps_to_the_strip() {
        assert_eq!(
            wrap_words("question:", "one two three four", 20, 6),
            ["question: one two", "  three four"]
        );
        assert_eq!(
            wrap_words("  2.", "alpha beta gamma delta", 14, 2),
            ["  2. alpha", "    beta gamma …"]
        );
        // A word wider than a row is broken across rows.
        assert_eq!(
            wrap_words("q:", "averyveryverylongword", 12, 3),
            ["q: averyvery", "  verylongw", "  ord"]
        );
        let mut app = app();
        app.question(Asked {
            conversation: id(1),
            call: 1,
            question: "word ".repeat(120),
            options: vec!["x ".repeat(100)],
        });
        let lines = app.question_lines();
        assert_eq!(lines.len(), 6 + 2 + 1, "{lines:?}");
        assert!(lines[5].ends_with('…'), "{lines:?}");
        assert!(lines.iter().all(|l| l.chars().count() < 200), "{lines:?}");
    }

    /// A question the open conversation's model asks shows above the
    /// composer with its options numbered and how to answer; another
    /// conversation's row says it asks; a withdrawal takes either away.
    #[test]
    fn a_question_shows_above_the_composer_until_withdrawn() {
        let mut app = app();
        let before = app.regions.unwrap().transcript.height;
        app.question(Asked {
            conversation: id(1),
            call: 4,
            question: "Which branch\n should I\tuse?".into(),
            options: vec!["main".into(), "next\u{1b}".into()],
        });
        assert_eq!(
            app.question_lines(),
            [
                "question: Which branch should I use?",
                "  1. main",
                "  2. next<U+001B>",
                "  send an option's number, or write your own answer; Escape stops the turn",
            ]
        );
        assert!(app.regions.unwrap().transcript.height < before);
        assert!(text(&app).contains("question: Which branch"));
        app.question(Asked {
            conversation: id(3),
            call: 9,
            question: "Go on?".into(),
            options: Vec::new(),
        });
        let says = |app: &App, of: u8| {
            let at = row_of(app, &Item::Conversation(id(of)));
            app.cell(at, 0)
                .text()
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(says(&app, 3), "?");
        app.withdraw(&id(1), Some(4));
        assert!(app.question_lines().is_empty());
        assert_eq!(app.regions.unwrap().transcript.height, before);
        // Opened, the other's shows, and goes with its process.
        app.set_active(id(3));
        assert_eq!(
            app.question_lines(),
            [
                "question: Go on?",
                "  write your answer and send it; Escape stops the turn",
            ]
        );
        app.withdraw(&id(3), None);
        assert!(app.question_lines().is_empty());
        assert_ne!(says(&app, 3), "?");
    }

    /// C-Up and C-Down show the person's own messages in turn, from the
    /// end, passing over the rest, and say when there is none further;
    /// the keyboard stays in the composer.
    #[test]
    fn c_up_and_c_down_step_through_the_persons_messages() {
        let mut app = app();
        app.update(user(1, "first"), 0);
        app.update(
            at(
                2,
                Kind::Notice {
                    text: "between".into(),
                },
            ),
            0,
        );
        app.update(user(3, "second"), 0);
        app.update(
            at(
                4,
                Kind::Notice {
                    text: "after".into(),
                },
            ),
            0,
        );
        let focus = app.focus();
        let focused = |app: &App| {
            app.transcript()
                .focused_message()
                .and_then(|index| app.transcript().message_text(index).ok())
                .map(|text| text.to_string())
        };
        key(&mut app, "C-Down");
        assert_eq!(app.notice(), Some("no later message of yours"));
        key(&mut app, "C-Up");
        assert!(focused(&app).unwrap().contains("second"));
        key(&mut app, "C-Up");
        assert!(focused(&app).unwrap().contains("first"));
        key(&mut app, "C-Up");
        assert_eq!(app.notice(), Some("no earlier message of yours"));
        assert!(focused(&app).unwrap().contains("first"));
        key(&mut app, "C-Down");
        assert!(focused(&app).unwrap().contains("second"));
        key(&mut app, "C-Down");
        assert_eq!(app.notice(), Some("no later message of yours"));
        assert_eq!(app.focus(), focus);
        // From a focused message not the person's: the nearest of theirs
        // each way.
        app.transcript.focus_on(1);
        key(&mut app, "C-Up");
        assert!(focused(&app).unwrap().contains("first"));
        app.transcript.focus_on(1);
        key(&mut app, "C-Down");
        assert!(focused(&app).unwrap().contains("second"));
    }

    /// Escape is the window's while a turn runs, asking to interrupt it,
    /// and the focused widget's otherwise.
    #[test]
    fn escape_interrupts_a_running_turn_and_only_then() {
        let mut app = app();
        key(&mut app, "Escape");
        assert!(app.take_requests().is_empty());
        turn(&mut app, 1, "hello");
        key(&mut app, "Escape");
        assert_eq!(app.take_requests(), [Request::Interrupt]);
        assert_eq!(app.notice(), Some("interrupting the turn"));
        app.update(
            at(
                3,
                Kind::Finished {
                    started: 2,
                    outcome: crate::client::INTERRUPTED.into(),
                    retry: true,
                },
            ),
            0,
        );
        key(&mut app, "Escape");
        assert!(app.take_requests().is_empty());
        let shown = text(&app);
        assert!(
            shown.contains("not every provider stops generating"),
            "{shown}"
        );
        assert!(app.status_line().contains("C-r asks again"));
    }

    /// A limit the human set, reached, is neither an answer nor a
    /// failure: the message says so, and the outcome is shown.
    #[test]
    fn a_turn_a_limit_ended_is_marked_neutrally() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(at(3, request(2, cost::ONE)), 0);
        let outcome = format!(
            "{}max_cost_per_turn is $5.0000: $4.9000 is spent and this request reserves up to $0.9000. The model was asked, without tools, where the work stands; a message goes on from there",
            crate::conversation::LIMIT
        );
        app.update(
            at(
                4,
                Kind::Finished {
                    started: 2,
                    outcome,
                    retry: false,
                },
            ),
            0,
        );
        let shown = text(&app);
        assert!(shown.contains("stopped at a limit"), "{shown}");
        assert!(!shown.contains("not answered"), "{shown}");
        assert!(shown.contains("max_cost_per_turn is $5.0000"), "{shown}");
        assert!(!app.status_line().contains("C-r asks again"));
    }

    #[test]
    fn a_failed_turn_says_why_and_c_r_asks_again() {
        let mut app = app();
        turn(&mut app, 1, "hello");
        app.update(at(3, request(2, cost::ONE)), 0);
        app.update(
            at(
                4,
                Kind::Finished {
                    started: 2,
                    outcome: "error 502: bad gateway".into(),
                    retry: true,
                },
            ),
            0,
        );
        let shown = text(&app);
        assert!(shown.contains("not answered"), "{shown}");
        assert!(shown.contains("error 502: bad gateway"), "{shown}");
        assert!(app.status_line().contains("C-r asks again"));
        key(&mut app, "C-r");
        assert_eq!(app.take_requests(), [Request::Retry]);
        key(&mut app, "C-r");
        assert!(app.take_requests().is_empty(), "asked once");
        // An interrupted request counts its whole reservation.
        app.update(at(5, Kind::Interrupted { started: 3 }), 0);
        assert!(
            app.status_line().contains("cost $1.0000"),
            "{}",
            app.status_line()
        );
        // One whose usage was logged before its process died counts that
        // cost alone, not its reservation as well.
        app.update(at(6, request(2, cost::ONE)), 0);
        app.update(
            at(
                7,
                Kind::Usage {
                    request: 6,
                    tokens: cost::Tokens::default(),
                    cost: cost::ONE / 4,
                    basis: crate::store::Basis::Reported,
                },
            ),
            0,
        );
        app.update(at(8, Kind::Interrupted { started: 6 }), 0);
        assert!(
            app.status_line().contains("cost $1.2500"),
            "{}",
            app.status_line()
        );
    }

    #[test]
    fn a_conversation_left_mid_turn_shows_running_until_its_turn_ends() {
        let mut app = app();
        let state = |app: &App, n: u8| app.rows().iter().find(|r| r.id == id(n)).unwrap().state;
        turn(&mut app, 1, "hello");
        app.background(&id(3), &Update::Failed { reason: "x".into() }, 0);
        app.set_active(id(2));
        assert_eq!(state(&app, 1), RowState::Running, "left mid-turn");
        assert_eq!(state(&app, 3), RowState::Failed, "kept across a switch");
        assert_eq!(state(&app, 2), RowState::Starting);
        // A request's finish is not the turn's.
        let finished = |started| {
            at(
                9,
                Kind::Finished {
                    started,
                    outcome: "stop".into(),
                    retry: false,
                },
            )
        };
        app.background(&id(1), &finished(5), 700);
        assert_eq!(state(&app, 1), RowState::Running);
        app.background(&id(1), &finished(2), 800);
        assert_eq!(state(&app, 1), RowState::Closed, "its process is let go");
        // Adopted after its turn ended but before the window heard so:
        // the log as read says idle.
        app.set_active(id(1));
        let event = |seq, kind| Event { seq, time: 0, kind };
        app.replay(
            Ok(""),
            vec![
                event(
                    1,
                    Kind::User {
                        pictures: Vec::new(),
                        delivery: String::new(),
                        text: "hello".into(),
                    },
                ),
                event(
                    2,
                    Kind::Started {
                        effect: crate::store::Effect::Turn,
                        of: 1,
                    },
                ),
                event(
                    3,
                    Kind::Finished {
                        started: 2,
                        outcome: "replied".into(),
                        retry: false,
                    },
                ),
            ],
        );
        assert_eq!(state(&app, 1), RowState::Idle);
    }

    #[test]
    fn a_conversation_in_the_background_shows_its_state_in_its_row() {
        let mut app = app();
        let started = at(
            9,
            Kind::Started {
                effect: crate::store::Effect::Turn,
                of: 8,
            },
        );
        app.background(&id(2), &started, 500);
        let row = |app: &App| app.rows().iter().find(|r| r.id == id(2)).unwrap().clone();
        assert_eq!(row(&app).state, RowState::Running);
        app.background(
            &id(2),
            &Update::Up(Up::Title {
                title: "named".into(),
            }),
            500,
        );
        app.background(
            &id(2),
            &at(
                10,
                Kind::Finished {
                    started: 9,
                    outcome: "replied".into(),
                    retry: false,
                },
            ),
            600,
        );
        assert_eq!(row(&app).title, "named");
        assert_eq!(row(&app).activity, 600);
        assert_eq!(app.transcript().len(), 0, "nothing in the open transcript");
        // Opened again while it runs: the log as read shows it, running.
        app.set_active(id(2));
        app.replay(
            Ok(""),
            vec![
                Event {
                    seq: 8,
                    time: 0,
                    kind: Kind::User {
                        pictures: Vec::new(),
                        delivery: String::new(),
                        text: "from the log".into(),
                    },
                },
                Event {
                    seq: 9,
                    time: 0,
                    kind: Kind::Started {
                        effect: crate::store::Effect::Turn,
                        of: 8,
                    },
                },
            ],
        );
        assert_eq!(row(&app).state, RowState::Running);
        assert!(text(&app).contains("from the log"));
        // The process's copy of an event the log gave is not shown twice.
        app.update(
            at(
                8,
                Kind::User {
                    pictures: Vec::new(),
                    delivery: String::new(),
                    text: "from the log".into(),
                },
            ),
            0,
        );
        assert_eq!(app.transcript().len(), 1);
        app.background(&id(3), &Update::Failed { reason: "x".into() }, 0);
        assert_eq!(
            app.rows().iter().find(|r| r.id == id(3)).unwrap().state,
            RowState::Failed
        );
    }

    fn todo_item(content: &str, status: Status) -> TodoItem {
        TodoItem {
            content: content.into(),
            status,
        }
    }

    #[test]
    fn a_queued_message_shows_over_an_open_todo_list() {
        let mut app = app();
        let items = (0..12)
            .map(|n| todo_item(&format!("step {n}"), Status::Pending))
            .collect();
        app.update(
            at(
                1,
                Kind::Todo {
                    items,
                    cleared: false,
                },
            ),
            0,
        );
        key(&mut app, "C-t");
        app.set_queued(vec!["the late word".into()]);
        let shown = text(&app);
        assert!(shown.contains("sending: the late word"), "{shown}");
    }

    #[test]
    fn the_todo_list_shows_above_the_composer_collapsed_to_its_item_in_progress() {
        let mut app = app();
        let before = app.regions.unwrap().transcript.height;
        key(&mut app, "C-t");
        assert!(app.notice().unwrap().contains("no todo list"));
        app.update(
            at(
                1,
                Kind::Todo {
                    items: vec![
                        todo_item("Read the design", Status::Done),
                        todo_item("Write the tests", Status::InProgress),
                        todo_item("Land it", Status::Pending),
                    ],
                    cleared: false,
                },
            ),
            0,
        );
        let regions = app.regions.unwrap();
        assert!(regions.todo.height > 0 && regions.transcript.height < before);
        assert_eq!(
            regions.todo.y + i64::from(regions.todo.height),
            regions.composer.y
        );
        assert_eq!(
            app.todo_lines(),
            ["todo 1/3: [>] Write the tests | C-t shows all, C-S-t clears"]
        );
        assert!(text(&app).contains("[>] Write the tests"), "drawn");
        key(&mut app, "C-t");
        assert_eq!(
            app.todo_lines(),
            ["[x] Read the design", "[>] Write the tests", "[ ] Land it"]
        );
        assert!(app.regions.unwrap().todo.height > regions.todo.height);
        key(&mut app, "C-S-t");
        assert_eq!(app.take_requests(), [Request::ClearTodo]);
        app.update(
            at(
                2,
                Kind::Todo {
                    items: Vec::new(),
                    cleared: true,
                },
            ),
            0,
        );
        assert!(app.todo().is_empty());
        assert_eq!(app.regions.unwrap().todo.height, 0);
        assert_eq!(app.regions.unwrap().transcript.height, before);
        assert!(text(&app).contains("you cleared the todo list"));
        // Nothing to clear asks nothing.
        key(&mut app, "C-S-t");
        assert!(app.take_requests().is_empty());
    }

    #[test]
    fn c_s_p_pauses_and_resumes_and_the_list_says_paused() {
        let mut app = app();
        app.update(
            Update::Up(Up::Hello {
                title: "t".into(),
                torn: None,
                interrupted: Vec::new(),
                paused: false,
                prefix: Some(String::new()),
                last: 0,
            }),
            0,
        );
        key(&mut app, "C-S-p");
        assert_eq!(app.take_requests(), [Request::Pause(true)]);
        app.update(at(1, Kind::Pause { paused: true }), 0);
        assert!(
            app.status_line().starts_with("paused"),
            "{}",
            app.status_line()
        );
        assert_eq!(app.directory()[0].state, "paused");
        assert!(text(&app).contains("messages from other conversations wait"));
        key(&mut app, "C-S-p");
        assert_eq!(app.take_requests(), [Request::Pause(false)]);
        app.update(at(2, Kind::Pause { paused: false }), 0);
        assert!(
            app.status_line().starts_with("idle"),
            "{}",
            app.status_line()
        );
        // A conversation in the background that pauses shows it in its row.
        app.background(&id(2), &at(5, Kind::Pause { paused: true }), 0);
        let row = app.rows().iter().find(|r| r.id == id(2)).unwrap();
        assert_eq!(row.word(), "paused");
        let entry = app.directory().into_iter().find(|e| e.id == id(3)).unwrap();
        assert_eq!(
            entry.state, "idle",
            "a closed conversation is idle to the tools"
        );
    }

    #[test]
    fn messages_tool_calls_and_results_show_in_the_transcript() {
        let mut app = app();
        // Each call and result whole, as Show tool activity draws them.
        app.show_activity = true;
        app.update(
            at(
                1,
                Kind::Message {
                    delivery: "d".into(),
                    from: id(3),
                    role: Role::Conversation,
                    text: "the build is green".into(),
                    status: Some("done".into()),
                    held: Some(Held::Budget),
                },
            ),
            0,
        );
        app.update(
            at(
                2,
                Kind::Started {
                    effect: crate::store::Effect::Turn,
                    of: 1,
                },
            ),
            0,
        );
        app.update(at(3, request(2, 0)), 0);
        app.update(
            at(
                4,
                Kind::Assistant {
                    request: 3,
                    content: None,
                    reasoning: None,
                    details: None,
                    finish: "tool_calls".into(),
                    incomplete: false,
                    calls: vec![crate::store::Call {
                        id: "c1".into(),
                        name: "history_search".into(),
                        arguments: "{\"query\":\"green\"}".into(),
                    }],
                },
            ),
            0,
        );
        app.update(
            at(
                5,
                Kind::ToolResult {
                    reply: 4,
                    id: "c1".into(),
                    name: "history_search".into(),
                    call: 0,
                    content: "No event matches.".into(),
                    error: true,
                    kept: None,
                    digest: None,
                    digests: Vec::new(),
                    pictures: Vec::new(),
                },
            ),
            0,
        );
        let shown = text(&app);
        for said in [
            "report (done) from title 3",
            "the build is green",
            "held: wake budget",
            "running",
            "history_search({\"query\":\"green\"})",
            "tool history_search",
            "No event matches.",
            "error",
        ] {
            assert!(shown.contains(said), "{said} in {shown}");
        }
        // A reply of calls alone has no body and no verdict: its calls
        // say what it did.
        assert!(
            !shown.contains("(tool calls)") && !shown.contains("tool_calls"),
            "{shown}"
        );
        assert_eq!(app.transcript().message(1).unwrap().sections(), 1);
        // A notice in the background is said in the status row.
        app.background(
            &id(2),
            &at(
                9,
                Kind::Notice {
                    text: crate::wake::notice(),
                },
            ),
            0,
        );
        assert!(app
            .notice()
            .unwrap()
            .starts_with("title 2: messages from other"));
    }

    /// A tool's pictures show with its result, and folded, under its
    /// name; with no store to read them, a line says so.
    #[test]
    fn a_tools_pictures_show_with_its_result_folded_or_not() {
        let result = |seq: u64| {
            at(
                seq,
                Kind::ToolResult {
                    reply: 1,
                    id: "c1".into(),
                    name: "mcp__shot__take".into(),
                    call: 0,
                    content: "took [tool image 1]".into(),
                    error: false,
                    kept: None,
                    digest: None,
                    digests: Vec::new(),
                    pictures: vec![crate::picture::Reference {
                        digest: "a".repeat(64),
                        mime: crate::picture::PNG,
                        width: 2,
                        height: 1,
                        bytes: 73,
                        label: "tool image 1".into(),
                    }],
                },
            )
        };
        for activity in [true, false] {
            let mut app = app();
            app.show_activity = activity;
            app.update(result(2), 0);
            let shown = text(&app);
            assert!(shown.contains("tool mcp__shot__take"), "{shown}");
            assert!(
                shown.contains("[tool image 1] is not shown: no store to read it from"),
                "{shown}"
            );
            assert_eq!(shown.contains("took [tool image 1]"), activity, "{shown}");
        }
    }

    #[test]
    fn a_streamed_reply_that_calls_tools_shows_its_calls_once_logged() {
        let mut app = app();
        turn(&mut app, 1, "plan");
        app.update(at(3, request(2, 0)), 0);
        app.update(delta(3, "", "I will plan."), 0);
        app.update(
            at(
                4,
                Kind::Assistant {
                    request: 3,
                    content: Some("I will plan.".into()),
                    reasoning: None,
                    details: None,
                    finish: "tool_calls".into(),
                    incomplete: false,
                    calls: vec![crate::store::Call {
                        id: "c1".into(),
                        name: "todo_write".into(),
                        arguments: "{\"items\":[]}".into(),
                    }],
                },
            ),
            0,
        );
        let shown = text(&app);
        // Folded to the step's line, the calls behind it.
        assert!(shown.contains("todo_write"), "{shown}");
        assert!(!shown.contains("todo_write({"), "{shown}");
        assert_eq!(shown.matches("I will plan.").count(), 1, "{shown}");
        // A frame that comes after the reply is shown whole, as one can
        // after a redraw read the log, draws nothing.
        let drawn = app.transcript().len();
        app.update(delta(3, "", " late"), 0);
        assert_eq!(app.transcript().len(), drawn);
        assert!(!text(&app).contains("late"));
    }

    /// By default a step is its text and one folded line for its calls;
    /// a result says only that it failed, a mode's approval nothing, and
    /// a reply with no text stands on its reasoning's summary. Show tool
    /// activity asks for the transcript again (DESIGN.md §4).
    #[test]
    fn a_steps_tool_activity_is_one_folded_line_by_default() {
        let mut app = app();
        turn(&mut app, 1, "fix it");
        app.update(at(3, request(2, 0)), 0);
        let call = |id: &str, name: &str, arguments: &str| crate::store::Call {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        };
        app.update(
            at(
                4,
                Kind::Assistant {
                    request: 3,
                    content: None,
                    reasoning: Some("First the parser.\n\nNow read both files.".into()),
                    details: None,
                    finish: "tool_calls".into(),
                    incomplete: false,
                    calls: vec![
                        call("c1", "read_file", r#"{"path":"/w/a.rs"}"#),
                        call("c2", "read_file", r#"{"path":"/w/b.rs"}"#),
                        call(
                            "c3",
                            "edit_file",
                            r#"{"path":"/w/a.rs","old_string":"x","new_string":"y\nz"}"#,
                        ),
                    ],
                },
            ),
            0,
        );
        let result = |seq, id: &str, name: &str, content: &str, error| {
            at(
                seq,
                Kind::ToolResult {
                    reply: 4,
                    id: id.into(),
                    name: name.into(),
                    call: 0,
                    content: content.into(),
                    error,
                    kept: None,
                    digest: None,
                    digests: Vec::new(),
                    pictures: Vec::new(),
                },
            )
        };
        app.update(result(5, "c1", "read_file", "     1\tfn a() {}", false), 0);
        app.update(
            at(
                6,
                Kind::Approval {
                    call: 0,
                    outcome: "allow".into(),
                    by: "classifier".into(),
                    probabilities: None,
                    reason: None,
                },
            ),
            0,
        );
        app.update(
            result(
                7,
                "c3",
                "edit_file",
                "/w/a.rs changed since it was read\nmore",
                true,
            ),
            0,
        );
        app.update(
            at(
                8,
                Kind::Approval {
                    call: 2,
                    outcome: "deny".into(),
                    by: "rule".into(),
                    probabilities: None,
                    reason: None,
                },
            ),
            0,
        );
        app.update(
            at(
                9,
                Kind::Approval {
                    call: 1,
                    outcome: "allow".into(),
                    by: "human".into(),
                    probabilities: None,
                    reason: None,
                },
            ),
            0,
        );
        let shown = text(&app);
        for said in [
            "approval: deny, decided by rule",
            "approval: allow, decided by human",
            "Now read both files.",
            "read 2 files · edited a.rs (+2 −1)",
            "tool edit_file failed: /w/a.rs changed since it was read",
        ] {
            assert!(shown.contains(said), "{said} in {shown}");
        }
        for unsaid in [
            "(tool calls)",
            "read_file({",
            "fn a() {}",
            "decided by classifier",
            "tool read_file",
            "+z",
        ] {
            assert!(!shown.contains(unsaid), "{unsaid} in {shown}");
        }
        // Shown, the transcript is asked for again; the menu item checks.
        assert!(!app.shows_activity());
        app.menu_action(menu::Action::ShowActivity);
        assert!(app.shows_activity());
        assert!(app.take_requests().contains(&Request::Redraw));
    }

    #[test]
    fn a_window_too_small_for_the_split_says_so() {
        let surface = Surface::new(200, 200, Scale::default()).unwrap();
        let app = App::new(surface, None, Mode::Auto).unwrap();
        assert!(text(&app).contains("too small"));
    }

    const KEY: &str = crate::keydialog::tests::KEY;
    const PATH: &str = "/home/me/.config/td-agent/openrouter.key";

    fn press(app: &mut App, x: i64, y: i64) {
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            app.input(
                Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: false,
                    follow: false,
                },
                &mut NoClipboard,
            );
        }
    }

    /// The app with the key dialog open from the File menu.
    fn keyless() -> App {
        let mut app = app();
        app.set_key_path(Some(PATH.into()));
        app.set_keyed(false);
        key(&mut app, "F10");
        // Set OpenRouter key…, below New conversation… and the two
        // template items.
        for _ in 0..3 {
            key(&mut app, "Down");
        }
        key(&mut app, "Return");
        assert!(app.dialog().is_some());
        app
    }

    /// Everything the window shows or says of itself.
    fn said(app: &App) -> String {
        format!(
            "{}\n{}\n{}\n{:?}",
            text(app),
            app.status_line(),
            app.log.texts().collect::<Vec<_>>().join("\n"),
            app.dialog()
        )
    }

    #[test]
    fn the_bar_shows_file_and_the_split_lies_under_it() {
        let app = app();
        assert!(text(&app).starts_with(" File"), "{}", text(&app));
        let regions = app.regions.unwrap();
        assert_eq!(regions.list.y, ROW as i64);
        assert_eq!(
            regions.status.y + i64::from(regions.status.height),
            app.surface.height as i64
        );
    }

    /// Where conversation `n`'s row is drawn in the list.
    fn row_at(app: &App, n: u8) -> (i64, i64) {
        let index = row_of(app, &Item::Conversation(id(n)));
        let at = app.list.model().find(index).unwrap();
        let rect = app.list.geometry().unwrap().row(at).unwrap();
        (rect.x + 8, rect.y + 4)
    }

    fn context(app: &mut App, (x, y): (i64, i64)) {
        app.input(Input::Context { x, y }, &mut NoClipboard);
    }

    /// The list's rows as depth and first column, in order.
    fn tree(app: &App) -> Vec<(u16, String)> {
        app.list
            .model()
            .rows()
            .iter()
            .map(|r| (r.depth, app.cell(r.id, 0).text().to_string()))
            .collect()
    }

    /// The list is a tree of what conversations start from (DESIGN.md
    /// §4): Empty, Directory… and each template in its configured order,
    /// then a template no longer configured that a conversation names,
    /// then no workspace; each conversation under its own, the most
    /// recently active first; a group a press on starts one.
    #[test]
    fn the_list_is_a_tree_of_what_conversations_start_from() {
        let mut app = app();
        app.set_templates(vec![("notes".into(), false), ("td".into(), true)]);
        let mut template = |n: u8, activity: u64, workspace: Workspace| {
            app.add_row(Row {
                workspace: Some(workspace),
                ..row(n, activity)
            });
        };
        template(4, 200, Workspace::Template("notes".into()));
        template(5, 10, Workspace::Template("gone".into()));
        template(6, 20, Workspace::Scratch);
        template(7, 300, Workspace::Template("notes".into()));
        let depth = |n: u16, s: &str| (n, s.to_string());
        assert_eq!(
            tree(&app),
            [
                depth(0, "Empty"),
                depth(1, "title 6"),
                depth(0, "Directory…"),
                depth(0, "notes"),
                depth(1, "title 7"),
                depth(1, "title 4"),
                depth(0, "td"),
                depth(0, "gone (not configured)"),
                depth(1, "title 5"),
                depth(0, "No workspace"),
                depth(1, "… title 1"),
                depth(1, "title 3"),
                depth(1, "title 2"),
            ]
        );
        assert_eq!(app.list.model().columns().len(), 1);
        let notes = row_of(&app, &Item::Group(Group::Template("notes".into())));
        assert_eq!(app.cell(notes, 0).text(), "notes");
        // A press on a template's row starts a conversation from it, on
        // Empty's a scratch one, on Directory…'s the folder chooser.
        let press = |app: &mut App, group: Group| {
            let at = row_of(app, &Item::Group(group));
            let place = app.list.model().find(at).unwrap();
            let rect = app.list.geometry().unwrap().row(place).unwrap();
            for phase in [PointerPhase::Press, PointerPhase::Release] {
                app.input(
                    Input::Pointer {
                        phase,
                        x: rect.x + 40,
                        y: rect.y + 4,
                        extend: false,
                        follow: false,
                    },
                    &mut NoClipboard,
                );
            }
        };
        press(&mut app, Group::Template("td".into()));
        assert_eq!(app.take_requests(), [Request::NewFrom("td".into())]);
        press(&mut app, Group::Empty);
        assert_eq!(app.take_requests(), [Request::NewScratch(false)]);
        press(&mut app, Group::Directory);
        answer_folders(&mut app);
        assert!(app.chooser().is_some());
        key(&mut app, "Escape");
        // One no longer configured starts none, and says why.
        press(&mut app, Group::Unlisted("gone".into()));
        assert!(app.take_requests().is_empty());
        assert!(app
            .log
            .last()
            .is_some_and(|n| n.contains("template gone is no longer configured")));
        // The keyboard moves over a group without starting anything;
        // Return on one starts one.
        assert_eq!(app.focus(), Focus::List);
        let at = row_of(&app, &Item::Group(Group::Template("td".into())));
        // A heading has no state, so no lead.
        assert_eq!(app.cell(at, 0).lead(), None);
        app.list.select(Some(at), true);
        key(&mut app, "Up");
        key(&mut app, "Down");
        assert!(app.take_requests().is_empty());
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::NewFrom("td".into())]);
    }

    #[test]
    fn a_turn_that_ends_after_its_view_was_cleared_leaves_the_list_running_no_more() {
        let mut app = app();
        app.set_active(id(1));
        let said = |seq, kind| Update::Up(Up::Event(Event { seq, time: 0, kind }));
        let started = Kind::Started {
            effect: crate::store::Effect::Turn,
            of: 0,
        };
        app.update(said(1, started), 0);
        let at = row_of(&app, &Item::Conversation(id(1)));
        assert!(app.cell(at, 0).text().starts_with("▶ "));
        // What changing to a sub-agent's view does, its log then unreadable.
        app.clear_transcript();
        let finished = Kind::Finished {
            started: 1,
            outcome: "replied".into(),
            retry: false,
        };
        app.update(said(2, finished), 0);
        assert!(app.cell(at, 0).text().starts_with("○ "));
    }

    #[test]
    fn titles_use_the_list_width_and_state_prefixes_follow_updates() {
        let mut app = app();
        let title = "Review storage snapshots";
        app.book
            .rows
            .iter_mut()
            .find(|r| r.id == id(1))
            .unwrap()
            .title = title.into();
        for (state, prefix, lead) in [
            (RowState::Closed, "", None),
            (RowState::Starting, "… ", Some(Lead::Quiet)),
            (RowState::Idle, "○ ", Some(Lead::Quiet)),
            (RowState::Running, "▶ ", Some(Lead::Accent)),
            (RowState::Restarting, "↻ ", Some(Lead::Warning)),
            (RowState::Failed, "! ", Some(Lead::Alert)),
        ] {
            app.book
                .rows
                .iter_mut()
                .find(|r| r.id == id(1))
                .unwrap()
                .state = state;
            app.refresh_list();
            let at = row_of(&app, &Item::Conversation(id(1)));
            assert_eq!(app.cell(at, 0).text(), format!("{prefix}{title}"));
            assert_eq!(app.cell(at, 0).lead(), lead, "{state:?}");
            assert!(text(&app).contains(title), "{}", text(&app));
        }
        // The lead is the state's, never the title's: a closed row whose
        // title starts as a mark would has none; one waiting on the
        // person is a badge.
        let row = app.book.rows.iter_mut().find(|r| r.id == id(1)).unwrap();
        row.state = RowState::Closed;
        row.title = "! not a state".into();
        app.refresh_list();
        let at = row_of(&app, &Item::Conversation(id(1)));
        assert_eq!(app.cell(at, 0).lead(), None);
        assert_eq!(state_lead(ASKS), Some(Lead::Badge));
        // A lead exactly when a mark, over every state word.
        for state in [
            "",
            "starting",
            "idle",
            "running",
            "restarting",
            "failed",
            "paused",
            "archived",
            "deleting",
            "archiving",
            ASKS,
            "unknown",
        ] {
            let marked = state_label(state, "t") != "t";
            assert_eq!(state_lead(state).is_some(), marked, "{state:?}");
        }
        assert_eq!(state_lead("paused"), Some(Lead::Quiet));
        app.book
            .rows
            .iter_mut()
            .find(|r| r.id == id(1))
            .unwrap()
            .title = title.into();
        app.refresh_list();
        for width in [720, 1024, 1500] {
            app.resize(Surface::new(width, 640, Scale::default()).unwrap());
            assert_eq!(app.list.model().columns().len(), 1);
            let pane = app.regions.unwrap().list;
            assert_eq!(
                app.list.width(0),
                Some(pane.width - td_ui::tree_table::GUTTER)
            );
            assert!(app.list.geometry().unwrap().horizontal().is_none());
        }
    }

    /// A group folds away its conversations; opening a conversation
    /// unfolds its group so its row shows.
    #[test]
    fn a_group_folds_until_one_of_its_conversations_opens() {
        let mut app = app();
        app.set_templates(vec![("notes".into(), false)]);
        app.add_row(Row {
            workspace: Some(Workspace::Template("notes".into())),
            ..row(4, 200)
        });
        let notes = row_of(&app, &Item::Group(Group::Template("notes".into())));
        key(&mut app, "F6");
        app.list.select(Some(notes), true);
        key(&mut app, "Left");
        assert!(!shown(&app).contains(&id(4)), "{:?}", shown(&app));
        assert!(app.take_requests().is_empty());
        key(&mut app, "Right");
        assert!(shown(&app).contains(&id(4)));
        key(&mut app, "Left");
        app.set_active(id(4));
        assert!(shown(&app).contains(&id(4)));
        assert_eq!(
            app.list.selected(),
            Some(row_of(&app, &Item::Conversation(id(4))))
        );
    }

    /// Without the jail, every conversation has no workspace, and the one
    /// group there is starts one, as C-n does.
    #[test]
    fn without_the_jail_one_group_starts_a_conversation() {
        let mut app = app();
        app.set_no_workspaces(Some("no jail".into()));
        let groups: Vec<String> = tree(&app)
            .into_iter()
            .filter(|(depth, _)| *depth == 0)
            .map(|(_, label)| label)
            .collect();
        assert_eq!(groups, ["No workspace"]);
        key(&mut app, "F6");
        app.list
            .select(Some(row_of(&app, &Item::Group(Group::Bare))), true);
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::New]);
    }

    /// A press at `dx` into the list's row `item` is, released there.
    fn press_row(app: &mut App, item: &Item, dx: i64) {
        let id = app.listed(item).unwrap();
        let place = app.list.model().find(id).unwrap();
        let rect = app.list.geometry().unwrap().row(place).unwrap();
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            app.input(
                Input::Pointer {
                    phase,
                    x: rect.x + dx,
                    y: rect.y + 4,
                    extend: false,
                    follow: false,
                },
                &mut NoClipboard,
            );
        }
    }

    /// A press on a group's disclosure box folds it and starts nothing; a
    /// double press on its row starts one conversation, not two, and the
    /// composer then has the focus to write its first message.
    #[test]
    fn a_groups_box_folds_and_a_double_press_starts_one() {
        let mut app = app();
        app.set_templates(vec![("notes".into(), false)]);
        app.add_row(Row {
            workspace: Some(Workspace::Template("notes".into())),
            ..row(4, 200)
        });
        let notes = Item::Group(Group::Template("notes".into()));
        press_row(&mut app, &notes, 4);
        assert!(app.take_requests().is_empty());
        assert!(!shown(&app).contains(&id(4)));
        press_row(&mut app, &notes, 4);
        assert!(shown(&app).contains(&id(4)));
        press_row(&mut app, &notes, 40);
        assert_eq!(app.take_requests(), [Request::NewFrom("notes".into())]);
        // Not started yet, the list keeps the focus: one that fails to
        // start leaves nothing typed for another.
        assert_eq!(app.focus(), Focus::List);
        // As the window starts it.
        app.add_row(Row {
            workspace: Some(Workspace::Template("notes".into())),
            ..row(9, 300)
        });
        app.set_active(id(9));
        app.focus_composer();
        press_row(&mut app, &notes, 40);
        assert!(app.take_requests().is_empty());
        assert_eq!(app.focus(), Focus::Composer);
        assert_eq!(app.list.selected(), app.listed(&Item::Conversation(id(9))));
    }

    /// A template removed from the configuration while conversations name
    /// it leaves them under it as no longer configured, its fold kept,
    /// and starts nothing more; restored, it starts one again.
    #[test]
    fn a_removed_templates_conversations_stay_under_it() {
        let mut app = app();
        app.set_templates(vec![("notes".into(), false)]);
        app.add_row(Row {
            workspace: Some(Workspace::Template("notes".into())),
            ..row(4, 200)
        });
        let notes = Item::Group(Group::Template("notes".into()));
        key(&mut app, "F6");
        app.list.select(app.listed(&notes), true);
        key(&mut app, "Left");
        app.set_templates(Vec::new());
        let gone = Item::Group(Group::Unlisted("notes".into()));
        assert!(app.listed(&gone).is_some());
        assert!(app.listed(&notes).is_none());
        assert!(!shown(&app).contains(&id(4)), "its fold is kept by name");
        // Opening one of its conversations unfolds it.
        app.set_active(id(4));
        assert!(shown(&app).contains(&id(4)));
        assert_eq!(app.list.selected(), app.listed(&Item::Conversation(id(4))));
        app.list.select(app.listed(&gone), true);
        key(&mut app, "Left");
        assert!(!shown(&app).contains(&id(4)));
        app.list.select(app.listed(&gone), true);
        key(&mut app, "Right");
        assert!(shown(&app).contains(&id(4)));
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert!(app
            .log
            .last()
            .is_some_and(|n| n.contains("no longer configured")));
        app.set_templates(vec![("notes".into(), false)]);
        assert!(app.listed(&gone).is_none());
        press_row(&mut app, &notes, 40);
        assert_eq!(app.take_requests(), [Request::NewFrom("notes".into())]);
    }

    /// Without the jail a conversation made with a workspace is listed
    /// under its group, in the configured order, but only no workspace
    /// starts one: the others say why.
    #[test]
    fn without_the_jail_only_no_workspace_starts_one() {
        let mut app = app();
        app.set_templates(vec![("b".into(), false), ("a".into(), false)]);
        for (n, name) in [(4, "a"), (5, "b")] {
            app.add_row(Row {
                workspace: Some(Workspace::Template(name.into())),
                ..row(n, 200)
            });
        }
        app.set_no_workspaces(Some("no jail".into()));
        let groups: Vec<String> = tree(&app)
            .into_iter()
            .filter(|(depth, _)| *depth == 0)
            .map(|(_, label)| label)
            .collect();
        assert_eq!(groups, ["b", "a", "No workspace"]);
        press_row(&mut app, &Item::Group(Group::Template("a".into())), 40);
        assert!(app.take_requests().is_empty());
        assert!(app.log.last().is_some_and(|n| n.contains("no jail")));
    }

    /// A conversation folds its background processes away, and each item
    /// keeps its id while listed, so a row coming above another moves no
    /// id, and the view stays where it was.
    /// A conversation woken reads its log back; what it told the person then is
    /// not said again, and what it says now is.
    #[test]
    fn a_log_read_back_in_the_background_is_not_news() {
        let mut app = app();
        let notice = |seq, text: &str| at(seq, Kind::Notice { text: text.into() });
        app.background(&id(3), &notice(1, "first"), 0);
        let told = app.unread();
        assert!(told > 0);
        app.background(
            &id(3),
            &Update::Up(Up::Hello {
                title: "t".into(),
                torn: None,
                interrupted: Vec::new(),
                paused: false,
                prefix: None,
                last: 1,
            }),
            0,
        );
        app.background(&id(3), &notice(1, "first"), 0);
        assert_eq!(app.unread(), told);
        app.background(&id(3), &notice(2, "second"), 0);
        assert_eq!(app.unread(), told + 1);
    }

    /// A process started while open reads its log back too, some of which may
    /// be heard once another has opened.
    #[test]
    fn a_log_read_back_of_a_conversation_left_is_not_news() {
        let mut app = app();
        app.open(id(3));
        app.take_requests();
        app.update(
            Update::Up(Up::Hello {
                title: "t".into(),
                torn: None,
                interrupted: Vec::new(),
                paused: false,
                prefix: None,
                last: 5,
            }),
            0,
        );
        let told = app.unread();
        let notice = |seq, text: &str| at(seq, Kind::Notice { text: text.into() });
        app.heard_of_left(Some(&id(3)), notice(3, "old"), 0);
        app.background(&id(3), &notice(4, "old"), 0);
        assert_eq!(app.unread(), told);
        app.background(&id(3), &notice(6, "new"), 0);
        assert_eq!(app.unread(), told + 1);
    }

    /// Going to another row with the far side away keeps what is shown, and asks,
    /// which is what says it is not there.
    #[test]
    fn a_row_chosen_while_away_changes_nothing_shown() {
        let mut app = app();
        app.set_rows(vec![row(1, 0), row(2, 0)]);
        app.set_active(id(1));
        turn(&mut app, 1, "hello");
        let shown = app.transcript().len();
        assert!(shown > 0);
        app.take_requests();
        app.set_away(Some("not connected to box".into()));
        app.open(id(2));
        assert_eq!(app.take_requests(), [Request::Open(id(2))]);
        assert_eq!(app.active(), Some(&id(1)));
        assert_eq!(app.transcript().len(), shown);
    }

    /// A new `App` waits for the person to be done with what has their keys.
    #[test]
    fn a_dialog_or_a_menu_is_holding_the_input() {
        let mut app = app();
        assert!(!app.holding_input());
        app.set_key_path(Some("/nowhere/key".into()));
        app.open_key_dialog();
        assert!(app.holding_input());
        key(&mut app, "Escape");
        assert!(!app.holding_input());
        key(&mut app, "F10");
        assert!(app.holding_input());
    }

    /// What was on its way when the far side went is not waited for, by the status
    /// row's word or a chooser that took only Escape.
    #[test]
    fn going_away_ends_the_wait_for_folders() {
        let mut app = app();
        app.settle = Duration::ZERO;
        ask_for_the_chooser(&mut app);
        app.set_away(Some("not connected to box".into()));
        assert!(!app.chooser_coming());
        assert!(!app.status_line().contains("reading folders"));

        app.set_away(None);
        let asked = ask_for_the_chooser(&mut app);
        app.apply(told(&asked, "/there", &["a"]));
        key(&mut app, "Return");
        app.set_away(Some("not connected to box".into()));
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/there"));
        assert!(!app.holding_folders());
    }

    /// The status row says Return retries, so an empty composer's does.
    #[test]
    fn return_with_nothing_typed_asks_only_while_away() {
        let mut app = app();
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), []);
        app.set_away(Some("not connected to box: Return tries again".into()));
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Redraw]);
    }

    /// Text that goes unsent goes back as it was typed; nothing else has any.
    #[test]
    fn what_a_request_carries_of_what_was_typed() {
        let typed = |request: Request| request.as_typed().map(|(text, _)| text);
        assert_eq!(typed(Request::Send("a".into(), Vec::new())).unwrap(), "a");
        assert_eq!(
            typed(Request::Compact(Some("b".into()))).unwrap(),
            "/compact b"
        );
        assert_eq!(typed(Request::Compact(None)), None);
        assert_eq!(typed(Request::Review("c".into())).unwrap(), "/review c");
        assert_eq!(
            typed(Request::Schedule(crate::schedule::Command::Add {
                when: "daily".into(),
                text: "d".into(),
                catch_up: true,
            }))
            .unwrap(),
            "/schedule catch-up daily d"
        );
        assert_eq!(typed(Request::Interrupt), None);
    }

    /// A connection that came back starts from nothing but what is in hand.
    #[test]
    fn a_window_taking_over_keeps_what_was_typed_and_told() {
        let mut old = app();
        for letter in ["h", "i"] {
            key(&mut old, letter);
        }
        old.note("a note");
        turn(&mut old, 1, "hello");
        old.ask(Card {
            conversation: id(1),
            call: 4,
            title: "Run a command".into(),
            details: vec!["make".into()],
            always: None,
            resume: false,
        });
        old.set_away(Some("not connected to box".into()));
        assert!(old.status_line().contains("not connected to box"));
        let mut fresh = app();
        old.set_focus(Focus::List);
        old.show_archived = true;
        fresh.take_over_from(&mut old);
        assert!(!fresh.status_line().contains("not connected"));
        assert_eq!(fresh.focus(), Focus::List);
        assert!(fresh.show_archived);
        assert_eq!(fresh.composer.text(), "hi");
        assert!(fresh.cards().is_empty());
        assert!(fresh.log.texts().any(|text| text == "a note"));
    }

    /// What is said of a conversation left, before the session has heard of the
    /// opening, still counts its processes though it is not drawn.
    #[test]
    fn a_conversation_left_keeps_its_count_of_processes_while_another_opens() {
        let mut app = app();
        let process = |seq, number| Event {
            seq,
            time: 0,
            kind: Kind::Process {
                number,
                call: 1,
                command: "sleep 60".into(),
            },
        };
        let shown = |app: &App| app.listed(&Item::Process(id(3), 1)).is_some();
        let update = |seq, number| Update::Up(Up::Event(process(seq, number)));
        app.heard_of_left(Some(&id(3)), update(4, 1), 0);
        assert!(shown(&app), "an update counts one");
        app.heard_of_left(
            Some(&id(3)),
            Update::Failed {
                reason: "it fell over".into(),
            },
            0,
        );
        assert!(!shown(&app), "a failure took it with it");
        app.replayed_of_left(Some(&id(3)), &[process(4, 1)]);
        assert!(shown(&app), "a replay counts one again");
        app.replayed_of_left(Some(&id(3)), &[]);
        assert!(!shown(&app), "and counts afresh");
    }

    #[test]
    fn a_conversation_folds_its_processes_and_ids_stay() {
        let mut app = app();
        let process = |seq, number| {
            at(
                seq,
                Kind::Process {
                    number,
                    call: 1,
                    command: "sleep 60".into(),
                },
            )
        };
        let two = app.listed(&Item::Conversation(id(2))).unwrap();
        app.background(&id(3), &process(4, 1), 0);
        assert_eq!(app.listed(&Item::Conversation(id(2))), Some(two));
        let p = Item::Process(id(3), 1);
        assert!(app.listed(&p).is_some());
        key(&mut app, "F6");
        app.list
            .select(app.listed(&Item::Conversation(id(3))), true);
        key(&mut app, "Left");
        assert!(app.listed(&p).is_none());
        key(&mut app, "Right");
        assert!(app.listed(&p).is_some());
    }

    /// A sub-agent's `Task` event, as conversation `seq` logs it.
    fn task(seq: u64, call: u64, prompt: &str) -> Event {
        Event {
            seq,
            time: 0,
            kind: Kind::Task {
                call,
                agent: "explore".into(),
                model: "m".into(),
                prefix: "p".into(),
                prompt: prompt.into(),
            },
        }
    }

    /// A conversation's sub-agents are rows under it (DESIGN.md §4): heard
    /// as they start, running while their result is not and the turn
    /// runs, the most recent first; those read from its log merged with
    /// those heard, none twice; a deleted conversation's let go.
    #[test]
    fn sub_agents_are_rows_under_their_conversation() {
        let mut app = app();
        let started = Kind::Started {
            effect: crate::store::Effect::Turn,
            of: 1,
        };
        app.background(&id(3), &at(4, started), 0);
        app.background(
            &id(3),
            &Update::Up(Up::Event(task(6, 5, "find it\nmore"))),
            0,
        );
        let sub = Item::SubAgent(id(3), 6);
        let row = app.listed(&sub).unwrap();
        let three = app.listed(&Item::Conversation(id(3))).unwrap();
        let rows = app.list.model().rows();
        let r = rows.iter().find(|r| r.id == row).unwrap();
        assert_eq!((r.depth, r.parent), (2, Some(three)));
        assert_eq!(app.cell(row, 0).text(), "▶ explore: find it");
        let result = Kind::ToolResult {
            reply: 4,
            id: "t".into(),
            name: "task".into(),
            call: 5,
            content: "found".into(),
            error: false,
            kept: None,
            digest: None,
            digests: Vec::new(),
            pictures: Vec::new(),
        };
        app.background(&id(3), &at(7, result), 0);
        assert_eq!(app.cell(row, 0).text(), "explore: find it");
        // Read from the log: the one heard is not listed twice, nor said
        // to run again; an older one is listed below it.
        app.set_sub_agents(vec![(
            id(3),
            vec![
                crate::store::task_start(2, 1, "general", "older"),
                crate::store::task_start(6, 5, "explore", "find it"),
            ],
        )]);
        let labels: Vec<String> = tree(&app)
            .into_iter()
            .filter(|(depth, _)| *depth == 2)
            .map(|(_, label)| label)
            .collect();
        assert_eq!(labels, ["explore: find it", "general: older"]);
        assert_eq!(app.listed(&sub), Some(row), "its id is kept");
        // Folded with the conversation's processes.
        key(&mut app, "F6");
        app.list.select(Some(three), true);
        key(&mut app, "Left");
        assert!(app.listed(&sub).is_none());
        key(&mut app, "Right");
        app.remove_row(&id(3));
        app.set_sub_agents(vec![(
            id(3),
            vec![crate::store::task_start(2, 1, "general", "older")],
        )]);
        assert!(app.listed(&Item::SubAgent(id(3), 2)).is_none());
    }

    /// While the open conversation's process replays its log, the list is
    /// rebuilt once, at the `last` event its `Hello` named: a sub-agent
    /// started in the log is listed then, not before.
    #[test]
    fn a_replay_rebuilds_the_list_at_its_end() {
        let mut app = app();
        press_row(&mut app, &Item::Conversation(id(2)), 60);
        app.update(
            Update::Up(Up::Hello {
                title: "t".into(),
                torn: None,
                interrupted: vec![],
                paused: false,
                prefix: Some(String::new()),
                last: 4,
            }),
            0,
        );
        let sub = Item::SubAgent(id(2), 3);
        app.update(at(3, task(3, 2, "find it").kind), 0);
        assert!(app.listed(&sub).is_none(), "not until the replay ends");
        let note = Kind::Notification {
            text: "n".into(),
            mcp: false,
        };
        app.update(at(4, note), 0);
        assert!(app.listed(&sub).is_some());
    }

    /// A conversation shows its 20 most recent sub-agents, then one row
    /// for those its log keeps besides, which opens the conversation.
    #[test]
    fn past_twenty_sub_agents_are_one_row() {
        let mut app = app();
        let starts = (1..=25)
            .map(|seq| crate::store::task_start(seq, seq, "explore", &format!("task {seq}")))
            .collect();
        app.set_sub_agents(vec![(id(2), starts)]);
        let labels: Vec<String> = tree(&app)
            .into_iter()
            .filter(|(depth, _)| *depth == 2)
            .map(|(_, label)| label)
            .collect();
        assert_eq!(labels.len(), 21);
        assert_eq!(labels[0], "explore: task 25");
        assert_eq!(labels[19], "explore: task 6");
        assert_eq!(labels[20], "5 earlier sub-agent(s), in its log");
        key(&mut app, "F6");
        app.list.select(app.listed(&Item::Earlier(id(2))), true);
        key(&mut app, "Return");
        assert_eq!(app.active(), Some(&id(2)));
    }

    /// A press on a sub-agent's row opens its conversation, and once its
    /// log has brought the sub-agent's start the transcript shows it, the
    /// row still selected; one the transcript no longer holds is said.
    #[test]
    fn a_sub_agents_row_opens_its_start() {
        let mut app = app();
        app.set_sub_agents(vec![(
            id(2),
            vec![crate::store::task_start(3, 2, "explore", "find it")],
        )]);
        let sub = Item::SubAgent(id(2), 3);
        press_row(&mut app, &sub, 60);
        assert_eq!(app.active(), Some(&id(2)));
        assert!(app.take_requests().contains(&Request::Open(id(2))));
        assert_eq!(app.transcript.focused_message(), None);
        let user = Event {
            seq: 1,
            time: 0,
            kind: Kind::User {
                pictures: Vec::new(),
                delivery: "d1".into(),
                text: "look".into(),
            },
        };
        // Many messages after it, which do not take the view on.
        let mut events = vec![user, task(3, 2, "find it")];
        events.extend((4..60).map(|seq| Event {
            seq,
            time: 0,
            kind: Kind::User {
                pictures: Vec::new(),
                delivery: format!("d{seq}"),
                text: "later\nlater\nlater".into(),
            },
        }));
        app.replay(Ok(""), events.clone());
        let in_view = |app: &App| {
            let shown = app.messages.iter().find(|(seq, _)| *seq == 3).unwrap().1;
            app.transcript.focused_message() == Some(shown)
                && app.transcript.shown().any(|(_, line)| {
                    matches!(line, messages::Shown::Header { message } if message == shown)
                })
        };
        assert!(in_view(&app));
        assert_eq!(app.list.selected(), app.listed(&sub));
        // So too when its process replays the log, as one just started.
        press_row(&mut app, &Item::Conversation(id(1)), 60);
        press_row(&mut app, &sub, 60);
        app.update(
            Update::Up(Up::Hello {
                title: "t".into(),
                torn: None,
                interrupted: vec![],
                paused: false,
                prefix: Some(String::new()),
                last: 59,
            }),
            0,
        );
        for event in events.clone() {
            app.update(Update::Up(Up::Event(event)), 0);
        }
        assert!(in_view(&app));
        // A jump asked for one conversation is not made in another opened
        // first, nor when it is opened again.
        press_row(&mut app, &Item::Conversation(id(1)), 60);
        press_row(&mut app, &sub, 60);
        press_row(&mut app, &Item::Conversation(id(1)), 60);
        press_row(&mut app, &Item::Conversation(id(2)), 60);
        app.replay(Ok(""), events);
        assert_eq!(app.transcript.focused_message(), None);
        // Opened again with its start gone from the transcript.
        app.set_sub_agents(vec![(
            id(2),
            vec![crate::store::task_start(9, 8, "explore", "gone")],
        )]);
        app.replay(Ok(""), vec![task(10, 9, "later")]);
        press_row(&mut app, &Item::SubAgent(id(2), 9), 60);
        app.replay(Ok(""), vec![task(10, 9, "later")]);
        assert!(app
            .log
            .last()
            .is_some_and(|n| n.contains("no longer shows that sub-agent")));
    }

    #[test]
    fn child_transcripts_keep_their_steps_while_the_parent_shows_reports() {
        let text = |app: &App| {
            (0..app.transcript.len())
                .filter_map(|i| app.transcript.message(i))
                .flat_map(|m| (0..m.sections()).filter_map(|i| m.section_text(i)))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let event = |seq, kind| Event { seq, time: 0, kind };
        let result = |reply, call, name: &str, content: &str, error| Kind::ToolResult {
            reply,
            id: format!("c{call}"),
            name: name.into(),
            call,
            content: content.into(),
            error,
            kept: None,
            digest: None,
            digests: Vec::new(),
            pictures: Vec::new(),
        };
        let child_request = |prefix| Kind::Request {
            turn: 2,
            purpose: Purpose::Task,
            prefix,
            head: String::new(),
            bytes: 0,
            reserved: 100,
        };
        let mut events = vec![
            event(
                1,
                Kind::User {
                    delivery: "d".into(),
                    text: "parent question".into(),
                    pictures: Vec::new(),
                },
            ),
            event(
                2,
                Kind::Started {
                    effect: crate::store::Effect::Turn,
                    of: 1,
                },
            ),
            event(3, request(2, 900)),
            event(4, reply(3, "", "parent plan", false)),
            task(6, 5, "first child prompt"),
            event(7, child_request(6)),
            event(8, reply(7, "child reasoning", "child progress", false)),
            event(
                9,
                Kind::ToolCall {
                    reply: 8,
                    id: "c9".into(),
                    name: "read_file".into(),
                },
            ),
            event(
                10,
                Kind::Approval {
                    call: 9,
                    outcome: "deny".into(),
                    by: "human".into(),
                    probabilities: None,
                    reason: None,
                },
            ),
            event(
                11,
                result(8, 9, "read_file", "error: child-only failure", true),
            ),
            event(
                12,
                Kind::Usage {
                    request: 7,
                    tokens: crate::cost::Tokens::default(),
                    cost: 50,
                    basis: crate::store::Basis::Reported,
                },
            ),
            event(
                13,
                Kind::Finished {
                    started: 7,
                    outcome: "replied".into(),
                    retry: false,
                },
            ),
            event(
                14,
                Kind::TaskNote {
                    task: 6,
                    text: "last request".into(),
                },
            ),
            event(15, child_request(6)),
            event(16, reply(15, "", "first final answer", false)),
            event(17, result(4, 5, "task", "first report for parent", false)),
            task(18, 17, "second child prompt"),
            event(19, child_request(18)),
            event(20, reply(19, "", "second child progress", false)),
            event(
                21,
                result(4, 17, "task", "error: second task stopped", true),
            ),
        ];
        let mut app = app();
        app.set_active(id(2));
        // Live child streams, including reasoning, never enter the parent.
        for e in events.iter().take(6) {
            app.update(Update::Up(Up::Event(e.clone())), 0);
        }
        app.update(
            delta(7, "private streamed reasoning", "private streamed text"),
            0,
        );
        assert!(!text(&app).contains("private streamed"));
        for e in events.iter().skip(6) {
            app.update(Update::Up(Up::Event(e.clone())), 0);
        }
        for activity in [false, true] {
            app.show_activity = activity;
            app.replay(Ok(""), events.clone());
            let shown = text(&app);
            assert!(shown.contains("parent plan"), "{shown}");
            assert!(shown.contains("first report for parent"), "{shown}");
            assert!(shown.contains("second task stopped"), "{shown}");
            for hidden in [
                "child progress",
                "child reasoning",
                "child-only failure",
                "approval: deny",
                "next request is its last",
            ] {
                assert!(!shown.contains(hidden), "{hidden}: {shown}");
            }
            assert_eq!(app.meter.spent, 50);
        }
        press_row(&mut app, &Item::SubAgent(id(2), 6), 60);
        assert_eq!(app.take_requests(), [Request::Redraw]);
        app.replay(Ok(""), events.clone());
        assert!(app.messages.iter().any(|(seq, _)| *seq == 6));
        let shown = text(&app);
        for visible in [
            "child progress",
            "child-only failure",
            "approval: deny",
            "first final answer",
        ] {
            assert!(shown.contains(visible), "{visible}: {shown}");
        }
        for hidden in [
            "parent question",
            "parent plan",
            "report for parent",
            "second child",
            "second task stopped",
        ] {
            assert!(!shown.contains(hidden), "{hidden}: {shown}");
        }
        assert_eq!(app.meter.spent, 50, "hidden usage still counts");
        // A child view follows only that child's live requests.
        app.update(at(22, child_request(6)), 0);
        app.update(delta(22, "", "first child streaming"), 0);
        assert!(text(&app).contains("first child streaming"));
        app.update(delta(19, "", "second child streaming"), 0);
        assert!(!text(&app).contains("second child streaming"));
        events.push(event(22, child_request(6)));
        press_row(&mut app, &Item::SubAgent(id(2), 18), 60);
        assert_eq!(app.take_requests(), [Request::Redraw]);
        app.replay(Ok(""), events.clone());
        assert!(text(&app).contains("second child progress"));
        assert!(!text(&app).contains("first child prompt"));
        press_row(&mut app, &Item::Conversation(id(2)), 60);
        assert_eq!(app.take_requests(), [Request::Redraw]);
        app.replay(Ok(""), events);
        assert!(text(&app).contains("first report for parent"));
        assert!(!text(&app).contains("child progress"));
    }

    #[test]
    fn input_from_a_child_view_returns_to_the_parent_without_reopening() {
        for input in [
            "follow up",
            "/triage PR 12",
            "/review",
            "/compact",
            "/schedules",
        ] {
            let mut app = app();
            app.set_sub_agents(vec![(
                id(1),
                vec![crate::store::task_start(3, 2, "explore", "find it")],
            )]);
            app.open_sub_agent(id(1), 3);
            assert_eq!(app.take_requests(), [Request::Redraw]);
            assert_eq!(app.transcript_task, Some(3));
            app.composer.insert(input).unwrap();
            app.send();
            assert_eq!(app.transcript_task, None, "{input}");
            let requests = app.take_requests();
            assert_eq!(
                requests.first(),
                Some(&Request::Redraw),
                "{input}: {requests:?}"
            );
            assert_eq!(requests.len(), 2, "{input}: {requests:?}");
            assert!(!requests.iter().any(|r| matches!(r, Request::Open(_))));
            exchange_at(&mut app, 0);
            assert!(text(&app).contains("hi there"), "{}", text(&app));
        }
    }

    /// The composer lies in a well: its frame `SELECTED` while it has the
    /// focus and `BORDER` otherwise, its hint where the text would start
    /// while it is empty and gone once there is text.
    #[test]
    fn the_composer_is_a_framed_well_with_a_hint() {
        let mut app = app();
        app.resize(Surface::new(1280, 800, Scale::default()).unwrap());
        let regions = app.regions.unwrap();
        let s = Scale::default().value() as i64;
        let well = Well::new(regions.composer, app.surface.scale);
        let inner = well.inner();
        assert!(regions.composer.contains(inner.x, inner.y));
        assert_eq!(
            regions.composer.y + i64::from(regions.composer.height),
            regions.status.y
        );
        // The frame's top band: a scaled pixel, inside the well's margin.
        let top = Rect {
            x: regions.composer.x + td_ui::chrome::WELL_MARGIN as i64 * s,
            y: regions.composer.y + td_ui::chrome::WELL_MARGIN as i64 * s,
            width: regions.composer.width - 2 * (td_ui::chrome::WELL_MARGIN as i64 * s) as u32,
            height: s as u32,
        };
        let framed = |app: &App, ink: u32| {
            let mut draws = Vec::new();
            app.emit(app.surface.bounds(), &mut |draw| draws.push(draw));
            draws.iter().any(|draw| match draw.primitive {
                Primitive::Fill { rect, color } => rect == top && color == ink,
                _ => false,
            })
        };
        app.focus_composer();
        assert!(framed(&app, td_ui::raster::SELECTED));
        app.set_focus(Focus::List);
        assert!(framed(&app, BORDER) && !framed(&app, td_ui::raster::SELECTED));
        // A press in the well's margin, outside the pane, focuses it.
        let (x, y) = (regions.composer.x + s, regions.composer.y + s);
        assert!(!inner.contains(x, y));
        press(&mut app, x, y);
        assert_eq!(app.focus, Focus::Composer);
        assert!(framed(&app, td_ui::raster::SELECTED));
        // Not while the window has lost the focus, or a dialog has it.
        app.input(Input::Focus(false), &mut NoClipboard);
        assert!(framed(&app, BORDER));
        app.input(Input::Focus(true), &mut NoClipboard);
        assert!(framed(&app, td_ui::raster::SELECTED));
        // The key dialog, from the File menu, as `keyless` opens it.
        app.set_key_path(Some(PATH.into()));
        key(&mut app, "F10");
        for _ in 0..3 {
            key(&mut app, "Down");
        }
        key(&mut app, "Return");
        assert!(app.dialog.is_some());
        assert!(framed(&app, BORDER) && !framed(&app, td_ui::raster::SELECTED));
        key(&mut app, "Escape");
        assert!(app.dialog.is_none());
        app.set_focus(Focus::List);
        // The hint while empty, at the pane's first cell (the editor's own
        // inset, eight pixels, in from the well's); none with text.
        let mut first = None;
        app.emit(app.surface.bounds(), &mut |draw| {
            if let Primitive::Glyph {
                x, y, scalar: 'W', ..
            } = draw.primitive
            {
                if inner.contains(x, y) && first.is_none() {
                    first = Some((x, y));
                }
            }
        });
        assert_eq!(first, Some((inner.x + 8 * s, inner.y)));
        // Shown with the composer unfocused, as it is here.
        assert_ne!(app.focus, Focus::Composer);
        assert!(text(&app).contains(COMPOSER_HINT));
        app.composer.insert("hi").unwrap();
        assert!(!text(&app).contains(COMPOSER_HINT));
    }

    /// The status row's segments: a failed state an alert; an unconfined
    /// workspace, the retry hint and a missing key warnings; the mode
    /// labelled at the start; the context labelled at the end with a
    /// meter of its tokens used of the model's length, and the cost after
    /// it; and the drawn row in those inks with that meter. With no
    /// length known, the context has no meter.
    #[test]
    fn the_status_rows_segments_mark_what_matters() {
        let mut app = app();
        // Wide enough to keep every item.
        app.resize(Surface::new(2400, 640, Scale::default()).unwrap());
        app.meter.retry = true;
        app.set_keyed(false);
        let open = app.active().cloned().unwrap();
        let mut rows = app.rows().to_vec();
        for row in &mut rows {
            if row.id == open {
                row.state = RowState::Failed;
                row.unconfined = true;
            }
        }
        app.set_rows(rows);
        app.meter.context = Some(50_000);
        let parts = app.status_items();
        let find = |label: &str, text: &str| {
            parts
                .iter()
                .find(|p| p.label == label && p.text.starts_with(text))
                .unwrap()
        };
        let state = parts.first().unwrap();
        assert_eq!(
            (state.text.as_str(), state.emphasis),
            ("failed", Emphasis::Alert)
        );
        assert_eq!(find("", UNCONFINED_STATUS).emphasis, Emphasis::Warning);
        let mode = find("mode", "");
        assert!(!mode.end && mode.emphasis == Emphasis::Plain);
        let ctx = find("ctx", "50k/200k");
        assert!(ctx.end);
        assert_eq!(ctx.meter, Some((50_000, 200_000)));
        assert!(find("cost", "$").end);
        assert!(app.status_line().contains("| ctx 50k/200k | cost $"));
        assert_eq!(find("", "C-r asks again").emphasis, Emphasis::Warning);
        assert_eq!(find("", "no key: F10").emphasis, Emphasis::Warning);
        // Drawn: the state in the alert's ink, a warning in its own, and
        // the context's meter filled under its value.
        let mut draws = Vec::new();
        app.emit(app.surface.bounds(), &mut |draw| draws.push(draw));
        let inked = |scalar: char, ink: u32| {
            draws.iter().any(|draw| {
                matches!(draw.primitive, Primitive::Glyph { scalar: c, style, .. }
                    if c == scalar && style.ink == ink && style.background == CHROME)
            })
        };
        assert!(inked('f', td_ui::raster::MISSPELLED) && inked('j', td_ui::raster::WARNING));
        // The meter's fill: a quarter of `50k/200k`'s eight cells, two
        // pixels high, two above the foot of the window's status row.
        let s = Scale::default().value() as u32;
        let foot = app.surface.height as i64 - 2 * i64::from(s);
        let meter = |rect: Rect, color: u32| {
            color == td_ui::raster::SELECTED
                && rect.height == 2 * s
                && rect.width == 2 * td_ui::CELL_WIDTH as u32 * s
                && rect.y + i64::from(rect.height) == foot
        };
        assert!(draws.iter().any(|draw| match draw.primitive {
            Primitive::Fill { rect, color } => meter(rect, color),
            _ => false,
        }));
        // A model of no known length: no meter.
        app.set_models("m/other", Vec::new());
        let parts = app.status_items();
        assert_eq!(parts.iter().find(|p| p.label == "ctx").unwrap().meter, None);
    }

    /// A narrow status row lets whole items go and never cuts one, in the
    /// order DESIGN.md §4 gives: at every width the row is the first of
    /// the steps below that fits, and only the state, alone, is cut.
    #[test]
    fn a_narrow_status_row_lets_whole_items_go() {
        let mut app = app();
        app.set_today(cost::ONE / 4);
        app.set_credit(Some("credit $7.5000".into()));
        app.set_keyed(false);
        app.set_without_jev(true);
        app.meter.retry = true;
        app.note("a note");
        let open = app.active().cloned().unwrap();
        let mut rows = app.rows().to_vec();
        for row in &mut rows {
            if row.id == open {
                row.workspace = Some(Workspace::Repositories(crate::workspace::Repositories {
                    template: "td".into(),
                    name: "td-1".into(),
                    entries: Vec::new(),
                }));
            }
        }
        app.set_rows(rows);
        let whole = app.status_line();
        let mut items: Vec<String> = whole.split(" | ").map(String::from).collect();
        let state = items[0].clone();
        assert_eq!(
            items[1..],
            [
                "C-r asks again",
                "no key: F10",
                "1 new message: C-S-m",
                "workspace: C-S-w",
                "mode auto, classifier without Jev",
                "network host; web off",
                "m/default medium",
                "ctx 0/200k",
                "cost $0.0000",
                "today $0.2500",
                "credit $7.5000",
                "no limits",
                "0 background",
            ]
        );
        let mut steps = vec![items.join(" | ")];
        let mut step = |items: &mut Vec<String>, from: &str, to: Option<&str>| {
            let at = items.iter().position(|i| i == from).unwrap();
            match to {
                Some(to) => items[at] = to.to_string(),
                None => {
                    items.remove(at);
                }
            }
            steps.push(items.join(" | "));
        };
        for (from, to) in [
            ("0 background", None),
            ("no limits", None),
            ("credit $7.5000", None),
            ("today $0.2500", None),
            ("m/default medium", Some("default medium")),
            ("cost $0.0000", None),
            ("ctx 0/200k", None),
            ("workspace: C-S-w", None),
            ("1 new message: C-S-m", None),
            ("C-r asks again", None),
            ("default medium", Some("default")),
            ("mode auto, classifier without Jev", Some("mode auto")),
            ("no key: F10", None),
            ("default", None),
            ("network host; web off", None),
            ("mode auto", None),
        ] {
            step(&mut items, from, to);
        }
        assert_eq!(steps.last(), Some(&state));
        for cells in 0..=whole.chars().count() + 4 {
            let fitted = status_fitted(&app, cells);
            // The segments drawn fit the cells the line does.
            let parts = app.status_fitted_parts(cells);
            assert!(segments_cells(parts.iter().map(StatusPart::segment)) <= cells);
            let expected = steps
                .iter()
                .find(|line| line.chars().count() <= cells)
                .cloned()
                .unwrap_or_else(|| match cells {
                    0 => String::new(),
                    _ => state.chars().take(cells - 1).chain(['\u{2026}']).collect(),
                });
            assert_eq!(fitted, expected, "at {cells} cells");
        }
    }

    /// The conversations the list shows, in its order.
    fn shown(app: &App) -> Vec<Id> {
        app.list
            .model()
            .rows()
            .iter()
            .filter_map(|r| app.conversation_at(r.id))
            .collect()
    }

    /// The list's row `item` is, by its id in the list.
    fn row_of(app: &App, item: &Item) -> usize {
        app.listed(item).unwrap()
    }

    /// A conversation's background processes are rows under its own,
    /// counted on the status row, each with a menu to show its output or
    /// kill it; its output shows read-only (DESIGN.md §12).
    /// The open conversation's background process's end is a notice
    /// saying how, and drops it from the status row's count (DESIGN.md
    /// §12).
    #[test]
    fn the_open_conversations_background_process_ending_is_said() {
        let mut app = app();
        turn(&mut app, 1, "build it");
        app.update(
            at(
                3,
                Kind::Process {
                    number: 1,
                    call: 2,
                    command: "make".into(),
                },
            ),
            0,
        );
        assert!(app.status_line().ends_with("| 1 background"));
        app.update(
            at(
                4,
                Kind::Ended {
                    number: 1,
                    how: "exit status 2".into(),
                    tail: None,
                    held: Some(crate::store::Held::Paused),
                },
            ),
            0,
        );
        let shown = text(&app);
        assert!(
            shown.contains("background process p1 ended: exit status 2"),
            "{shown}"
        );
        assert!(
            app.status_line().ends_with("| 0 background"),
            "{}",
            app.status_line()
        );
    }

    #[test]
    fn background_processes_are_listed_under_their_conversation() {
        let mut app = app();
        let process = |seq, number, command: &str| {
            at(
                seq,
                Kind::Process {
                    number,
                    call: 1,
                    command: command.into(),
                },
            )
        };
        app.background(&id(3), &process(4, 1, "make\tall"), 0);
        app.background(&id(3), &process(5, 2, "cargo test"), 0);
        app.update(process(6, 1, "sleep 60"), 0);
        assert!(app.status_line().ends_with("| 3 background"));
        let three = row_of(&app, &Item::Conversation(id(3)));
        let rows = app.list.model().rows();
        let place = rows.iter().position(|r| r.id == three).unwrap();
        let children: Vec<usize> = rows
            .get(place + 1..place + 3)
            .unwrap()
            .iter()
            .map(|r| {
                assert_eq!((r.parent, r.depth), (Some(three), 2));
                r.id
            })
            .collect();
        let first = *children.first().unwrap();
        assert_eq!(app.cell(first, 0).text(), "▶ p1 make<U+0009>all");
        // Its menu from the keyboard: Show output, then Kill.
        app.set_focus(Focus::List);
        app.list.select(Some(first), true);
        key(&mut app, "S-F10");
        assert!(app.menu_open());
        assert!(text(&app).contains(menu::SHOW_OUTPUT) && text(&app).contains(menu::KILL_PROCESS));
        key(&mut app, "Down");
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Kill {
                id: id(3),
                number: 1
            }]
        );
        // Return on it shows its output; no conversation opens.
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Output {
                id: id(3),
                number: 1
            }]
        );
        app.show_output(
            &id(3),
            1,
            Ok(crate::output::Output {
                text: "built\n\u{1b}[0m".into(),
                from: 4,
                to: 15,
                start: 4,
                total: 15,
            }),
        );
        let shown = text(&app);
        assert!(shown.contains("p1 output: make<U+0009>all"), "{shown}");
        assert!(shown.contains("bytes 4 to 15 of 15 written, the first 4 dropped; lines 1 to 2"));
        assert_eq!(app.notes.as_ref().unwrap().name(), "process output");
        assert!(app.workspace_card().is_none());
        assert!(shown.contains("<U+001B>[0m"), "{shown}");
        key(&mut app, "Escape");
        assert!(!text(&app).contains("p1 output"));
        // A long output shows to its last line, entry by entry.
        let long: Vec<String> = (1..=100).map(|n| format!("line {n}")).collect();
        app.show_output(
            &id(3),
            1,
            Ok(crate::output::Output {
                text: long.join("\n"),
                ..crate::output::Output::default()
            }),
        );
        assert_eq!(app.notes.as_ref().unwrap().len(), 3);
        key(&mut app, "Escape");
        // By the pointer: a press selects it, a second shows its output.
        let (x, y) = {
            let at = app.list.model().find(first).unwrap();
            let rect = app.list.geometry().unwrap().row(at).unwrap();
            (rect.x + 8, rect.y + 4)
        };
        app.list.select(None, true);
        press(&mut app, x, y);
        assert!(app.take_requests().is_empty());
        assert_eq!(app.active(), Some(&id(1)));
        press(&mut app, x, y);
        assert_eq!(
            app.take_requests(),
            [Request::Output {
                id: id(3),
                number: 1
            }]
        );
        // Its end takes its row away; its process failing takes them all.
        app.background(
            &id(3),
            &at(
                7,
                Kind::Ended {
                    number: 1,
                    how: "killed".into(),
                    tail: None,
                    held: None,
                },
            ),
            0,
        );
        assert!(!text(&app).contains("p1 make"));
        assert!(app.status_line().ends_with("| 2 background"));
        app.background(&id(3), &Update::Failed { reason: "x".into() }, 0);
        assert!(app.status_line().ends_with("| 1 background"));
        // Archiving or deleting a conversation ends its processes, which
        // say nothing more.
        app.background(&id(2), &process(8, 1, "sleep 60"), 0);
        assert!(app.status_line().ends_with("| 2 background"));
        app.set_archived(&id(2), true);
        assert!(app.status_line().ends_with("| 1 background"));
        // A row removed keeps the selected process selected; its end
        // leaves its conversation selected.
        app.background(&id(3), &process(9, 3, "sleep 60"), 0);
        app.set_archived(&id(2), false);
        app.background(&id(2), &process(10, 7, "sleep 60"), 0);
        app.background(&id(2), &process(11, 8, "sleep 60"), 0);
        let seven = row_of(&app, &Item::Process(id(2), 7));
        // A background process is running, in the accent.
        assert_eq!(app.cell(seven, 0).lead(), Some(Lead::Accent));
        app.list.select(Some(seven), true);
        app.remove_row(&id(3));
        let selected = app.list.selected().unwrap();
        assert_eq!(app.process_item(selected), Some((id(2), 7)));
        assert!(app.status_line().ends_with("| 3 background"));
        app.background(
            &id(2),
            &at(
                12,
                Kind::Ended {
                    number: 7,
                    how: "killed".into(),
                    tail: None,
                    held: None,
                },
            ),
            0,
        );
        let selected = app.list.selected().unwrap();
        assert_eq!(app.conversation_at(selected), Some(id(2)));
        // The open one's hello starts its count again from its log; the
        // other's stays.
        assert!(app.status_line().ends_with("| 2 background"));
        app.update(
            Update::Up(Up::Hello {
                title: "t".into(),
                torn: None,
                interrupted: Vec::new(),
                paused: false,
                prefix: Some(String::new()),
                last: 0,
            }),
            0,
        );
        assert!(app.status_line().ends_with("| 1 background"));
    }

    #[test]
    fn a_rows_menu_archives_unarchives_and_deletes_its_conversation() {
        let mut app = app();
        assert_eq!(shown(&app), [id(1), id(3), id(2)]);
        // A right press on a row opens its menu at the pointer, and not
        // its conversation.
        let at = row_at(&app, 3);
        context(&mut app, at);
        assert!(app.menu_open());
        assert_eq!(app.menu_row(), Some(&id(3)));
        assert_eq!(app.active(), Some(&id(1)));
        assert!(text(&app).contains(menu::ARCHIVE), "{}", text(&app));
        key(&mut app, "Return");
        assert!(!app.menu_open());
        assert_eq!(
            app.take_requests(),
            [Request::Archive {
                id: id(3),
                archived: true
            }]
        );
        // Archived, the list hides it and C-PageDown passes over it.
        app.set_archived(&id(3), true);
        assert_eq!(shown(&app), [id(1), id(2)]);
        key(&mut app, "C-PageDown");
        assert_eq!(app.take_requests(), [Request::Open(id(2))]);
        // Show archived shows it, archived, and opening it is refused.
        app.menu_action(menu::Action::ShowArchived);
        assert!(app.shows_archived());
        assert_eq!(shown(&app), [id(1), id(3), id(2)]);
        let at = row_of(&app, &Item::Conversation(id(3)));
        assert_eq!(app.cell(at, 0).text(), "□ title 3");
        assert_eq!(app.cell(at, 0).lead(), Some(Lead::Quiet));
        let (x, y) = row_at(&app, 3);
        press(&mut app, x, y);
        assert!(app.take_requests().is_empty());
        assert!(app.notice().unwrap().contains("is archived"));
        assert_eq!(app.active(), Some(&id(2)));
        assert_eq!(app.list.selected(), app.shown_active());
        // From the keyboard, S-F10 in the list opens the selected row's,
        // archived or not, and closes it again.
        app.set_focus(Focus::List);
        let three = row_of(&app, &Item::Conversation(id(3)));
        app.list.select(Some(three), true);
        // An update to the list keeps the selection where it is.
        app.set_rows(app.rows().to_vec());
        key(&mut app, "S-F10");
        assert_eq!(app.menu_row(), Some(&id(3)));
        assert!(text(&app).contains(menu::UNARCHIVE));
        key(&mut app, "S-F10");
        assert!(!app.menu_open());
        // Its menu unarchives it, or asks whether to delete it.
        let at = row_at(&app, 3);
        context(&mut app, at);
        assert!(text(&app).contains(menu::UNARCHIVE));
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Archive {
                id: id(3),
                archived: false
            }]
        );
        // Its Diagnostics exports that conversation's alone.
        let at = row_at(&app, 3);
        context(&mut app, at);
        key(&mut app, "Down");
        key(&mut app, "Right");
        assert!(text(&app).contains(menu::EXPORT_ROW), "{}", text(&app));
        key(&mut app, "Return");
        assert!(!app.menu_open());
        assert_eq!(app.take_requests(), [Request::ExportConversation(id(3))]);
        let at = row_at(&app, 3);
        context(&mut app, at);
        key(&mut app, "Down");
        key(&mut app, "Down");
        key(&mut app, "Return");
        assert!(matches!(
            app.confirm().map(Confirm::purpose),
            Some(confirm::Purpose::Delete(of)) if *of == id(3)
        ));
        key(&mut app, "Escape");
        assert!(app.confirm().is_none() && app.take_requests().is_empty());
        // The bar's menu is back at F10.
        key(&mut app, "F10");
        assert!(app.menu_row().is_none());
        assert!(text(&app).contains("New conversation"));
        key(&mut app, "Escape");
        // Away from the list, S-F10 opens the open conversation's under
        // its row.
        app.set_focus(Focus::Composer);
        key(&mut app, "S-F10");
        assert_eq!(app.menu_row(), Some(&id(2)));
        assert!(app.menu.panel(0).unwrap().y > row_at(&app, 2).1);
        key(&mut app, "Escape");
        // A right press off the rows opens nothing.
        let list = app.regions.unwrap().list;
        context(&mut app, (list.x + 8, list.y + list.height as i64 - 4));
        assert!(!app.menu_open());
        // Archiving the open one closes it, and the most recent is the
        // most recent not archived.
        app.set_archived(&id(3), false);
        app.set_archived(&id(1), true);
        app.set_archived(&id(2), true);
        assert_eq!(app.active(), None);
        assert_eq!(app.most_recent(), Some(id(3)));
    }

    /// File → Prompts… lists them, the dialog edits one, and only the window's
    /// own keyboard saves it (DESIGN.md §13).
    #[test]
    fn a_prompt_dialog_goes_across_a_link_that_comes_back() {
        let mut old = app();
        old.live = true;
        old.open_prompt("System prompt");
        old.dialog_paste = Some(Asker::Prompt);
        old.pasted("typed ");
        key(&mut old, "C-s");
        old.take_requests();
        let asked = old.prompt_asks;
        old.prompt_link_lost("the connection ended".into());
        // It does not keep the window from taking the link back.
        assert!(!old.holding_input());
        let mut fresh = app();
        fresh.take_over_from(&mut old);
        fresh.live = true;
        assert!(fresh.modal() && old.prompt.is_none());
        assert!(fresh.prompt.as_ref().unwrap().text().starts_with("typed "));
        key(&mut fresh, "C-s");
        let requests = fresh.take_requests();
        let [Request::SetPrompt { ask, text, .. }] = requests.as_slice() else {
            panic!("{requests:?}");
        };
        assert_eq!(*ask, asked + 1);
        assert!(text.starts_with("typed "));
        // The answer to the save the link took is not the answer to this one.
        fresh.prompt_saved(asked, "saved".into());
        assert!(fresh.prompt.as_ref().unwrap().waiting());
        fresh.prompt_saved(asked + 1, "saved".into());
        assert!(!fresh.modal());
        // A paste it asked for follows it.
        let mut old = app();
        old.open_prompt("System prompt");
        old.dialog_paste = Some(Asker::Prompt);
        let mut fresh = app();
        fresh.take_over_from(&mut old);
        fresh.pasted("LATE ");
        assert!(fresh.prompt.as_ref().unwrap().text().starts_with("LATE "));
        // Another dialog is still what holds the link off.
        let mut held = app();
        held.set_key_path(Some("/nowhere/key".into()));
        held.open_key_dialog();
        assert!(held.holding_input());
    }

    #[test]
    fn a_chooser_told_new_marks_keeps_the_row_moved_to() {
        use crate::prompts::Prompts;
        let mut app = app();
        app.menu_action(menu::Action::Prompts);
        key(&mut app, "Down");
        let chosen = app.picker.as_ref().unwrap().selected().map(str::to_string);
        assert_eq!(chosen.as_deref(), Some("Classifier policy"));
        let mut entries = Prompts::default().entries();
        entries[0].custom = true;
        app.set_prompts(entries);
        let now = app.picker.as_ref().unwrap().selected().map(str::to_string);
        assert_eq!(now, chosen);
    }

    #[test]
    fn prompts_are_chosen_edited_and_saved_only_by_the_person() {
        use crate::prompts::{Entry, Name};
        let mut app = app();
        app.live = true;
        app.menu_action(menu::Action::Prompts);
        assert_eq!(app.take_requests(), [Request::ListPrompts]);
        assert_eq!(app.picking(), "prompt");
        assert!(text(&app).contains("Classifier policy, unconfined"));
        assert!(text(&app).contains("shipped"));
        app.input(
            Input::Key {
                chord: "Return",
                repeat: false,
            },
            &mut NoClipboard,
        );
        assert_eq!(app.picking(), "none");
        assert!(app.modal());
        assert!(text(&app).contains("System prompt"));
        // Chords of the window are the dialog's while it is open.
        key(&mut app, "C-n");
        assert_eq!(app.picking(), "none");
        assert!(app.take_requests().is_empty());
        // A paste it asked for goes in; it is saved as typed.
        app.dialog_paste = Some(Asker::Prompt);
        app.pasted("MINE ");
        key(&mut app, "C-s");
        let requests = app.take_requests();
        let [Request::SetPrompt {
            name, text: saved, ..
        }] = requests.as_slice()
        else {
            panic!("{requests:?}");
        };
        assert_eq!(*name, Name::System);
        assert!(saved.starts_with("MINE "));
        // It stays until the session answers: refused, with what was typed.
        assert!(app.modal());
        app.prompt_refused(app.prompt_asks, "the disk is full".into());
        assert!(app.modal());
        assert!(text(&app).contains("the disk is full"));
        assert!(app.prompt.as_ref().unwrap().text().starts_with("MINE "));
        // The key dialog does not open under it.
        app.set_key_path(Some(PATH.into()));
        app.open_key_dialog();
        assert!(app.dialog.is_none());
        // Kept, it closes.
        key(&mut app, "C-s");
        app.take_requests();
        app.prompt_saved(app.prompt_asks, "saved".into());
        assert!(!app.modal());
        assert_eq!(app.notice(), Some("saved"));
        // An answer to a dialog left closes no later one.
        app.open_prompt("Classifier policy");
        key(&mut app, "C-s");
        app.take_requests();
        key(&mut app, "Escape");
        app.open_prompt("System prompt");
        app.dialog_paste = Some(Asker::Prompt);
        app.pasted("typed ");
        let left = app.prompt_asks;
        app.prompt_saved(left, "Classifier policy saved".into());
        assert!(app.prompt.as_ref().unwrap().text().starts_with("typed "));
        app.prompt_refused(left, "Classifier policy stays as it was".into());
        assert_eq!(app.notice(), Some("Classifier policy stays as it was"));
        assert!(!app.prompt.as_ref().unwrap().waiting());
        // Nor one that waits for its own: only its own answer is its.
        key(&mut app, "C-s");
        app.take_requests();
        app.prompt_saved(left, "Classifier policy saved".into());
        app.prompt_refused(left, "Classifier policy stays as it was".into());
        assert!(app.prompt.as_ref().unwrap().waiting());
        // With the link gone no answer is coming, and it takes input again.
        let unanswered = app.prompt_asks;
        app.prompt_link_lost("the connection ended".into());
        assert!(!app.prompt.as_ref().unwrap().waiting());
        assert!(app.prompt.as_ref().unwrap().text().starts_with("typed "));
        assert!(text(&app).contains("the connection ended"));
        app.prompt_saved(unanswered, "saved after all".into());
        assert!(app.prompt.is_some());
        // Its Escape asks, having been changed; a second leaves.
        key(&mut app, "Escape");
        key(&mut app, "Escape");
        assert!(!app.modal());
        // A paste a closed dialog asked for reaches no later one.
        app.open_prompt("System prompt");
        let mut clipboard = crate::keydialog::tests::Recorder::default();
        app.key("C-v", false, &mut clipboard);
        assert_eq!(clipboard.pastes, 1);
        assert!(matches!(app.dialog_paste, Some(Asker::Prompt)));
        app.input(
            Input::Key {
                chord: "Escape",
                repeat: false,
            },
            &mut NoClipboard,
        );
        assert!(app.prompt.is_none() && app.dialog_paste.is_none());
        app.open_prompt("System prompt");
        let shown = app.prompt.as_ref().unwrap().text().to_string();
        app.pasted("LATE ");
        assert_eq!(app.prompt.as_ref().unwrap().text(), shown);
        key(&mut app, "Escape");
        // Far too small, it closes saying nothing was saved.
        app.open_prompt("System prompt");
        let small = Surface::new(320, 120, Scale::default()).unwrap();
        app.input(Input::Resize(small), &mut NoClipboard);
        assert!(app.prompt.is_none());
        let full = Surface::new(1024, 640, Scale::default()).unwrap();
        app.input(Input::Resize(full), &mut NoClipboard);
        // Told so, the chooser says it is the person's, and the dialog opens on it.
        app.set_prompts(vec![Entry {
            name: Name::System,
            text: "mine".into(),
            custom: true,
            trouble: None,
        }]);
        app.menu_action(menu::Action::Prompts);
        assert!(text(&app).contains("yours"));
        // The answer to its asking comes while it is open.
        app.set_prompts(vec![Entry {
            name: Name::System,
            text: "mine".into(),
            custom: true,
            trouble: Some("why".into()),
        }]);
        assert!(text(&app).contains("cannot be used"));
        key(&mut app, "Escape");
        app.open_prompt("System prompt");
        assert_eq!(app.prompt.as_ref().unwrap().text(), "mine");
        key(&mut app, "Escape");
        assert!(!app.modal());
        // A paste from the control seam, then the person's key: nothing is saved.
        let mut app = super::tests::app();
        app.open_prompt("System prompt");
        app.dialog_paste = Some(Asker::Prompt);
        app.pasted("SEAM ");
        app.live = true;
        key(&mut app, "C-s");
        assert!(app.take_requests().is_empty());
        // Input from the control seam, then the person's: nothing is saved.
        let mut app = super::tests::app();
        app.open_prompt("System prompt");
        app.live = false;
        app.input(
            Input::Key {
                chord: "x",
                repeat: false,
            },
            &mut NoClipboard,
        );
        app.live = true;
        app.dialog_paste = Some(Asker::Prompt);
        app.pasted("MINE ");
        key(&mut app, "C-s");
        assert!(app.take_requests().is_empty());
        assert!(app.modal(), "it stays, saying why");
        assert!(text(&app).contains("control seam"));
    }

    #[test]
    fn f10_or_a_press_on_file_opens_the_menu_and_its_items_act() {
        let mut app = app();
        key(&mut app, "F10");
        assert!(app.menu_open());
        assert!(text(&app).contains("New conversation"), "{}", text(&app));
        assert!(text(&app).contains("Set OpenRouter key\u{2026}"));
        // The open menu takes every key: C-n is consumed, not a new
        // conversation.
        key(&mut app, "C-n");
        assert!(app.take_requests().is_empty());
        key(&mut app, "Return");
        assert!(!app.menu_open());
        assert_eq!(app.picking(), "template");
        key(&mut app, "Escape");
        assert!(app.take_requests().is_empty());
        // The chord the item shows, with the menu closed, does the same.
        key(&mut app, "C-n");
        assert_eq!(app.picking(), "template");
        key(&mut app, "Escape");
        // A press on the header opens it; one on the sixth row exports,
        // and one on the eighth quits.
        for (row, request) in [(5, Request::Export), (7, Request::Quit)] {
            press(&mut app, CELL_WIDTH as i64 + 4, 4);
            assert!(app.menu_open());
            let panel = app.menu.panel(0).unwrap();
            press(&mut app, panel.x + 8, panel.y + (row * ROW) as i64 + 4);
            assert_eq!(app.take_requests(), [request]);
        }
        // A right press closes it and goes no further.
        key(&mut app, "F10");
        app.input(Input::Context { x: 600, y: 300 }, &mut NoClipboard);
        assert!(!app.menu_open());
        assert!(app.take_requests().is_empty());
        // Escape and F10 close it, and a press outside closes it and
        // goes no further.
        for chord in ["Escape", "F10"] {
            key(&mut app, "F10");
            key(&mut app, chord);
            assert!(!app.menu_open(), "{chord}");
        }
        key(&mut app, "F10");
        let transcript = app.regions.unwrap().transcript;
        press(&mut app, transcript.x + 40, transcript.y + 40);
        assert!(!app.menu_open());
        assert_eq!(app.focus(), Focus::Composer, "the press went no further");
        let requests = app.take_requests();
        assert!(
            requests.is_empty(),
            "the press opened nothing: {requests:?}"
        );
    }

    /// Whether any of a live press and release at `x`, `y` chose Help →
    /// Keys.
    fn press_live(app: &mut App, x: i64, y: i64) -> bool {
        [PointerPhase::Press, PointerPhase::Release]
            .into_iter()
            .fold(false, |chosen, phase| {
                let input = Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: false,
                    follow: false,
                };
                app.input_live(input, &mut NoClipboard) | chosen
            })
    }

    fn key_live(app: &mut App, chord: &str) -> bool {
        let input = Input::Key {
            chord,
            repeat: false,
        };
        app.input_live(input, &mut NoClipboard)
    }

    #[test]
    fn help_keys_by_the_live_pointer_or_keyboard_asks_for_the_key_list() {
        let mut app = app();
        let header = menu::bar(app.surface).header(2).unwrap();
        assert!(!press_live(&mut app, header.x + 4, header.y + 4));
        assert!(app.menu_open());
        assert!(text(&app).contains(keys::ITEM), "{}", text(&app));
        let panel = app.menu.panel(0).unwrap();
        assert!(press_live(&mut app, panel.x + 8, panel.y + 4));
        assert!(!app.menu_open());
        assert!(app.take_requests().is_empty());
        // The keyboard's way: F10, Right past Conversation to Help, Return.
        assert!(!key_live(&mut app, "F10"));
        assert!(!key_live(&mut app, "Right"));
        assert!(!key_live(&mut app, "Right"));
        assert!(key_live(&mut app, "Return"));
        assert!(!app.menu_open());
        // Asked once: the next input asks nothing.
        assert!(!key_live(&mut app, "Right"));
    }

    /// Only the live keyboard allows all in a conversation, by the card or the
    /// menu; through the control seam a card's answer is for that call alone.
    #[test]
    fn only_the_live_keyboard_allows_all_in_a_conversation() {
        let mut app = app();
        app.add_row(row(9, 1));
        app.set_active(id(9));
        assert_eq!(app.all_allowed(), Some(false));
        let toggled = |app: &App| {
            matches!(
                app.requests.last(),
                Some(Request::SetAllAllowed { on: true, .. })
            )
        };
        app.live = false;
        app.menu_action(menu::Action::AllowAll);
        assert!(!toggled(&app));
        app.live = true;
        app.menu_action(menu::Action::AllowAll);
        assert!(toggled(&app));
        app.set_all_allowed(vec![id(9).as_str().to_string()]);
        assert_eq!(app.all_allowed(), Some(true));
        assert!(app.status_line().contains(ALL_ALLOWED_STATUS));
        app.menu_action(menu::Action::AllowAll);
        assert!(matches!(
            app.requests.last(),
            Some(Request::SetAllAllowed { on: false, .. })
        ));

        let decided = |live: bool| {
            let mut app = crate::ui::tests::app();
            app.live = live;
            app.decide(id(9), 1, Some(confirm::Act::AllowAll));
            match app.requests.last() {
                Some(Request::Decide { answer, .. }) => answer.clone(),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(decided(true), Answer::AllowAll);
        assert_eq!(decided(false), Answer::Once(true));
    }

    /// Conversation → Auto mode in this workspace by the live keyboard
    /// asks for the mode; through the control seam's keys, nothing.
    #[test]
    fn only_the_live_keyboard_sets_a_workspaces_mode() {
        use td_ui::driven;
        let mut app = app();
        app.add_row(Row {
            workspace: Some(Workspace::Scratch),
            ..row(9, 1)
        });
        app.set_active(id(9));
        const CHORDS: &[&str] = &["F10", "Right", "Down", "Down", "Down", "Return"];
        let hex = |text: &str| -> String { text.bytes().map(|b| format!("{b:02x}")).collect() };
        let mut remote = crate::control::Remote { app: &mut app };
        for (n, chord) in CHORDS.iter().enumerate() {
            let line = format!("1\t{n}\tkey\t{}", hex(chord));
            driven::request(&mut remote, line.as_bytes());
        }
        assert!(!app.menu_open());
        assert!(app.take_requests().is_empty());
        for chord in CHORDS {
            key_live(&mut app, chord);
        }
        assert_eq!(
            app.take_requests(),
            [Request::SetMode {
                conversation: id(9),
                mode: Mode::Ask
            }]
        );
    }

    /// Help → Keys through the control seam's keys or pointer chooses the
    /// item, but the window's next input reports no choice: only one made
    /// inside `input_live` is, and the seam delivers through `input`.
    #[test]
    fn help_keys_through_the_control_seam_asks_for_no_key_list() {
        use td_ui::driven;
        let mut app = app();
        let hex = |text: &str| -> String { text.bytes().map(|b| format!("{b:02x}")).collect() };
        let mut remote = crate::control::Remote { app: &mut app };
        for (n, chord) in ["F10", "Right", "Right", "Return"].iter().enumerate() {
            let line = format!("1\t{n}\tkey\t{}", hex(chord));
            assert!(driven::request(&mut remote, line.as_bytes()).ends_with("changed"));
        }
        assert!(app.keys_chosen, "the seam's keys chose the item");
        assert!(!app.menu_open());
        assert!(!app.input_live(Input::Focus(true), &mut NoClipboard));
        let header = menu::bar(app.surface).header(2).unwrap();
        let mut lines = vec![(header.x + 4, header.y + 4)];
        let mut opened = menu::menu(app.surface, menu::State::default(), 1).unwrap();
        opened.open_bar(2).unwrap();
        let panel = opened.panel(0).unwrap();
        lines.push((panel.x + 8, panel.y + 4));
        let mut remote = crate::control::Remote { app: &mut app };
        for (n, (x, y)) in lines.into_iter().enumerate() {
            for phase in ["press", "release"] {
                let line = format!("1\t{}\tpointer\t{phase}\t{x}\t{y}", 10 + n);
                driven::request(&mut remote, line.as_bytes());
            }
        }
        assert!(app.keys_chosen, "the seam's pointer chose the item");
        assert!(!app.input_live(Input::Focus(true), &mut NoClipboard));
        assert!(app.take_requests().is_empty());
    }

    /// The open conversation's repository workspace has its card behind
    /// the status row: `C-S-w` and the Conversation menu ask the session
    /// for what it shows, the answer opens it modal over the body, notes
    /// stay out of it, a prepared repository asks again, and `C-S-w`
    /// closes it. A conversation without one says so, and an answer
    /// for another conversation shows nothing.
    #[test]
    fn a_repository_workspace_has_its_card_behind_the_status_row() {
        use crate::repo::Instructions;
        use crate::workspace::{Entry, Repositories};
        let mut app = app();
        // None for a conversation with no repository workspace.
        assert!(!app.status_line().contains("workspace"));
        key(&mut app, "C-S-w");
        assert!(app.take_requests().is_empty());
        assert!(app.notice().unwrap().contains("no repository workspace"));
        let repositories = Repositories {
            template: "td".into(),
            name: "td-1".into(),
            entries: vec![Entry {
                remote: "https://github.com/timmydo/td".into(),
                base: "main".into(),
                branch: "td-agent/td-1".into(),
                sparse: None,
                store: "/s/td".into(),
                repository: "/r/td".into(),
                id: "td".into(),
                checkout: "/w/td-1/td".into(),
            }],
        };
        let mut rows = app.rows().to_vec();
        for row in &mut rows {
            if row.id == id(1) {
                row.workspace = Some(Workspace::Repositories(repositories.clone()));
            }
        }
        app.set_rows(rows);
        assert!(
            app.status_line().contains(" | workspace: C-S-w |"),
            "{}",
            app.status_line()
        );
        key(&mut app, "C-S-w");
        assert_eq!(app.take_requests(), [Request::Workspace(id(1))]);
        let record = crate::card::Record {
            instructions: Ok(vec![crate::store::Instructed {
                checkout: "/w/td-1/td".into(),
                base: "a".repeat(40),
                read: Instructions::Found {
                    name: "AGENTS.md".into(),
                    text: "Read DESIGN.md first.".into(),
                },
                rules: Default::default(),
            }]),
            prepared: Ok(Vec::new()),
            removed: false,
            trusted: Ok(None),
        };
        // Another conversation's answer shows nothing.
        app.show_workspace(&id(2), &record);
        assert!(app.workspace_card().is_none());
        app.show_workspace(&id(1), &record);
        let card = app.workspace_card().unwrap();
        assert_eq!(card.len(), 3);
        assert!(app.messages_window().is_none());
        let shown = text(&app);
        assert!(shown.contains("Workspace td-1:"), "{shown}");
        assert!(shown.contains("Read DESIGN.md first."), "{shown}");
        // A note is counted, not added to the card.
        let unread = app.unread();
        app.note("a note while the card is open");
        assert_eq!(app.workspace_card().unwrap().len(), 3);
        assert_eq!(app.unread(), unread + 1);
        // It is what was read when it opened: a prepared repository asks
        // nothing, and an answer over it shows nothing.
        app.update(
            Update::Up(Up::Prepared {
                remote: "https://github.com/timmydo/td".into(),
            }),
            0,
        );
        assert!(app.take_requests().is_empty());
        let prepared = crate::card::Record {
            prepared: Ok(vec!["/r/td".into()]),
            ..record
        };
        app.show_workspace(&id(1), &prepared);
        assert!(text(&app).contains("not checked out yet"));
        // A paste is dropped, naming it.
        app.input(Input::Paste("pasted"), &mut NoClipboard);
        assert!(app
            .notice()
            .unwrap()
            .contains("while the workspace card was open"));
        // Its chord closes it; C-S-m does not.
        key(&mut app, "C-S-m");
        assert!(app.workspace_card().is_some());
        key(&mut app, "C-S-w");
        assert!(app.workspace_card().is_none());
        assert!(app.take_requests().is_empty());
        // Opened again, it reads again.
        key(&mut app, "C-S-w");
        assert_eq!(app.take_requests(), [Request::Workspace(id(1))]);
        app.show_workspace(&id(1), &prepared);
        assert!(text(&app).contains("/w/td-1/td (main on branch td-agent/td-1): checked out"));
        // Its trust chord, from the person's keyboard only, asks to trust
        // what it shows; shown trusted, to take the trust back.
        key(&mut app, crate::card::TRUST);
        assert!(app.take_requests().is_empty());
        key_live(&mut app, crate::card::TRUST);
        let digest = match crate::card::trust(app.repositories().unwrap().1, &prepared) {
            Some(crate::card::Trust::Untrusted(digest)) => digest,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            app.take_requests(),
            [Request::Trust {
                conversation: id(1),
                digest: Some(digest.clone())
            }]
        );
        assert!(app.workspace_card().is_some());
        let trusted = crate::card::Record {
            trusted: Ok(Some(digest)),
            ..prepared.clone()
        };
        app.reshow_workspace(&id(2), &trusted);
        assert!(!text(&app).contains("Trusted: "));
        // A card that came meanwhile waits through the refresh, and is
        // shown once the workspace card closes.
        app.settle = Duration::ZERO;
        app.ask(Card {
            conversation: id(1),
            call: 9,
            title: "Run a command".into(),
            details: vec!["make".into()],
            always: None,
            resume: false,
        });
        assert!(app.confirm().is_none());
        app.reshow_workspace(&id(1), &trusted);
        assert!(text(&app).contains("Trusted: "), "{}", text(&app));
        assert!(app.confirm().is_none());
        key_live(&mut app, crate::card::TRUST);
        assert_eq!(
            app.take_requests(),
            [Request::Trust {
                conversation: id(1),
                digest: None
            }]
        );
        key(&mut app, "Escape");
        assert!(app.workspace_card().is_none());
        assert!(app.confirm().is_some());
        // Closed, it is not shown again.
        app.reshow_workspace(&id(1), &trusted);
        assert!(app.workspace_card().is_none());
        key(&mut app, "Escape");
        assert_eq!(
            app.take_requests(),
            [Request::Decide {
                conversation: id(1),
                call: 9,
                answer: Answer::Once(false)
            }]
        );
        // The Conversation menu's item asks for it too.
        app.menu_action(menu::Action::Workspace);
        assert_eq!(app.take_requests(), [Request::Workspace(id(1))]);
        // Over another modal, an answer shows nothing.
        key(&mut app, "C-S-m");
        app.show_workspace(&id(1), &prepared);
        assert!(app.messages_window().is_some());
        assert!(app.workspace_card().is_none());
    }

    #[test]
    fn notes_are_counted_in_the_row_and_read_whole_in_the_messages_window() {
        let mut app = app();
        let long = format!("a refusal said by name: {}", "why ".repeat(200));
        app.note(long.clone());
        app.note("a second note");
        assert_eq!(app.unread(), 2);
        assert!(app.status_line().contains("| 2 new messages: C-S-m |"));
        assert!(!app.status_line().contains("refusal"));
        // C-S-m opens it, modal: every note whole, none unread after.
        key(&mut app, "C-S-m");
        let window = app.messages_window().unwrap();
        assert_eq!(window.len(), 2);
        assert_eq!(app.unread(), 0);
        assert!(!app.status_line().contains("new message"));
        assert!(text(&app).contains(crate::notes::TITLE), "{}", text(&app));
        // The window has every key: C-n starts nothing.
        key(&mut app, "C-n");
        assert!(app.take_requests().is_empty() && app.picker().is_none());
        // A note while it is open joins it and is read.
        app.note("a third note");
        assert_eq!(app.messages_window().unwrap().len(), 3);
        assert_eq!(app.unread(), 0);
        // A paste is not the window's: dropped, and said.
        app.input(Input::Paste("x"), &mut NoClipboard);
        assert!(app.notice().unwrap().contains("Messages window was open"));
        assert_eq!(app.messages_window().unwrap().len(), 4);
        key(&mut app, "Escape");
        assert!(app.messages_window().is_none());
        assert_eq!(app.focus(), Focus::Composer);
        // File → Messages… opens it too, and C-S-m closes it.
        app.menu_action(menu::Action::Messages);
        assert!(app.messages_window().is_some());
        key(&mut app, "C-S-m");
        assert!(app.messages_window().is_none());
        // Over another modal it does not open.
        key(&mut app, "C-n");
        key(&mut app, "C-S-m");
        assert!(app.messages_window().is_none() && app.picker().is_some());
        key(&mut app, "Escape");
        // Held, its chord opens it once and closes nothing.
        key(&mut app, "C-S-m");
        app.input(
            Input::Key {
                chord: "C-S-m",
                repeat: true,
            },
            &mut NoClipboard,
        );
        assert!(app.messages_window().is_some());
        // A window too narrow for the split still shows it, and it has
        // the keys.
        let narrow = Surface::new(400, 640, Scale::default()).unwrap();
        app.resize(narrow);
        assert!(app.regions.is_none());
        assert!(text(&app).contains("Messages:"), "{}", text(&app));
        key(&mut app, "Escape");
        assert!(app.messages_window().is_none());
        app.resize(Surface::new(1024, 640, Scale::default()).unwrap());
        // The key dialog replaces it: one modal at a time.
        app.set_key_path(Some(PATH.into()));
        key(&mut app, "C-S-m");
        app.open_key_dialog();
        assert!(app.dialog().is_some() && app.messages_window().is_none());
    }

    #[test]
    fn a_note_from_a_conversation_in_the_background_is_kept_with_its_title() {
        let mut app = app();
        app.background(
            &id(2),
            &Update::Up(Up::Event(Event {
                seq: 9,
                time: 0,
                kind: Kind::Notice {
                    text: crate::wake::notice(),
                },
            })),
            0,
        );
        assert_eq!(app.unread(), 1);
        assert!(
            app.notice().unwrap().starts_with("title 2: "),
            "{:?}",
            app.notice()
        );
    }

    #[test]
    fn without_a_key_the_status_row_says_so_until_one_is_stored() {
        let mut app = keyless();
        assert!(app.status_line().contains("| no key: F10 |"));
        assert!(text(&app).contains("Set OpenRouter key"));
        // The dialog is modal: the window's chords are its, consumed.
        for chord in ["C-n", "C-PageDown", "F6", "C-t"] {
            key(&mut app, chord);
        }
        assert!(app.take_requests().is_empty());
        assert_eq!(app.focus(), Focus::Composer);
        for c in KEY.chars() {
            key(&mut app, &c.to_string());
        }
        assert!(app.composed().is_empty(), "the composer took nothing");
        key(&mut app, "Return");
        let requests = app.take_requests();
        assert_eq!(
            requests,
            [Request::SaveKey {
                secret: Secret::new(KEY.into()),
                replace: false
            }]
        );
        assert!(!format!("{requests:?}").contains(KEY), "{requests:?}");
        // Refused: said in the dialog, which keeps its text.
        app.key_refused("the directory /x is writable by its group (mode 0775)".into());
        assert_eq!(app.dialog().unwrap().length(), KEY.len());
        assert!(text(&app).contains("writable by its group"));
        // Stored: the dialog closes and the row stops asking.
        app.key_saved(PATH);
        assert!(app.dialog().is_none());
        assert!(!app.status_line().contains("no key"));
        assert!(app.notice().unwrap().contains("the key is stored in"));
        assert!(!said(&app).contains(KEY));
    }

    #[test]
    fn a_stored_key_is_replaced_only_once_confirmed() {
        let mut app = keyless();
        for c in KEY.chars() {
            key(&mut app, &c.to_string());
        }
        key(&mut app, "Return");
        app.take_requests();
        app.key_exists();
        assert_eq!(app.dialog().unwrap().part(), "replace");
        assert!(text(&app).contains("A key is already stored; replace it?"));
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::SaveKey {
                secret: Secret::new(KEY.into()),
                replace: true
            }]
        );
        assert!(!said(&app).contains(KEY));
    }

    #[test]
    fn a_paste_reaches_the_dialog_that_asked_and_cancelling_clears_it() {
        use crate::keydialog::tests::Recorder;
        let mut app = keyless();
        let mut clipboard = Recorder::default();
        app.input(
            Input::Key {
                chord: "C-v",
                repeat: false,
            },
            &mut clipboard,
        );
        assert_eq!(clipboard.pastes, 1);
        // td-ui stops saying a paste is in flight before it hands it over.
        clipboard.inflight = false;
        app.input(Input::Paste(&format!("{KEY}\n")), &mut clipboard);
        assert_eq!(app.dialog().unwrap().length(), KEY.len());
        assert!(text(&app).contains(&"\u{2022}".repeat(KEY.len())));
        // Copying is refused, and the clipboard never offered the key.
        for chord in ["C-a", "C-c", "C-x"] {
            app.input(
                Input::Key {
                    chord,
                    repeat: false,
                },
                &mut clipboard,
            );
        }
        assert!(clipboard.copies.is_empty());
        assert!(text(&app).contains("a masked entry does not copy"));
        assert!(!said(&app).contains(KEY));
        key(&mut app, "Escape");
        assert!(app.dialog().is_none());
        assert!(app.take_requests().is_empty());
        // A paste the dialog asked for that comes after it closed is
        // dropped, never the composer's.
        let chord = |app: &mut App, chord, clipboard: &mut Recorder| {
            app.input(
                Input::Key {
                    chord,
                    repeat: false,
                },
                clipboard,
            )
        };
        let mut clipboard = Recorder::default();
        let mut app = keyless();
        chord(&mut app, "C-v", &mut clipboard);
        chord(&mut app, "Escape", &mut clipboard);
        assert!(app.dialog().is_none());
        clipboard.inflight = false;
        app.input(Input::Paste(KEY), &mut clipboard);
        assert!(app.composed().is_empty());
        assert!(app.notice().unwrap().contains("dropped"));
        assert!(!said(&app).contains(KEY));
        // One the clipboard gave up on leaves the composer's next paste
        // the composer's.
        let mut clipboard = Recorder::default();
        let mut app = keyless();
        chord(&mut app, "C-v", &mut clipboard);
        chord(&mut app, "Escape", &mut clipboard);
        clipboard.inflight = false;
        chord(&mut app, "x", &mut clipboard);
        app.input(Input::Paste("later"), &mut clipboard);
        assert_eq!(app.composed(), "xlater");
        // The control seam's inputs, with no clipboard, never release the
        // dialog's paste in flight.
        let mut clipboard = Recorder::default();
        let mut app = keyless();
        chord(&mut app, "C-v", &mut clipboard);
        app.input(
            Input::Key {
                chord: "Escape",
                repeat: false,
            },
            &mut NoClipboard,
        );
        app.input(Input::Focus(true), &mut NoClipboard);
        assert!(app.dialog().is_none());
        clipboard.inflight = false;
        app.input(Input::Paste(KEY), &mut clipboard);
        assert!(app.composed().is_empty());
        assert!(app.notice().unwrap().contains("dropped"));
        assert!(!said(&app).contains(KEY));
        // A paste the dialog did not ask for goes nowhere while it is
        // open, and the composer's once it is not.
        let mut app = keyless();
        app.input(Input::Paste("unasked"), &mut NoClipboard);
        assert_eq!(app.dialog().unwrap().length(), 0);
        assert!(app.composed().is_empty());
        key(&mut app, "Escape");
        app.input(Input::Paste("for the composer"), &mut NoClipboard);
        assert_eq!(app.composed(), "for the composer");
    }

    #[test]
    fn with_nowhere_to_store_a_key_the_dialog_does_not_open() {
        let mut app = app();
        key(&mut app, "F10");
        // Set OpenRouter key…, below New conversation… and the two
        // template items.
        for _ in 0..3 {
            key(&mut app, "Down");
        }
        key(&mut app, "Return");
        assert!(app.dialog().is_none());
        assert!(app.notice().unwrap().contains("nowhere to store a key"));
    }

    fn offers() -> Vec<Offer> {
        let offer = |id: &str, reasoning: bool| Offer {
            id: id.into(),
            price: "$1/$2".into(),
            usable: true,
            desktop: false,
            reasoning,
        };
        vec![
            offer("m/default", true),
            offer("m/conv", true),
            offer("m/plain", false),
        ]
    }

    /// A template is saved only by the window's own keyboard or pointer,
    /// from a dialog nothing else gave input to: one the control seam's
    /// keys typed into, or pressed Save in, saves nothing, even when the
    /// live keyboard presses it after; edited through the seam, the same.
    #[test]
    fn only_the_live_keyboard_saves_a_template() {
        let typed_live = |app: &mut App, text: &str| {
            for c in text.chars() {
                key_live(app, &c.to_string());
            }
        };
        let mut app = app();
        app.menu_action(menu::Action::NewTemplate);
        typed_live(&mut app, "td");
        key_live(&mut app, "Tab");
        typed_live(&mut app, "/srv/git/td");
        for _ in 0..4 {
            key_live(&mut app, "Tab");
        }
        assert_eq!(app.template_dialog().unwrap().part(), "network");
        key(&mut app, "o");
        typed_live(&mut app, "pen");
        key_live(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert!(app
            .template_dialog()
            .unwrap()
            .message()
            .unwrap()
            .contains("control seam"));
        key_live(&mut app, "Escape");
        assert!(app.template_dialog().is_none());
        app.menu_action(menu::Action::NewTemplate);
        typed_live(&mut app, "td");
        key_live(&mut app, "Tab");
        typed_live(&mut app, "/srv/git/td");
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        key_live(&mut app, "Escape");
        app.menu_action(menu::Action::NewTemplate);
        typed_live(&mut app, "td");
        key_live(&mut app, "Tab");
        typed_live(&mut app, "/srv/git/td");
        for _ in 0..4 {
            key_live(&mut app, "Tab");
        }
        typed_live(&mut app, "open");
        key_live(&mut app, "Return");
        let requests = app.take_requests();
        let [Request::SaveTemplate { template, .. }] = requests.as_slice() else {
            panic!("{requests:?}");
        };
        assert_eq!(template.network, Some(crate::config::Network::Open));
        app.template_saved("saved".into());
        // Edited through the seam, even unchanged, it saves nothing.
        app.edit_template(template.clone());
        assert_eq!(app.template_dialog().unwrap().text(5), "open");
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
    }

    /// File → New template… and the chooser's last row open the template
    /// dialog, modal; its Save is a request, which the session's refusal
    /// answers with the dialog kept, saying why, and its acceptance with
    /// the dialog closed; a paste goes to its field. Edit template…
    /// lists the templates made in the window, or says there are none;
    /// its choice is a request, and the template opens with Remove,
    /// which, confirmed, is a request too.
    #[test]
    fn templates_are_made_and_edited_through_the_template_dialog() {
        use crate::keydialog::tests::Recorder;
        let typed = |app: &mut App, text: &str| {
            for c in text.chars() {
                key_live(app, &c.to_string());
            }
        };
        let mut app = app();
        app.menu_action(menu::Action::EditTemplate);
        assert!(app.picker().is_none());
        assert!(app.notice().unwrap().contains("New template"));
        app.menu_action(menu::Action::NewTemplate);
        assert_eq!(app.template_dialog().unwrap().part(), "name");
        assert!(text(&app).contains("New template"));
        key_live(&mut app, "C-n");
        assert_eq!(app.picking(), "none");
        typed(&mut app, "td");
        key_live(&mut app, "Tab");
        let mut clipboard = Recorder::default();
        app.input_live(
            Input::Key {
                chord: "C-v",
                repeat: false,
            },
            &mut clipboard,
        );
        assert_eq!(clipboard.pastes, 1);
        clipboard.inflight = false;
        app.input_live(Input::Paste("/srv/git/td\n"), &mut clipboard);
        assert_eq!(app.template_dialog().unwrap().text(1), "/srv/git/td");
        key_live(&mut app, "Return");
        let requests = app.take_requests();
        let [Request::SaveTemplate {
            template,
            replacing: None,
        }] = requests.as_slice()
        else {
            panic!("{requests:?}");
        };
        assert_eq!(template.name, "td");
        assert_eq!(template.repos[0].remote, "file:///srv/git/td");
        app.template_refused("a template is named \"td\" already; choose another name".into());
        assert!(app
            .template_dialog()
            .unwrap()
            .message()
            .unwrap()
            .contains("already"));
        assert!(text(&app).contains("choose another name"));
        app.template_saved("the template \"td\" is saved".into());
        assert!(app.template_dialog().is_none());
        assert_eq!(app.notice(), Some("the template \"td\" is saved"));
        // The chooser's last row; Escape makes nothing.
        key_live(&mut app, "C-n");
        typed(&mut app, "New");
        key_live(&mut app, "Return");
        assert!(app.picker().is_none());
        assert_eq!(app.template_dialog().unwrap().part(), "name");
        key_live(&mut app, "Escape");
        assert!(app.template_dialog().is_none());
        assert!(app.take_requests().is_empty());
        // Edit template….
        app.set_saved_templates(vec![template.clone()]);
        app.menu_action(menu::Action::EditTemplate);
        assert_eq!(app.picking(), "edit-template");
        key_live(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.template_dialog().unwrap().editing(), Some("td"));
        assert!(text(&app).contains("Edit template"));
        for _ in 0..10 {
            key_live(&mut app, "Tab");
        }
        assert_eq!(app.template_dialog().unwrap().part(), "remove");
        key_live(&mut app, "Return");
        assert_eq!(app.template_dialog().unwrap().part(), "confirm");
        key_live(&mut app, "Tab");
        key_live(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::RemoveTemplate("td".into())]);
    }

    /// A paste the key dialog asked for, coming after it closed and the
    /// template dialog opened, is dropped, never typed into a plain
    /// field; the template dialog does not open over another modal, and
    /// says so.
    #[test]
    fn a_key_paste_never_reaches_the_template_dialog() {
        use crate::keydialog::tests::Recorder;
        let mut app = keyless();
        let mut clipboard = Recorder::default();
        app.input(
            Input::Key {
                chord: "C-v",
                repeat: false,
            },
            &mut clipboard,
        );
        assert_eq!(clipboard.pastes, 1);
        app.input(
            Input::Key {
                chord: "Escape",
                repeat: false,
            },
            &mut clipboard,
        );
        assert!(app.dialog().is_none());
        app.menu_action(menu::Action::NewTemplate);
        key(&mut app, "Tab");
        clipboard.inflight = false;
        app.input(Input::Paste(&format!("{KEY}\n")), &mut clipboard);
        assert_eq!(app.template_dialog().unwrap().text(1), "");
        assert!(app.notice().unwrap().contains("dropped"));
        assert!(!text(&app).contains(KEY));
        key(&mut app, "Escape");
        // Over the chooser, it says how instead.
        key(&mut app, "C-n");
        app.open_new_template(Some("/srv/git/td"));
        assert!(app.template_dialog().is_none());
        assert!(app.notice().unwrap().contains("/srv/git/td"));
    }

    /// An unconfined workspace (DESIGN.md §8) starts only from its card,
    /// which says what it gives; without the jail and with
    /// `unconfined_without_jail`, the chooser offers it alone, and a
    /// conversation's row and status say so.
    #[test]
    fn an_unconfined_workspace_starts_only_from_its_card() {
        let mut app = app();
        app.settle = Duration::ZERO;
        let choose = |app: &mut App, downs: usize| {
            key(app, "C-n");
            for _ in 0..downs {
                key(app, "Down");
            }
            key(app, "Return");
            answer_folders(app);
        };
        let answer = |app: &mut App, focus: &str| {
            for _ in 0..8 {
                if app.confirm().is_some_and(|c| c.focus() == focus) {
                    break;
                }
                key(app, "Tab");
            }
            assert_eq!(app.confirm().map(|c| c.focus()), Some(focus));
            key(app, "Return");
            assert!(app.confirm().is_none());
        };
        // Diagnose: the card, then a scratch workspace unconfined;
        // its Cancel starts nothing.
        key(&mut app, "C-n");
        for c in "Diagnose".chars() {
            key(&mut app, &c.to_string());
        }
        assert_eq!(
            app.picker().unwrap().selected(),
            Some(crate::config::DIAGNOSE)
        );
        assert!(text(&app).contains("runs as you"));
        key(&mut app, "Return");
        assert!(matches!(
            app.confirm().map(|c| c.purpose()),
            Some(confirm::Purpose::Unconfine(None))
        ));
        assert!(text(&app).contains("credentials"), "{}", text(&app));
        assert!(app.take_requests().is_empty());
        answer(&mut app, "run without the jail");
        assert_eq!(app.take_requests(), [Request::NewScratch(true)]);
        choose(&mut app, 2);
        answer(&mut app, "cancel");
        assert!(app.take_requests().is_empty());
        // Directory…, unconfined: the folder chooser, then the card.
        let owned = td_fs::TempDir::new("ui-unconfined").unwrap();
        let base = std::fs::canonicalize(owned.path()).unwrap();
        app.set_chooser_start(base.clone());
        choose(&mut app, 3);
        assert_eq!(app.chooser().unwrap().folder(), base);
        key(&mut app, "C-Return");
        assert!(app.chooser().is_none());
        assert!(matches!(
            app.confirm().map(|c| c.purpose()),
            Some(confirm::Purpose::Unconfine(Some(folder))) if *folder == base
        ));
        answer(&mut app, "run without the jail");
        assert_eq!(app.take_requests(), [Request::NewIn(base.clone(), true)]);
        // A card that waited behind the chooser waits behind this one too.
        app.set_chooser_start(base.clone());
        choose(&mut app, 3);
        app.ask(Card {
            conversation: id(1),
            call: 4,
            title: "Run a command".into(),
            details: vec!["make".into()],
            always: None,
            resume: false,
        });
        key(&mut app, "C-Return");
        assert!(matches!(
            app.confirm().map(|c| c.purpose()),
            Some(confirm::Purpose::Unconfine(Some(_)))
        ));
        // Cancel is focused first; the waiting card follows it.
        assert_eq!(app.confirm().map(|c| c.focus()), Some("cancel"));
        key(&mut app, "Return");
        assert!(matches!(
            app.confirm().map(|c| c.purpose()),
            Some(confirm::Purpose::Approve { call: 4, .. })
        ));
        answer(&mut app, "cancel");
        assert!(app
            .take_requests()
            .iter()
            .all(|request| !matches!(request, Request::NewIn(..) | Request::NewScratch(_))));
        // The plain Directory… after it asks nothing.
        app.set_chooser_start(base.clone());
        choose(&mut app, 1);
        key(&mut app, "C-Return");
        assert!(app.confirm().is_none());
        assert_eq!(app.take_requests(), [Request::NewIn(base, false)]);
        // Without the jail, only the unconfined built-ins are offered.
        app.set_templates(vec![("notes".into(), false)]);
        app.set_jailless(Some("no workspace jail".into()));
        key(&mut app, "C-n");
        let listed: Vec<String> = app
            .picker()
            .unwrap()
            .listing()
            .entries()
            .iter()
            .map(|entry| entry.name().to_string())
            .collect();
        assert_eq!(
            listed,
            ["Diagnose, unconfined", "Directory\u{2026}, unconfined"]
        );
        key(&mut app, "Return");
        answer(&mut app, "run without the jail");
        assert_eq!(app.take_requests(), [Request::NewScratch(true)]);
        // Its row and its status say so.
        app.add_row(Row {
            id: id(7),
            title: "loose".into(),
            activity: 1,
            state: RowState::Idle,
            paused: false,
            workspace: Some(Workspace::Scratch),
            unconfined: true,
            desktop: false,
            archived: false,
        });
        app.set_active(id(7));
        assert!(
            app.status_line().contains(UNCONFINED_STATUS),
            "{}",
            app.status_line()
        );
        assert!(text(&app).contains(UNCONFINED_MARK), "{}", text(&app));
    }

    /// Directory…, all the way: `C-n`, its row, and what was asked.
    fn ask_for_the_chooser(app: &mut App) -> Vec<PathBuf> {
        key(app, "C-n");
        key(app, "Down");
        key(app, "Return");
        assert!(app.picker().is_none());
        let asked = app.take_requests();
        let [Request::ListFolders {
            candidates,
            or_home: true,
            from: None,
        }] = asked.as_slice()
        else {
            panic!("it did not ask");
        };
        candidates.clone()
    }

    fn told(asked: &[PathBuf], folder: &str, names: &[&str]) -> View {
        told_from(asked, folder, names, None)
    }

    fn told_from(asked: &[PathBuf], folder: &str, names: &[&str], from: Option<&str>) -> View {
        View::Folders(crate::chooser::FoldersAnswer {
            asked: asked.to_vec(),
            from: from.map(str::to_string),
            read: Ok(crate::chooser::Folders {
                folder: folder.into(),
                entries: names
                    .iter()
                    .map(|name| (name.to_string(), String::new()))
                    .collect(),
                truncated: false,
            }),
        })
    }

    fn refused(asked: &[PathBuf], why: &str) -> View {
        View::Folders(crate::chooser::FoldersAnswer {
            asked: asked.to_vec(),
            from: None,
            read: Err(why.into()),
        })
    }

    fn listed(app: &App) -> Vec<String> {
        app.chooser()
            .unwrap()
            .listing()
            .entries()
            .iter()
            .map(|entry| entry.name().to_string())
            .collect()
    }

    /// The window reads no folder of its own, for the chooser or to start it:
    /// it opens on what the broker says, of folders no disk here has, and
    /// everything from there on is asked.
    #[test]
    fn the_chooser_shows_only_what_the_broker_says() {
        let mut app = app();
        // No home of the window's is asked for: the broker's own is its to find.
        assert_eq!(ask_for_the_chooser(&mut app), Vec::<PathBuf>::new());
        assert!(app.chooser().is_none(), "nothing has been told");
        for _ in 0..3 {
            app.input(Input::Hover(None), &mut NoClipboard);
        }
        assert!(app.chooser().is_none());
        app.apply(told(&[], "/far/away", &["one", "two"]));
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/far/away"));
        assert_eq!(listed(&app), ["one", "two"]);

        // In: it is asked for, and until told the chooser shows what it had,
        // however often the key comes.
        let inside = [PathBuf::from("/far/away/one")];
        for _ in 0..3 {
            key(&mut app, "Return");
        }
        assert_eq!(
            app.take_requests(),
            [Request::ListFolders {
                candidates: inside.to_vec(),
                or_home: false,
                from: None,
            }]
        );
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/far/away"));
        // It cannot be read: said, and the chooser stays.
        app.apply(refused(&inside, "/far/away/one: no such folder"));
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/far/away"));
        assert_eq!(listed(&app), ["one", "two"]);
        assert!(
            text(&app).contains("/far/away/one: no such folder"),
            "{}",
            text(&app)
        );
        // Now it can; and up again, with where it came from selected.
        key(&mut app, "Return");
        assert_eq!(app.take_requests().len(), 1);
        app.apply(told(&inside, "/far/away/one", &["in"]));
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/far/away/one"));
        key(&mut app, "Backspace");
        let parent = [PathBuf::from("/far/away")];
        assert_eq!(
            app.take_requests(),
            [Request::ListFolders {
                candidates: parent.to_vec(),
                or_home: false,
                from: Some("one".into()),
            }]
        );
        // What was asked before that is no answer to it.
        app.apply(told(&inside, "/far/away/one", &["other"]));
        assert_eq!(listed(&app), ["in"]);
        app.apply(refused(&inside, "too late"));
        assert!(!text(&app).contains("too late"), "{}", text(&app));
        app.apply(told_from(
            &parent,
            "/far/away",
            &["one", "two"],
            Some("two"),
        ));
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/far/away"));
        // Heard once: the same again answers nothing.
        app.apply(told(&parent, "/far/away", &["three"]));
        assert_eq!(listed(&app), ["one", "two"]);
        // It chooses there, and opens next by asking for where it chose from.
        key(&mut app, "C-Return");
        assert_eq!(
            app.take_requests(),
            [Request::NewIn("/far/away".into(), false)]
        );
        assert_eq!(ask_for_the_chooser(&mut app), [PathBuf::from("/far")]);
    }

    #[test]
    fn keys_while_the_chooser_comes_do_nothing_behind_it() {
        let typed = |app: &mut App, chord| {
            app.input(
                Input::Key {
                    chord,
                    repeat: false,
                },
                &mut NoClipboard,
            );
        };
        let mut app = app();
        app.settle = Duration::ZERO;
        for letter in ["h", "i"] {
            typed(&mut app, letter);
        }
        app.take_requests();
        let asked = ask_for_the_chooser(&mut app);
        for chord in ["n", "Return", "C-Return", "Backspace"] {
            typed(&mut app, chord);
        }
        assert_eq!(app.take_requests(), []);
        assert_eq!(app.composer.text(), "hi");
        app.apply(told(&asked, "/there", &["a"]));
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/there"));

        // Backing out does nothing but that: a turn being run goes on.
        let mut app = self::app();
        app.settle = Duration::ZERO;
        turn(&mut app, 1, "hello");
        let asked = ask_for_the_chooser(&mut app);
        typed(&mut app, "Escape");
        assert_eq!(app.take_requests(), []);
        app.apply(told(&asked, "/there", &["a"]));
        assert!(app.chooser().is_none());
    }

    #[test]
    fn a_chooser_waiting_for_a_folder_chooses_nothing_of_the_one_it_is_leaving() {
        let typed = |app: &mut App, chord| {
            app.input(
                Input::Key {
                    chord,
                    repeat: false,
                },
                &mut NoClipboard,
            );
        };
        let mut app = app();
        app.settle = Duration::ZERO;
        let asked = ask_for_the_chooser(&mut app);
        app.apply(told(&asked, "/there", &["a"]));
        app.take_requests();
        typed(&mut app, "Return");
        let requests = app.take_requests();
        let [Request::ListFolders { candidates, .. }] = requests.as_slice() else {
            panic!("asked for no folder: {requests:?}");
        };
        let candidates = candidates.clone();
        assert_eq!(candidates, [PathBuf::from("/there/a")]);
        typed(&mut app, "C-Return");
        typed(&mut app, "Backspace");
        assert_eq!(app.take_requests(), []);
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/there"));
        app.apply(told(&candidates, "/there/a", &[]));
        typed(&mut app, "C-Return");
        assert_eq!(
            app.take_requests(),
            [Request::NewIn(PathBuf::from("/there/a"), false)]
        );
    }

    /// An answer may be a while, which the person is shown as soon as it is asked.
    #[test]
    fn a_folder_asked_for_is_said_at_once() {
        let mut app = app();
        app.settle = Duration::ZERO;
        app.painted();
        let asked = ask_for_the_chooser(&mut app);
        assert!(app.dirty());
        assert!(app
            .status_line()
            .contains("reading folders: Escape cancels"));
        app.apply(told(&asked, "/there", &["a"]));
        assert!(!app.status_line().contains("reading folders"));
        app.painted();
        key(&mut app, "Return");
        assert!(app.dirty());
        assert!(text(&app).contains("reading /there/a"));
    }

    /// A scrollbar let go while a folder was asked for is let go.
    #[test]
    fn a_chooser_waiting_for_a_folder_lets_the_pointer_go() {
        let mut app = app();
        app.settle = Duration::ZERO;
        let asked = ask_for_the_chooser(&mut app);
        let many: Vec<String> = (0..200).map(|n| format!("folder{n:03}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        app.apply(told(&asked, "/there", &many));
        let list = app.chooser().unwrap().list_rect();
        let at = |app: &mut App, phase, y| {
            app.input(
                Input::Pointer {
                    phase,
                    x: list.x + i64::from(list.width) - 1,
                    y,
                    extend: false,
                    follow: false,
                },
                &mut NoClipboard,
            );
        };
        at(&mut app, PointerPhase::Press, list.y);
        let bottom = list.y + i64::from(list.height) - 1;
        at(&mut app, PointerPhase::Move, bottom);
        assert!(app.chooser().unwrap().first() > 0, "the bar is held");
        at(&mut app, PointerPhase::Move, list.y);
        key(&mut app, "Return");
        assert_eq!(app.take_requests().len(), 1);
        at(&mut app, PointerPhase::Release, list.y);
        let first = app.chooser().unwrap().first();
        at(
            &mut app,
            PointerPhase::Move,
            list.y + i64::from(list.height) - 1,
        );
        assert_eq!(app.chooser().unwrap().first(), first, "not held");
    }

    /// An answer that comes after the person has gone on is dropped, and what
    /// waited behind the chooser no longer waits.
    #[test]
    fn folders_told_after_the_person_moved_on_are_dropped() {
        let press = |app: &mut App, phase| {
            app.input(
                Input::Pointer {
                    phase,
                    x: 1,
                    y: 1,
                    extend: false,
                    follow: false,
                },
                &mut NoClipboard,
            );
        };
        let held = |app: &mut App, chord| {
            app.input(
                Input::Key {
                    chord,
                    repeat: true,
                },
                &mut NoClipboard,
            );
        };
        let typed = |app: &mut App, chord| {
            app.input(
                Input::Key {
                    chord,
                    repeat: false,
                },
                &mut NoClipboard,
            );
        };
        let there = |app: &mut App, asked: &[PathBuf]| app.apply(told(asked, "/there", &["a"]));

        // Backing out.
        let mut app = app();
        app.settle = Duration::ZERO;
        let asked = ask_for_the_chooser(&mut app);
        typed(&mut app, "Escape");
        there(&mut app, &asked);
        assert!(app.chooser().is_none());
        assert!(!app.modal());

        // A press; a release is of the one that asked, and is no move at all.
        let asked = ask_for_the_chooser(&mut app);
        press(&mut app, PointerPhase::Release);
        there(&mut app, &asked);
        assert!(app.chooser().is_some());
        key(&mut app, "Escape");
        assert!(app.chooser().is_none());
        let asked = ask_for_the_chooser(&mut app);
        press(&mut app, PointerPhase::Press);
        press(&mut app, PointerPhase::Release);
        there(&mut app, &asked);
        assert!(app.chooser().is_none());

        // A held key is the one that asked: it moves nothing, not the composer.
        let asked = ask_for_the_chooser(&mut app);
        let composed = app.composed().to_string();
        held(&mut app, "Return");
        assert_eq!(app.composed(), composed);
        there(&mut app, &asked);
        assert!(app.chooser().is_some());
        key(&mut app, "Escape");

        // Another modal opened meanwhile, and shut again.
        let asked = ask_for_the_chooser(&mut app);
        app.open_messages();
        there(&mut app, &asked);
        assert!(app.chooser().is_none(), "over the Messages window");
        assert!(app.messages_window().is_some());
        typed(&mut app, "Escape");
        assert!(app.messages_window().is_none());
        let asked = ask_for_the_chooser(&mut app);
        app.open_messages();
        typed(&mut app, "Escape");
        assert!(app.messages_window().is_none(), "its keys are its");
        there(&mut app, &asked);
        assert!(app.chooser().is_none(), "the person went on");

        // A folder asked for by a chooser since shut opens nothing.
        let asked = ask_for_the_chooser(&mut app);
        there(&mut app, &asked);
        key(&mut app, "Return");
        assert_eq!(app.take_requests().len(), 1);
        key(&mut app, "Escape");
        assert!(app.chooser().is_none());
        there(&mut app, &[PathBuf::from("/there/a")]);
        assert!(app.chooser().is_none());

        // The answer to an earlier question, the person having asked again.
        app.set_chooser_start("/later".into());
        let asked = ask_for_the_chooser(&mut app);
        assert_eq!(asked, [PathBuf::from("/later")]);
        there(&mut app, &[]);
        assert!(app.chooser().is_none(), "of a question not the last");
        there(&mut app, &asked);
        assert!(app.chooser().is_some());
        key(&mut app, "Escape");

        // Nor one that went for the key dialog, nor for its unconfined card.
        let inside = [PathBuf::from("/there/a")];
        let asked = ask_for_the_chooser(&mut app);
        there(&mut app, &asked);
        key(&mut app, "Return");
        assert_eq!(app.take_requests().len(), 1);
        app.set_key_path(Some("/nowhere/key".into()));
        app.open_key_dialog();
        assert!(app.dialog().is_some() && app.chooser().is_none());
        key(&mut app, "Escape");
        assert!(app.dialog().is_none());
        there(&mut app, &inside);
        assert!(app.chooser().is_none());
        app.set_chooser_start("/there".into());
        key(&mut app, "C-n");
        for _ in 0..3 {
            key(&mut app, "Down");
        }
        key(&mut app, "Return");
        assert_eq!(app.take_requests().len(), 1);
        there(&mut app, &[PathBuf::from("/there")]);
        key(&mut app, "C-Return");
        assert!(matches!(
            app.confirm().map(|c| c.purpose()),
            Some(confirm::Purpose::Unconfine(Some(_)))
        ));
        key(&mut app, "Return");
        assert!(app.confirm().is_none());
        there(&mut app, &inside);
        assert!(app.chooser().is_none(), "the card was answered");
        assert!(app.take_requests().is_empty());

        // A chooser that was not asked for holds no card back.
        key(&mut app, "C-n");
        app.ask(Card {
            conversation: id(1),
            call: 5,
            title: "Run a command".into(),
            details: vec!["make".into()],
            always: None,
            resume: false,
        });
        assert!(app.confirm().is_none());
        app.set_no_workspaces(Some("no workspace jail".into()));
        key(&mut app, "Down");
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert!(app.confirm().is_some());
        app.withdraw(&id(1), None);
        app.set_no_workspaces(None);

        // A card held for the chooser is shown when the person goes on, and
        // when it turns out it cannot open.
        let card = Card {
            conversation: id(1),
            call: 4,
            title: "Run a command".into(),
            details: vec!["make".into()],
            always: None,
            resume: false,
        };
        let asked = ask_for_the_chooser(&mut app);
        app.ask(card.clone());
        assert!(app.confirm().is_none(), "the chooser is coming");
        typed(&mut app, "x");
        assert!(app.confirm().is_none(), "a key does nothing while it comes");
        typed(&mut app, "Escape");
        assert!(app.confirm().is_some());
        there(&mut app, &asked);
        assert!(app.chooser().is_none());
        app.withdraw(&id(1), None);
        assert!(app.confirm().is_none());
        let asked = ask_for_the_chooser(&mut app);
        app.ask(card);
        assert!(app.confirm().is_none());
        app.apply(refused(&asked, "nowhere to read"));
        assert!(app.chooser().is_none() && app.confirm().is_some());
        assert!(app
            .log
            .last()
            .is_some_and(|n| n.contains("nowhere to read")));
        app.withdraw(&id(1), None);
    }

    /// What cannot be shown is a note, whatever a far broker says of it.
    #[test]
    fn folders_that_cannot_be_shown_are_a_note() {
        let mut app = app();
        for (folder, name) in [
            ("relative", "a"),
            ("/a", "../up"),
            ("/a", "in/side"),
            ("/a", "b\nc"),
            ("/a\nb", "a"),
        ] {
            let asked = ask_for_the_chooser(&mut app);
            app.apply(told(&asked, folder, &[name]));
            assert!(app.chooser().is_none(), "{folder:?} {name:?}");
            assert!(app
                .log
                .last()
                .is_some_and(|n| n.starts_with("the directory chooser: ")));
        }
        // And over a folder entered, it stays.
        let asked = ask_for_the_chooser(&mut app);
        app.apply(told(&asked, "/good", &["a"]));
        key(&mut app, "Return");
        assert_eq!(app.take_requests().len(), 1);
        app.apply(told(&[PathBuf::from("/good/a")], "/good/a", &["in/side"]));
        assert_eq!(app.chooser().unwrap().folder(), Path::new("/good"));
        assert_eq!(listed(&app), ["a"]);
    }

    #[test]
    fn a_new_conversation_chooses_its_workspace_template() {
        let mut app = app();
        // Without the jail there is nothing to choose: C-n starts a
        // conversation with no workspace, as File's item does.
        app.set_no_workspaces(Some("no workspace jail".into()));
        key(&mut app, "C-n");
        app.menu_action(menu::Action::New);
        assert_eq!(app.take_requests(), [Request::New, Request::New]);
        assert!(app.picker().is_none());
        app.set_no_workspaces(None);
        app.set_templates(vec![("notes".into(), false), ("td".into(), true)]);
        // The built-ins, then the templates in the order written, Empty
        // selected; the note says how a repository template prepares.
        key(&mut app, "C-n");
        assert_eq!(app.picking(), "template");
        let picker = app.picker().unwrap();
        let listed: Vec<&str> = picker
            .listing()
            .entries()
            .iter()
            .map(|entry| entry.name())
            .collect();
        assert_eq!(
            listed,
            [
                "Empty",
                "Directory\u{2026}",
                "notes",
                "td",
                "Diagnose, unconfined",
                "Directory\u{2026}, unconfined",
                "New template\u{2026}"
            ]
        );
        assert_eq!(picker.selected(), Some("Empty"));
        assert!(
            text(&app).contains("checked out in the background"),
            "{}",
            text(&app)
        );
        assert!(text(&app).contains("repositories"), "{}", text(&app));
        // The picker has every key: C-n starts nothing more.
        key(&mut app, "C-n");
        assert!(app.take_requests().is_empty());
        key(&mut app, "Return");
        assert!(app.picker().is_none());
        assert_eq!(app.take_requests(), [Request::NewScratch(false)]);
        for (downs, name) in [(2, "notes"), (3, "td")] {
            app.menu_action(menu::Action::New);
            for _ in 0..downs {
                key(&mut app, "Down");
            }
            key(&mut app, "Return");
            assert_eq!(app.take_requests(), [Request::NewFrom(name.into())]);
        }
        // Escape chooses nothing.
        key(&mut app, "C-n");
        key(&mut app, "Escape");
        assert!(app.picker().is_none() && app.take_requests().is_empty());
        let owned = td_fs::TempDir::new("ui-chooser").unwrap();
        let base = std::fs::canonicalize(owned.path()).unwrap();
        std::fs::create_dir(base.join("notes")).unwrap();
        app.set_chooser_start(base.clone());
        // Directory… opens the folder chooser.
        let directory = |app: &mut App| {
            key(app, "C-n");
            key(app, "Down");
            key(app, "Return");
            answer_folders(app);
        };
        directory(&mut app);
        assert!(app.picker().is_none());
        assert_eq!(app.chooser().unwrap().folder(), base);
        // The chooser has every key: C-n starts nothing.
        key(&mut app, "C-n");
        assert!(app.take_requests().is_empty());
        key(&mut app, "Return");
        answer_folders(&mut app);
        assert_eq!(app.chooser().unwrap().folder(), base.join("notes"));
        key(&mut app, "C-Return");
        assert!(app.chooser().is_none());
        assert_eq!(
            app.take_requests(),
            [Request::NewIn(base.join("notes"), false)]
        );
        // It opens next where it last chose from; Escape chooses nothing.
        directory(&mut app);
        assert_eq!(app.chooser().unwrap().folder(), base);
        key(&mut app, "Escape");
        assert!(app.chooser().is_none() && app.take_requests().is_empty());
        // Its folder gone, it opens elsewhere rather than not at all.
        std::fs::remove_dir_all(&base).unwrap();
        directory(&mut app);
        assert!(app
            .chooser()
            .is_some_and(|chooser| chooser.folder() != base));
        key(&mut app, "Escape");
        // A card that waited behind the picker waits behind the folder
        // chooser too: Directory… is not lost to it.
        key(&mut app, "C-n");
        app.ask(Card {
            conversation: id(1),
            call: 4,
            title: "Run a command".into(),
            details: vec!["make".into()],
            always: None,
            resume: false,
        });
        assert!(app.confirm().is_none());
        key(&mut app, "Down");
        key(&mut app, "Return");
        // And while it is coming, whatever else comes.
        assert!(app.chooser().is_none() && app.confirm().is_none());
        app.input(Input::Focus(true), &mut NoClipboard);
        assert!(app.chooser().is_none() && app.confirm().is_none());
        answer_folders(&mut app);
        assert!(app.chooser().is_some() && app.confirm().is_none());
        key(&mut app, "Escape");
        assert!(app.chooser().is_none() && app.confirm().is_some());
        app.withdraw(&id(1), None);
        // Workspace headings group conversations without another column.
        app.add_row(Row {
            workspace: Some(Workspace::Template("notes".into())),
            ..row(9, 1)
        });
        app.set_active(id(9));
        let at = row_of(&app, &Item::Conversation(id(9)));
        assert_eq!(app.cell(at, 0).text(), "… title 9");
        assert!(tree(&app).contains(&(0, "notes".into())));
        // The title fills the list without a sideways scrollbar.
        assert!(app.list.geometry().unwrap().horizontal().is_none());
        // Directory conversations retain the directory heading.
        app.add_row(Row {
            workspace: Some(Workspace::Directory("/home/u/src/notes".into())),
            ..row(8, 2)
        });
        let at = row_of(&app, &Item::Conversation(id(8)));
        assert_eq!(app.cell(at, 0).text(), "title 8");
        assert!(tree(&app).contains(&(0, "Directory…".into())));
        assert!(
            !app.status_line().contains("notes"),
            "{}",
            app.status_line()
        );
    }

    /// The status row says the open conversation's workspace's mode:
    /// the human's rules', else the configuration's, `ask` while the
    /// rules cannot be read; Conversation > Auto mode in this workspace
    /// asks the window for the other one.
    #[test]
    fn the_status_row_says_the_workspaces_mode_and_the_menu_changes_it() {
        let mut app = app();
        assert!(
            app.status_line().contains("| mode ask |"),
            "{}",
            app.status_line()
        );
        app.add_row(Row {
            workspace: Some(Workspace::Scratch),
            ..row(9, 1)
        });
        app.set_active(id(9));
        let key = Workspace::Scratch.key(&id(9));
        assert!(app.status_line().contains("| mode auto |"));
        app.set_modes(Some(vec![(key.clone(), Mode::Ask)]));
        assert!(
            app.status_line().contains("| mode ask |"),
            "{}",
            app.status_line()
        );
        // Not the control seam's.
        app.menu_action(menu::Action::AutoMode);
        assert!(app.take_requests().is_empty());
        app.live = true;
        app.menu_action(menu::Action::AutoMode);
        assert_eq!(
            app.take_requests(),
            [Request::SetMode {
                conversation: id(9),
                mode: Mode::Auto
            }]
        );
        app.set_modes(Some(vec![(key, Mode::Auto)]));
        app.menu_action(menu::Action::AutoMode);
        assert_eq!(
            app.take_requests(),
            [Request::SetMode {
                conversation: id(9),
                mode: Mode::Ask
            }]
        );
        app.set_modes(None);
        assert!(app.status_line().contains("| mode ask |"));
        app.set_without_jev(true);
        assert!(
            app.status_line()
                .contains("| mode ask, classifier without Jev |"),
            "{}",
            app.status_line()
        );
        app.set_without_jev(false);
        // No workspace: `ask`, and nothing to set.
        app.set_modes(Some(Vec::new()));
        app.add_row(row(8, 2));
        app.set_active(id(8));
        assert!(
            app.status_line().contains("| mode ask |"),
            "{}",
            app.status_line()
        );
        app.menu_action(menu::Action::AutoMode);
        assert!(app.take_requests().is_empty());
    }

    /// The status row says the open workspace's network policy: its
    /// template's own, else the configuration's; `off` for a template no
    /// longer configured and for a conversation with no workspace; the
    /// configuration's with none open.
    #[test]
    fn the_status_row_says_the_workspaces_network_policy() {
        let mut app = app();
        let network = |app: &App| {
            let line = app.status_line();
            let at = line.find("; web ").unwrap();
            line.get(at + 6..)
                .and_then(|rest| rest.split(' ').next())
                .unwrap()
                .to_string()
        };
        app.set_networks(&crate::config::Client {
            network: Network::Allowlist,
            template_shared: vec![
                crate::config::TemplateShared {
                    mcp: Vec::new(),
                    system: false,
                    name: "open".into(),
                    shared: None,
                    network: Some(Network::Open),
                    runtime: None,
                    sandbox: None,
                },
                crate::config::TemplateShared {
                    mcp: Vec::new(),
                    system: false,
                    name: "plain".into(),
                    shared: None,
                    network: None,
                    runtime: None,
                    sandbox: Some("default".into()),
                },
            ],
            ..crate::config::Client::default()
        });
        app.book.active = None;
        assert_eq!(network(&app), "allowlist");
        for (n, workspace, said) in [
            (9, Some(Workspace::Scratch), "allowlist"),
            (10, Some(Workspace::Template("open".into())), "open"),
            (11, Some(Workspace::Template("plain".into())), "allowlist"),
            (12, Some(Workspace::Template("gone".into())), "off"),
            (13, None, "off"),
            (
                14,
                Some(Workspace::Repositories(crate::workspace::Repositories {
                    template: "open".into(),
                    name: "w".into(),
                    entries: Vec::new(),
                })),
                "open",
            ),
            (
                15,
                Some(Workspace::Directory("/home/u/src".into())),
                "allowlist",
            ),
        ] {
            app.add_row(Row {
                workspace,
                ..row(n, 1)
            });
            app.set_active(id(n));
            assert_eq!(network(&app), said, "row {n}");
            if n == 11 {
                assert!(app
                    .status_line()
                    .contains("network sandbox profile; web allowlist"));
                assert!(!app.status_line().contains("network host"));
            }
        }
    }

    #[test]
    fn the_conversation_menu_chooses_the_effort_and_the_picker_the_model() {
        let mut app = app();
        app.set_offers(offers(), "medium");
        // Conversation > Effort > high, by the keys, from the menu built
        // as it opened.
        key(&mut app, menu::OPEN);
        for chord in ["Right", "Down", "Right", "Down", "Down", "Down", "Down"] {
            key(&mut app, chord);
        }
        key(&mut app, "Return");
        assert!(!app.menu_open());
        assert_eq!(
            app.take_requests(),
            [Request::Choose {
                model: None,
                effort: Some("high".into())
            }]
        );
        // The conversation logs it, and the window shows it.
        app.update(
            at(
                1,
                Kind::Choice {
                    model: None,
                    effort: Some("high".into()),
                },
            ),
            0,
        );
        assert_eq!(app.effort(), "high");
        assert!(
            app.status_line().contains("| m/default high |"),
            "{}",
            app.status_line()
        );
        assert!(text(&app).contains("reasoning effort high, from the next request"));
        // The menu opened again checks it.
        key(&mut app, menu::OPEN);
        let checked: Vec<&str> = (0..)
            .map_while(|n| app.menu.model().node(n).copied())
            .filter(|n| n.row.checked)
            .map(|n| n.row.label)
            .collect();
        assert_eq!(checked, ["high", "balanced"]);
        key(&mut app, "Escape");
        // Conversation > Model... opens the picker on the conversation's
        // model; typing filters and Return chooses, the effort kept.
        app.menu_action(menu::Action::Model);
        let picker = app.picker().unwrap();
        assert_eq!(picker.selected(), Some("m/default"));
        for c in ["p", "l", "a"] {
            key(&mut app, c);
        }
        assert_eq!(app.picker().unwrap().selected(), Some("m/plain"));
        key(&mut app, "Return");
        assert!(app.picker().is_none());
        assert_eq!(
            app.take_requests(),
            [Request::Choose {
                model: Some("m/plain".into()),
                effort: Some("high".into())
            }]
        );
        app.update(
            at(
                2,
                Kind::Choice {
                    model: Some("m/plain".into()),
                    effort: Some("high".into()),
                },
            ),
            0,
        );
        // A model that takes no effort says so, and its Effort is off.
        assert!(
            app.status_line().contains("| m/plain no reasoning |"),
            "{}",
            app.status_line()
        );
        app.refresh_menu();
        let effort = (0..)
            .map_while(|n| app.menu.model().node(n).copied())
            .find(|n| n.row.label == menu::EFFORT)
            .unwrap();
        assert!(!effort.row.enabled);
        // Escape closes the picker with nothing chosen; opening another
        // conversation closes it too, and shows that one's choice.
        app.open_picker();
        key(&mut app, "Escape");
        assert!(app.picker().is_none() && app.take_requests().is_empty());
        app.open_picker();
        assert!(app.picker().is_some());
        app.set_active(id(2));
        assert!(app.picker().is_none());
        assert_eq!((app.model(), app.effort()), ("m/default", "medium"));
    }

    /// Conversation → Routing asks for the open conversation's routing,
    /// checked at once and said when logged; the configuration's is
    /// checked until one is chosen, and another conversation shows its
    /// own.
    #[test]
    fn the_conversation_menu_chooses_the_routing() {
        let mut app = app();
        app.set_default_routing("cheapest");
        assert_eq!(app.routing(), "cheapest");
        app.menu_action(menu::Action::Routing("nitro"));
        assert_eq!(
            app.take_requests(),
            [Request::Route {
                routing: Some("nitro".into())
            }]
        );
        assert_eq!(app.routing(), "nitro");
        app.update(
            at(
                1,
                Kind::Routing {
                    routing: Some("nitro".into()),
                },
            ),
            0,
        );
        assert!(text(&app).contains("routing nitro, from the next request"));
        app.refresh_menu();
        let checked: Vec<&str> = (0..)
            .map_while(|n| app.menu.model().node(n).copied())
            .filter(|n| n.row.checked)
            .map(|n| n.row.label)
            .collect();
        assert!(
            checked.contains(&"nitro") && !checked.contains(&"cheapest"),
            "{checked:?}"
        );
        app.set_active(id(2));
        assert_eq!(app.routing(), "cheapest");
    }

    /// Two choices made before the conversation logs the first: the
    /// second keeps what the first chose.
    #[test]
    fn a_choice_made_before_the_last_is_logged_builds_on_it() {
        let mut app = app();
        app.set_offers(offers(), "medium");
        app.menu_action(menu::Action::Model);
        for c in ["p", "l", "a"] {
            key(&mut app, c);
        }
        key(&mut app, "Return");
        app.menu_action(menu::Action::Effort("high"));
        let plain = Some("m/plain".to_string());
        assert_eq!(
            app.take_requests(),
            [
                Request::Choose {
                    model: plain.clone(),
                    effort: None
                },
                Request::Choose {
                    model: plain.clone(),
                    effort: Some("high".into())
                }
            ]
        );
        // The first logged leaves the second still asked for.
        app.update(
            at(
                1,
                Kind::Choice {
                    model: plain.clone(),
                    effort: None,
                },
            ),
            0,
        );
        // A model that takes no effort is said to have none.
        assert!(text(&app).contains("m/plain, no reasoning, from"));
        app.menu_action(menu::Action::Effort("low"));
        assert_eq!(
            app.take_requests(),
            [Request::Choose {
                model: plain,
                effort: Some("low".into())
            }]
        );
    }

    /// A, then B, then A again, asked during one turn: the logged B does
    /// not hide the A asked after it.
    #[test]
    fn choices_asked_are_matched_to_their_events_in_order() {
        let mut app = app();
        app.set_offers(offers(), "medium");
        let pick = |model: &str| (Some(model.to_string()), None);
        for model in ["m/conv", "m/plain", "m/conv"] {
            let (model, effort) = pick(model);
            app.choose(model, effort);
        }
        app.take_requests();
        for (seq, model) in [(1, "m/conv"), (2, "m/plain")] {
            let (model, effort) = pick(model);
            app.update(at(seq, Kind::Choice { model, effort }), 0);
        }
        app.menu_action(menu::Action::Effort("high"));
        assert_eq!(
            app.take_requests(),
            [Request::Choose {
                model: Some("m/conv".into()),
                effort: Some("high".into())
            }]
        );
        // The picker opens on the model asked for last.
        app.open_picker();
        assert_eq!(app.picker().unwrap().selected(), Some("m/conv"));
    }

    #[test]
    fn the_key_dialog_replaces_the_picker() {
        let mut app = app();
        app.set_offers(offers(), "medium");
        app.open_picker();
        assert!(app.picker().is_some());
        // With nowhere to store a key, no dialog, and the picker stays.
        app.open_key_dialog();
        assert!(app.picker().is_some() && app.dialog().is_none());
        app.set_key_path(Some(PATH.into()));
        app.open_key_dialog();
        assert!(app.picker().is_none() && app.dialog().is_some());
    }

    /// A conversation being deleted while its workspace is asked neither
    /// opens nor takes a message, and the list says so; what its workspace
    /// reports is asked on a loss card, Cancel focused, until answered:
    /// set aside when the window loses the keyboard and asked again when
    /// it comes back, Cancel keeping both, the action deleting both.
    #[test]
    fn a_deletion_that_would_lose_work_is_asked_until_answered() {
        let mut app = app();
        app.settle = Duration::ZERO;
        app.set_closing(&id(1), Some("deleting"));
        assert!(app.active().is_none(), "the open one is closed");
        assert!(app.closing(&id(1)));
        assert_eq!(app.most_recent(), Some(id(3)));
        let entry = app.directory().into_iter().find(|e| e.id == id(1)).unwrap();
        assert!(entry.failed, "nothing is delivered to it meanwhile");
        let index = row_of(&app, &Item::Conversation(id(1)));
        assert_eq!(app.cell(index, 0).text(), "× title 1");
        // Previous and next pass over it: above the next, it is not.
        app.set_active(id(3));
        key(&mut app, "C-PageUp");
        assert!(app.take_requests().is_empty());
        assert!(app
            .notice()
            .is_none_or(|n| !n.contains("while td-agent is deleting it")));
        app.open(id(1));
        assert!(app.take_requests().is_empty());
        assert!(app
            .notice()
            .unwrap()
            .contains("while td-agent is deleting it"));
        let lost =
            vec!["/w/td-1/td (branch td-agent/td-1): 2 changed or untracked files".to_string()];
        app.ask_removal(id(1), "title 1".into(), lost.clone(), false);
        let asked = |app: &App| matches!(app.confirm().map(Confirm::purpose), Some(confirm::Purpose::Remove(of)) if *of == id(1));
        assert!(asked(&app));
        assert_eq!(app.confirm().unwrap().focus(), "cancel");
        let shown = text(&app);
        assert!(shown.contains(confirm::REMOVE_TITLE), "{shown}");
        assert!(shown.contains("2 changed or untracked files"), "{shown}");
        assert_eq!(app.cell(index, 0).text(), "? title 1");
        assert_eq!(app.cell(index, 0).lead(), Some(Lead::Badge));
        // Set aside with the keyboard, and asked again when it is back.
        app.input(Input::Focus(false), &mut NoClipboard);
        assert!(app.confirm().is_none());
        app.input(Input::Focus(true), &mut NoClipboard);
        assert!(asked(&app));
        // Cancel keeps both.
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Remove {
                id: id(1),
                remove: false
            }]
        );
        assert!(app.confirm().is_none());
        // Asked again, the action deletes both.
        app.ask_removal(id(1), "title 1".into(), lost, false);
        key(&mut app, "Tab");
        assert_eq!(app.confirm().unwrap().focus(), "remove");
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Remove {
                id: id(1),
                remove: true
            }]
        );
        app.set_closing(&id(1), None);
        assert!(!app.closing(&id(1)));
        app.open(id(1));
        assert_eq!(app.take_requests(), [Request::Open(id(1))]);
        // Archiving says so in the list and on its card.
        app.set_closing(&id(2), Some("archiving"));
        let index = row_of(&app, &Item::Conversation(id(2)));
        assert_eq!(app.cell(index, 0).text(), "↓ title 2");
        assert_eq!(app.cell(index, 0).lead(), Some(Lead::Quiet));
        app.open(id(2));
        assert!(app
            .notice()
            .unwrap()
            .contains("while td-agent is archiving it"));
        app.ask_removal(id(2), "title 2".into(), vec!["/w/x: 1 commit".into()], true);
        let shown = text(&app);
        assert!(
            shown.contains(confirm::ARCHIVE_TITLE) && shown.contains("Archiving"),
            "{shown}"
        );
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Remove {
                id: id(2),
                remove: true
            }]
        );
    }

    /// A template's remotes no admission covers are asked about on a
    /// card, Cancel focused: Admit asks the window to admit them and make
    /// the workspace, Cancel or Escape makes nothing and says so, a key
    /// that comes as it is shown decides nothing, and nothing is asked
    /// over another question.
    #[test]
    fn a_template_whose_remotes_are_not_admitted_asks_on_a_card() {
        let mut app = app();
        app.settle = Duration::ZERO;
        let remotes = vec![
            "https://example.org/a/td".to_string(),
            "git@example.org:a/b".to_string(),
        ];
        let asked = |app: &App| match app.confirm().map(Confirm::purpose) {
            Some(confirm::Purpose::Admit { template, remotes }) => {
                Some((template.clone(), remotes.clone()))
            }
            _ => None,
        };
        app.ask_admission("td".into(), remotes.clone());
        assert_eq!(asked(&app), Some(("td".to_string(), remotes.clone())));
        assert_eq!(app.confirm().unwrap().focus(), "cancel");
        let shown = text(&app);
        assert!(shown.contains("Admit remotes"), "{shown}");
        assert!(shown.contains("https://example.org/a/td"), "{shown}");
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert!(app.confirm().is_none());
        // Said in a note: nothing was made.
        assert_eq!(app.unread(), 1);
        app.ask_admission("td".into(), remotes.clone());
        key(&mut app, "Escape");
        assert!(app.take_requests().is_empty() && app.confirm().is_none());
        app.ask_admission("td".into(), remotes.clone());
        key(&mut app, "Tab");
        assert_eq!(app.confirm().unwrap().focus(), "admit");
        key(&mut app, "Return");
        assert_eq!(
            app.take_requests(),
            [Request::Admit {
                template: "td".into(),
                remotes: remotes.clone()
            }]
        );
        assert!(app.confirm().is_none());
        // Just shown, it takes no key: one meant for the chooser.
        app.settle = Duration::from_secs(60);
        app.ask_admission("td".into(), remotes.clone());
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert!(app.take_requests().is_empty());
        assert_eq!(app.confirm().unwrap().focus(), "cancel");
        // Set aside with the keyboard, decided nothing, and asked again
        // when it comes back.
        app.settle = Duration::ZERO;
        key(&mut app, "Escape");
        app.take_requests();
        app.ask_admission("td".into(), remotes.clone());
        key(&mut app, "Tab");
        let unread = app.unread();
        app.input(Input::Focus(false), &mut NoClipboard);
        assert!(app.confirm().is_none() && app.take_requests().is_empty());
        assert_eq!(app.unread(), unread);
        app.input(Input::Focus(true), &mut NoClipboard);
        assert_eq!(asked(&app), Some(("td".to_string(), remotes.clone())));
        assert_eq!(app.confirm().unwrap().focus(), "cancel");
        // Over another question, nothing is asked, and that is said.
        let unread = app.unread();
        app.ask_admission("other".into(), remotes);
        assert_eq!(asked(&app).map(|(template, _)| template), Some("td".into()));
        assert_eq!(app.unread(), unread + 1);
    }

    /// A card is shown for the open conversation whenever nothing else is
    /// modal, Cancel focused: Return or Escape refuses its call, Allow
    /// lets it run, and the decision goes to the conversation that asked.
    /// Losing the keyboard sets it aside; another conversation's waits,
    /// its row saying it asks; a withdrawn one closes.
    #[test]
    fn a_card_asks_the_person_and_their_answer_goes_to_its_conversation() {
        let mut app = app();
        app.settle = Duration::ZERO;
        app.set_active(id(2));
        let card = |conversation: u8, call: u64| Card {
            conversation: id(conversation),
            call,
            title: "Run a command".into(),
            details: vec!["In the workspace:".into(), "make".into()],
            always: None,
            resume: false,
        };
        let decided = |conversation: u8, call: u64, allow: bool| Request::Decide {
            conversation: id(conversation),
            call,
            answer: Answer::Once(allow),
        };
        let shown = |app: &App| match app.confirm().map(Confirm::purpose) {
            Some(confirm::Purpose::Approve { conversation, call }) => {
                Some((conversation.clone(), *call))
            }
            _ => None,
        };
        let says = |app: &App, of: u8| {
            let at = row_of(app, &Item::Conversation(id(of)));
            app.cell(at, 0)
                .text()
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string()
        };
        app.ask(card(3, 7));
        assert!(app.confirm().is_none(), "another conversation's waits");
        assert_eq!(says(&app, 3), "?");
        app.ask(card(2, 5));
        assert_eq!(shown(&app), Some((id(2), 5)));
        assert_eq!(app.confirm().unwrap().focus(), "cancel");
        assert!(text(&app).contains("Run a command"));
        key(&mut app, "C-n");
        assert!(app.take_requests().is_empty(), "keys are the card's");
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [decided(2, 5, false)]);
        assert!(app.confirm().is_none());
        app.ask(card(2, 6));
        key(&mut app, "Escape");
        assert_eq!(app.take_requests(), [decided(2, 6, false)]);
        app.ask(card(2, 8));
        assert_eq!(app.confirm().unwrap().focus(), "cancel");
        key(&mut app, "Tab");
        assert_eq!(app.confirm().unwrap().focus(), "allow");
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [decided(2, 8, true)]);
        // Two cards come one after the other.
        app.ask(card(2, 10));
        app.ask(card(2, 11));
        key(&mut app, "Escape");
        assert_eq!(shown(&app), Some((id(2), 11)));
        key(&mut app, "Escape");
        assert_eq!(
            app.take_requests(),
            [decided(2, 10, false), decided(2, 11, false)]
        );
        // Set aside for the menu, decided nothing, and back when it closes.
        let typed = |app: &mut App, chord: &str| {
            app.input(
                Input::Key {
                    chord,
                    repeat: false,
                },
                &mut NoClipboard,
            );
        };
        app.ask(card(2, 9));
        typed(&mut app, menu::OPEN);
        assert!(app.confirm().is_none() && app.menu_open());
        assert!(app.take_requests().is_empty());
        typed(&mut app, "Escape");
        assert!(!app.menu_open());
        assert_eq!(shown(&app), Some((id(2), 9)));
        assert!(app.take_requests().is_empty());
        // Its menu reaches Quit, the card still undecided.
        typed(&mut app, menu::OPEN);
        app.menu_action(menu::Action::Quit);
        assert_eq!(app.take_requests(), [Request::Quit]);
        typed(&mut app, "Escape");
        assert_eq!(shown(&app), Some((id(2), 9)));
        // The bar and the list make way too; a press on the card does not.
        let header = menu::bar(app.surface).header(2).unwrap();
        press(&mut app, header.x + 1, header.y + 1);
        assert!(app.confirm().is_none(), "the bar");
        typed(&mut app, "Escape");
        assert_eq!(shown(&app), Some((id(2), 9)));
        // Another conversation is a press away, with its own card; this one
        // stays undecided, to be back with its conversation.
        press_row(&mut app, &Item::Conversation(id(3)), 8);
        assert_eq!(app.take_requests(), [Request::Open(id(3))]);
        assert_eq!(shown(&app), Some((id(3), 7)));
        press_row(&mut app, &Item::Conversation(id(2)), 8);
        assert_eq!(app.take_requests(), [Request::Open(id(2))]);
        assert_eq!(shown(&app), Some((id(2), 9)));
        // Where the card lies over the list, the press is the card's.
        let rect = app.confirm().unwrap().rect();
        assert!(app.regions.unwrap().list.contains(rect.x + 1, rect.y + 1));
        typed(&mut app, "Tab");
        assert_eq!(app.confirm().unwrap().focus(), "allow");
        press(&mut app, rect.x + 1, rect.y + 1);
        assert_eq!(app.confirm().unwrap().focus(), "allow");
        assert_eq!(shown(&app), Some((id(2), 9)));
        assert!(app.take_requests().is_empty());
        app.withdraw(&id(2), Some(9));
        assert!(app.take_requests().is_empty());
        // A press ended by anything but its release brings the card back too.
        app.ask(card(2, 9));
        let row = |app: &App, phase| Input::Pointer {
            phase,
            x: app.regions.unwrap().list.x + 8,
            y: app.regions.unwrap().list.y + 4,
            extend: false,
            follow: false,
        };
        let held = row(&app, PointerPhase::Press);
        app.input(held, &mut NoClipboard);
        assert!(app.confirm().is_none());
        app.input(Input::CancelPointer, &mut NoClipboard);
        assert_eq!(shown(&app), Some((id(2), 9)));
        let held = row(&app, PointerPhase::Press);
        app.input(held, &mut NoClipboard);
        assert!(app.confirm().is_none());
        app.input(Input::Focus(false), &mut NoClipboard);
        app.input(Input::Focus(true), &mut NoClipboard);
        assert_eq!(shown(&app), Some((id(2), 9)));
        let _ = app.take_requests();
        app.withdraw(&id(2), Some(9));
        // A pointer held over something else does not hold a card back.
        app.capture = Some(Capture::Transcript);
        app.ask(card(2, 9));
        assert_eq!(shown(&app), Some((id(2), 9)));
        app.withdraw(&id(2), Some(9));
        assert!(app.take_requests().is_empty());
        // Set aside with the keyboard, armed or not, and decided nothing.
        app.ask(card(2, 9));
        key(&mut app, "Tab");
        app.input(Input::Focus(false), &mut NoClipboard);
        assert!(app.confirm().is_none());
        assert!(app.take_requests().is_empty());
        app.input(Input::Focus(true), &mut NoClipboard);
        assert_eq!(shown(&app), Some((id(2), 9)));
        assert_eq!(app.confirm().unwrap().focus(), "cancel");
        // Withdrawn, it closes, and nothing is decided.
        app.withdraw(&id(2), Some(9));
        assert!(app.confirm().is_none());
        assert!(app.take_requests().is_empty());
        // Opening the conversation that asked shows its card; its process
        // ending withdraws them all.
        app.set_active(id(3));
        assert_eq!(shown(&app), Some((id(3), 7)));
        app.withdraw(&id(3), None);
        assert!(app.confirm().is_none() && app.cards().is_empty());
        assert_ne!(says(&app, 3), "?");
        // A modal open first goes first.
        app.open_delete();
        app.ask(card(3, 12));
        assert!(matches!(
            app.confirm().map(Confirm::purpose),
            Some(confirm::Purpose::Delete(_))
        ));
        key(&mut app, "Escape");
        assert_eq!(shown(&app), Some((id(3), 12)));
    }

    /// A card's "always" answers go to the window with what they would
    /// remember: each deny here or everywhere, and the allow here.
    #[test]
    fn a_cards_always_answers_carry_what_they_remember() {
        let bodies = vec!["shell cargo test".to_string()];
        for (tabs, answer) in [
            (0, Answer::Once(false)),
            (
                1,
                Answer::Always {
                    allow: false,
                    everywhere: false,
                    bodies: bodies.clone(),
                },
            ),
            (
                2,
                Answer::Always {
                    allow: false,
                    everywhere: true,
                    bodies: bodies.clone(),
                },
            ),
            (
                3,
                Answer::Always {
                    allow: true,
                    everywhere: false,
                    bodies: bodies.clone(),
                },
            ),
            (4, Answer::Once(true)),
        ] {
            let mut app = app();
            app.settle = Duration::ZERO;
            app.set_active(id(2));
            app.ask(Card {
                conversation: id(2),
                call: 4,
                title: "Run a command".into(),
                details: vec!["cargo test".into()],
                resume: false,
                always: Some(crate::rules::Offer::Rules(crate::rules::Always {
                    allow: true,
                    bodies: bodies.clone(),
                })),
            });
            for _ in 0..tabs {
                key(&mut app, "Tab");
            }
            key(&mut app, "Return");
            assert_eq!(
                app.take_requests(),
                [Request::Decide {
                    conversation: id(2),
                    call: 4,
                    answer
                }],
                "{tabs}"
            );
        }
    }

    /// A crossing card's "always" answers go to the window as its pair
    /// and way.
    #[test]
    fn a_crossing_cards_always_answers_name_its_pair_and_way() {
        let to = "b".repeat(32);
        for (tabs, answer) in [
            (
                1,
                Answer::Crossing {
                    allow: false,
                    op: crate::rules::Crossed::Message,
                    to: to.clone(),
                },
            ),
            (
                2,
                Answer::Crossing {
                    allow: true,
                    op: crate::rules::Crossed::Message,
                    to: to.clone(),
                },
            ),
            (3, Answer::Once(true)),
        ] {
            let mut app = app();
            app.settle = Duration::ZERO;
            app.set_active(id(2));
            app.ask(Card {
                conversation: id(2),
                call: 4,
                title: "Send a message to another conversation".into(),
                details: vec!["hello".into()],
                resume: false,
                always: Some(crate::rules::Offer::Crossing {
                    op: crate::rules::Crossed::Message,
                    to: to.clone(),
                }),
            });
            for _ in 0..tabs {
                key(&mut app, "Tab");
            }
            key(&mut app, "Return");
            assert_eq!(
                app.take_requests(),
                [Request::Decide {
                    conversation: id(2),
                    call: 4,
                    answer
                }],
                "{tabs}"
            );
        }
    }

    /// A card that comes while the human types takes no key at first: what
    /// was meant for the composer neither refuses nor allows it.
    #[test]
    fn a_card_just_shown_takes_no_key() {
        let mut app = app();
        app.settle = Duration::from_secs(3600);
        app.set_active(id(2));
        app.ask(Card {
            conversation: id(2),
            call: 4,
            title: "Run a command".into(),
            details: vec!["make".into()],
            always: None,
            resume: false,
        });
        for chord in ["Tab", "Space", "Return", "Escape"] {
            key(&mut app, chord);
        }
        assert!(app.take_requests().is_empty());
        assert_eq!(app.confirm().unwrap().focus(), "cancel");
        app.settle = Duration::ZERO;
        key(&mut app, "Escape");
        assert_eq!(
            app.take_requests(),
            [Request::Decide {
                conversation: id(2),
                call: 4,
                answer: Answer::Once(false)
            }]
        );
    }

    /// Deletion asks first, Cancel focused, and takes any conversation,
    /// one that was the orchestrator included; the session carries it out
    /// and the row goes.
    #[test]
    fn a_conversation_is_deleted_only_after_the_question() {
        let mut app = app();
        app.remove_row(&id(1));
        assert!(app.active().is_none());
        app.open_delete();
        assert!(app.confirm().is_none());
        assert!(app
            .notice()
            .unwrap()
            .contains("no conversation is open to delete"));
        app.refresh_menu();
        let delete = |app: &App| {
            (0..)
                .map_while(|n| app.menu.model().node(n).copied())
                .find(|n| n.row.label == menu::DELETE)
                .unwrap()
                .row
                .enabled
        };
        assert!(!delete(&app));
        app.set_active(id(2));
        app.refresh_menu();
        assert!(delete(&app));
        // Return alone is Cancel; Escape too.
        for chord in ["Return", "Escape"] {
            app.menu_action(menu::Action::Delete);
            assert_eq!(app.confirm().unwrap().focus(), "cancel");
            key(&mut app, "C-n");
            assert!(app.take_requests().is_empty(), "keys are the question's");
            key(&mut app, chord);
            assert!(app.confirm().is_none(), "{chord}");
            assert!(app.take_requests().is_empty(), "{chord}");
        }
        // Tab to Delete, and Return asks the session.
        app.open_delete();
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Delete(id(2))]);
        // Losing the keyboard cancels it, an armed Delete with it.
        app.open_delete();
        key(&mut app, "Tab");
        app.input(Input::Focus(false), &mut NoClipboard);
        assert!(app.confirm().is_none());
        app.input(Input::Focus(true), &mut NoClipboard);
        key(&mut app, "Return");
        assert!(app
            .take_requests()
            .iter()
            .all(|r| !matches!(r, Request::Delete(_))));
        // Opening another conversation closes the question.
        app.open_delete();
        app.set_active(id(3));
        assert!(app.confirm().is_none());
        app.set_active(id(2));
        app.remove_row(&id(2));
        assert!(app.active().is_none());
        assert!(app.rows().iter().all(|r| r.id != id(2)));
        // An orchestrator from an older state directory is asked about
        // like any other.
        app.add_row(row(4, 200));
        app.set_active(id(4));
        app.open_delete();
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert_eq!(app.take_requests(), [Request::Delete(id(4))]);
    }

    /// Conversation → Default model… opens the picker on the default,
    /// with or without a conversation open, and its choice asks the
    /// session to make it the default, not the open conversation's.
    #[test]
    fn the_default_model_is_chosen_through_its_own_picker() {
        let mut desktop = app();
        desktop.set_offers(
            ["m/ordinary", "m/voice", "m/other"]
                .map(|id| crate::picker::Offer {
                    id: id.into(),
                    price: String::new(),
                    usable: true,
                    reasoning: false,
                    desktop: id != "m/ordinary",
                })
                .to_vec(),
            "medium",
        );
        desktop.set_desktop_model("m/voice".into());
        desktop.menu_action(menu::Action::DesktopModel);
        assert_eq!(desktop.picking(), "desktop");
        assert_eq!(desktop.picker().unwrap().selected(), Some("m/voice"));
        key(&mut desktop, "Return");
        assert_eq!(
            desktop.take_requests(),
            [Request::SetDesktop("m/voice".into())]
        );
        let mut app = app();
        let offer = |id: &str| crate::picker::Offer {
            id: id.into(),
            price: String::new(),
            usable: true,
            desktop: false,
            reasoning: true,
        };
        app.set_offers(vec![offer("m/conv"), offer("m/new")], "medium");
        app.set_active(id(2));
        app.menu_action(menu::Action::DefaultModel);
        assert_eq!(app.picking(), "default");
        let picker = app.picker().unwrap();
        assert_eq!(picker.selected(), Some("m/conv"));
        assert!(text(&app).contains("Default model for new conversations"));
        key(&mut app, "Down");
        key(&mut app, "Return");
        assert!(app.picker().is_none());
        assert_eq!(app.take_requests(), [Request::SetDefault("m/new".into())]);
        // The open conversation's own picker still chooses for it.
        app.open_picker();
        key(&mut app, "Return");
        assert!(matches!(
            app.take_requests().as_slice(),
            [Request::Choose { .. }]
        ));
        // Opening another conversation closes it, nothing chosen.
        app.open_default_picker();
        app.set_active(id(3));
        assert_eq!(app.picking(), "none");
        assert!(app
            .take_requests()
            .iter()
            .all(|r| !matches!(r, Request::SetDefault(_))));
        // Escape leaves nothing of the default's picker behind.
        app.open_default_picker();
        key(&mut app, "Escape");
        assert!(app.take_requests().is_empty());
        app.open_picker();
        key(&mut app, "Return");
        assert!(matches!(
            app.take_requests().as_slice(),
            [Request::Choose { .. }]
        ));
        app.set_default_model("m/new");
        assert_eq!(app.default_model(), "m/new");
    }

    #[test]
    fn with_no_models_known_the_picker_says_so() {
        let mut app = app();
        app.open_picker();
        assert!(app.picker().is_none());
        assert!(app.notice().unwrap().contains("no models are known yet"));
    }
}
