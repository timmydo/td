//! The editor's control requests over td-ui's framing and envelope: queries
//! and revision-checked edits. No listener or I/O.

use crate::{Error, Result};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use td_ui::editor::{Controller, Event};
use td_ui::editor_model::{Command, Selection, TabId};

pub(crate) use td_ui::control::{boolean, decimal, size, Envelope, HexField, Reply};
pub use td_ui::control::{frame, hex, unhex, Decoder, MAX_FRAME};

/// A refusal carrying the editor's error; the toolkit renders the line.
pub type Refusal = td_ui::control::Refusal<Error>;
/// The toolkit's bounded transport, specialised to the editor's requests.
pub type Worker = td_ui::control_worker::Worker<Request>;
pub type Job = td_ui::control_worker::Job<Request>;

pub const PAGE_BYTES: usize = 256 * 1024;
pub const INSERT_BYTES: usize = 256 * 1024;
pub const SEARCH_BYTES: usize = td_ui::editor_search::QUERY_BYTES;
pub const SPELLING_RANGES: usize = 256;
pub const KEY_BYTES: usize = td_ui::editor_keys::KEY_BYTES;
pub const PROMPT_BYTES: usize = 8192;

pub(crate) struct PromptState<'a> {
    pub kind: &'static str,
    pub target: Option<Result<(TabId, u64)>>,
    pub field: &'static str,
    pub text: &'a str,
    pub replacement: &'a str,
    pub refused: Option<bool>,
    pub status: &'a str,
}

impl PromptState<'_> {
    pub(crate) fn empty() -> Self {
        Self {
            kind: "none",
            target: None,
            field: "-",
            text: "",
            replacement: "",
            refused: None,
            status: "",
        }
    }

    pub(crate) fn write_fields(
        &self,
        generation: u64,
        notice: &str,
        out: &mut Reply<'_>,
    ) -> Result<()> {
        // Input tokens start at one; reject invalid serializer inputs too.
        if generation == 0 {
            return Err(Error::InvalidArgument);
        }
        if [self.text, self.replacement, self.status, notice]
            .iter()
            .any(|text| text.len() > PROMPT_BYTES)
        {
            return Err(Error::Limit);
        }
        let (target, target_error) = match self.target {
            None => (None, "-"),
            Some(Ok((tab, revision))) => (Some(Target(tab, revision)), "-"),
            Some(Err(error)) => (None, error.code()),
        };
        let target = Optional(target);
        write!(out,
            "input-generation={generation}\tprompt={}\ttarget={target}\ttarget-error={target_error}\tfield={}\ttext={}\treplacement={}\trefused={}\tstatus={}\tnotice={}",
            self.kind, self.field, HexField(self.text.as_bytes()), HexField(self.replacement.as_bytes()),
            self.refused.map_or("-", |refused| if refused { "1" } else { "0" }),
            HexField(self.status.as_bytes()), HexField(notice.as_bytes())
        )?;
        Ok(())
    }
}

#[derive(Clone, Eq, PartialEq)]
pub enum Operation {
    State,
    PromptState,
    ClipboardState,
    New,
    Open(PathBuf),
    Save {
        tab: TabId,
        revision: u64,
        path: Option<PathBuf>,
    },
    Quit,
    CloseTab {
        tab: TabId,
        revision: u64,
    },
    DialogAnswer {
        dialog: u64,
        tab: TabId,
        revision: u64,
        answer: DialogAnswer,
    },
    PromptAnswer {
        tab: TabId,
        revision: u64,
        generation: u64,
        kind: PromptKind,
        answer: PromptAnswer,
    },
    Key {
        tab: TabId,
        revision: u64,
        generation: u64,
        chord: String,
    },
    Pointer {
        tab: TabId,
        revision: u64,
        generation: u64,
        phase: td_ui::editor::PointerPhase,
        x: u32,
        y: u32,
        extend: bool,
    },
    Wheel {
        tab: TabId,
        revision: u64,
        generation: u64,
        rows: i32,
        columns: i32,
    },
    WaitFrame(u64),
    CheckSpelling {
        tab: TabId,
        revision: u64,
    },
    SpellingResults {
        tab: TabId,
        revision: u64,
        scan: u64,
        offset: usize,
        limit: usize,
    },
    Text {
        tab: TabId,
        revision: u64,
        offset: usize,
        limit: usize,
    },
    Edit {
        tab: TabId,
        revision: u64,
        edit: Edit,
    },
}

impl std::fmt::Debug for Operation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::State => f.write_str("State"),
            Self::PromptState => f.write_str("PromptState"),
            Self::ClipboardState => f.write_str("ClipboardState"),
            Self::New => f.write_str("New"),
            Self::Open(path) => f
                .debug_struct("Open")
                .field("path_bytes", &path.as_os_str().len())
                .finish(),
            Self::Save {
                tab,
                revision,
                path,
            } => f
                .debug_struct("Save")
                .field("tab", tab)
                .field("revision", revision)
                .field(
                    "path_bytes",
                    &path.as_ref().map(|path| path.as_os_str().len()),
                )
                .finish(),
            Self::Quit => f.write_str("Quit"),
            Self::CloseTab { tab, revision } => f
                .debug_struct("CloseTab")
                .field("tab", tab)
                .field("revision", revision)
                .finish(),
            Self::DialogAnswer {
                dialog,
                tab,
                revision,
                answer,
            } => f
                .debug_struct("DialogAnswer")
                .field("dialog", dialog)
                .field("tab", tab)
                .field("revision", revision)
                .field("answer", answer)
                .finish(),
            Self::PromptAnswer {
                tab,
                revision,
                generation,
                kind,
                answer,
            } => f
                .debug_struct("PromptAnswer")
                .field("tab", tab)
                .field("revision", revision)
                .field("generation", generation)
                .field("kind", kind)
                .field("answer", answer)
                .finish(),
            Self::Key {
                tab,
                revision,
                generation,
                chord,
            } => f
                .debug_struct("Key")
                .field("tab", tab)
                .field("revision", revision)
                .field("generation", generation)
                .field("chord_bytes", &chord.len())
                .finish(),
            Self::Pointer {
                tab,
                revision,
                generation,
                phase,
                x,
                y,
                extend,
            } => f
                .debug_struct("Pointer")
                .field("tab", tab)
                .field("revision", revision)
                .field("generation", generation)
                .field("phase", phase)
                .field("x", x)
                .field("y", y)
                .field("extend", extend)
                .finish(),
            Self::Wheel {
                tab,
                revision,
                generation,
                rows,
                columns,
            } => f
                .debug_struct("Wheel")
                .field("tab", tab)
                .field("revision", revision)
                .field("generation", generation)
                .field("rows", rows)
                .field("columns", columns)
                .finish(),
            Self::WaitFrame(generation) => f.debug_tuple("WaitFrame").field(generation).finish(),
            Self::CheckSpelling { tab, revision } => f
                .debug_struct("CheckSpelling")
                .field("tab", tab)
                .field("revision", revision)
                .finish(),
            Self::SpellingResults {
                tab,
                revision,
                scan,
                offset,
                limit,
            } => f
                .debug_struct("SpellingResults")
                .field("tab", tab)
                .field("revision", revision)
                .field("scan", scan)
                .field("offset", offset)
                .field("limit", limit)
                .finish(),
            Self::Text {
                tab,
                revision,
                offset,
                limit,
            } => f
                .debug_struct("Text")
                .field("tab", tab)
                .field("revision", revision)
                .field("offset", offset)
                .field("limit", limit)
                .finish(),
            Self::Edit {
                tab,
                revision,
                edit,
            } => f
                .debug_struct("Edit")
                .field("tab", tab)
                .field("revision", revision)
                .field("edit", edit)
                .finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptKind {
    FindForward,
    FindBackward,
    Replace,
    GoToLine,
    FillColumn,
    Command,
}

#[derive(Clone, Eq, PartialEq)]
pub enum PromptAnswer {
    Cancel,
    Submit,
    Complete,
    NextField,
    ReplaceOne,
    ReplaceAll,
    Entry(String),
}

impl std::fmt::Debug for PromptAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Entry(text) => f.debug_struct("Entry").field("bytes", &text.len()).finish(),
            Self::Cancel => f.write_str("Cancel"),
            Self::Submit => f.write_str("Submit"),
            Self::Complete => f.write_str("Complete"),
            Self::NextField => f.write_str("NextField"),
            Self::ReplaceOne => f.write_str("ReplaceOne"),
            Self::ReplaceAll => f.write_str("ReplaceAll"),
        }
    }
}

impl PromptAnswer {
    pub(crate) fn validate_and_chord(&self, kind: PromptKind) -> Result<Option<&'static str>> {
        match self {
            Self::Cancel => Ok(Some("Escape")),
            Self::Submit => Ok(Some("Return")),
            Self::Complete if kind == PromptKind::Command => Ok(Some("Tab")),
            Self::NextField if kind == PromptKind::Replace => Ok(Some("Tab")),
            Self::ReplaceOne if kind == PromptKind::Replace => Ok(Some("M-r")),
            Self::ReplaceAll if kind == PromptKind::Replace => Ok(Some("M-a")),
            Self::Entry(text) => {
                let limit = match kind {
                    PromptKind::GoToLine | PromptKind::FillColumn => crate::number::DIGITS,
                    PromptKind::Command => crate::command::BYTES,
                    _ => SEARCH_BYTES,
                };
                if text.len() > limit {
                    return Err(Error::Limit);
                }
                let valid = match kind {
                    PromptKind::GoToLine | PromptKind::FillColumn => {
                        text.bytes().all(|b| b.is_ascii_digit())
                    }
                    PromptKind::Command => {
                        text.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
                    }
                    _ => !text.chars().any(char::is_control),
                };
                if !valid {
                    return Err(Error::InvalidArgument);
                }
                Ok(None)
            }
            _ => Err(Error::Unavailable),
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub enum DialogAnswer {
    Cancel,
    Discard,
    Save,
    Path(PathBuf),
    Reload,
    DiscardReload,
    SaveAs(PathBuf),
}

impl std::fmt::Debug for DialogAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancel => f.write_str("Cancel"),
            Self::Discard => f.write_str("Discard"),
            Self::Save => f.write_str("Save"),
            Self::Path(path) => f
                .debug_struct("Path")
                .field("path_bytes", &path.as_os_str().len())
                .finish(),
            Self::Reload => f.write_str("Reload"),
            Self::DiscardReload => f.write_str("DiscardReload"),
            Self::SaveAs(path) => f
                .debug_struct("SaveAs")
                .field("path_bytes", &path.as_os_str().len())
                .finish(),
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub enum Edit {
    SelectTab,
    SelectRange(Selection),
    Insert {
        expected: Selection,
        text: String,
    },
    Delete {
        expected: Selection,
    },
    Undo,
    Redo,
    FillParagraph {
        expected: Selection,
    },
    AutoFill(bool),
    FillColumn(usize),
    GoToLine(usize),
    Profile(td_ui::editor_keys::Profile),
    LineNumbers(bool),
    Find {
        expected: Selection,
        needle: String,
        backward: bool,
        wrap: bool,
    },
    ReplaceAll {
        needle: String,
        replacement: String,
    },
}

impl std::fmt::Debug for Edit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Debugging transport jobs must not disclose document text.
        match self {
            Self::Insert { expected, text } => f
                .debug_struct("Insert")
                .field("expected", expected)
                .field("bytes", &text.len())
                .finish(),
            Self::SelectTab => f.write_str("SelectTab"),
            Self::SelectRange(selection) => f.debug_tuple("SelectRange").field(selection).finish(),
            Self::Delete { expected } => f.debug_tuple("Delete").field(expected).finish(),
            Self::Undo => f.write_str("Undo"),
            Self::Redo => f.write_str("Redo"),
            Self::FillParagraph { expected } => {
                f.debug_tuple("FillParagraph").field(expected).finish()
            }
            Self::AutoFill(value) => f.debug_tuple("AutoFill").field(value).finish(),
            Self::FillColumn(value) => f.debug_tuple("FillColumn").field(value).finish(),
            Self::GoToLine(value) => f.debug_tuple("GoToLine").field(value).finish(),
            Self::Profile(value) => f.debug_tuple("Profile").field(value).finish(),
            Self::LineNumbers(value) => f.debug_tuple("LineNumbers").field(value).finish(),
            Self::Find {
                expected,
                needle,
                backward,
                wrap,
            } => f
                .debug_struct("Find")
                .field("expected", expected)
                .field("needle_bytes", &needle.len())
                .field("backward", backward)
                .field("wrap", wrap)
                .finish(),
            Self::ReplaceAll {
                needle,
                replacement,
            } => f
                .debug_struct("ReplaceAll")
                .field("needle_bytes", &needle.len())
                .field("replacement_bytes", &replacement.len())
                .finish(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub id: u64,
    pub operation: Operation,
}

/// The worker parses the editor's requests on its thread through the
/// inherent parser below; inherent items shadow the trait's name, and
/// the lint turns a rename that would make this call itself into an
/// error.
impl td_ui::control::Parse for Request {
    type Error = Error;

    #[deny(unconditional_recursion)]
    fn parse(payload: &[u8]) -> std::result::Result<Self, Refusal> {
        Request::parse(payload)
    }
}

pub(crate) enum ControlAnswer {
    Done,
    Closed,
    Number(u64),
    Prefix,
    Request {
        name: &'static str,
        tab: TabId,
        revision: u64,
    },
    Dialog(u64),
    Job(u64),
}

// A full refusal also covers replay's request name and three numbers.
const COMMAND_BYTES: usize = td_ui::control::MAX_REFUSAL;
const _: () = assert!(COMMAND_BYTES >= td_ui::control::MAX_PENDING);
const _: () = assert!(COMMAND_BYTES >= b"1\t\tok\tdialog\t".len() + 2 * 20);

const _: () = assert!(
    COMMAND_BYTES >= b"1\t\tok\trequest\t\t\t".len() + 3 * 20 + td_ui::editor::REQUEST_NAME_BYTES
);

pub(crate) fn command_into(
    id: u64,
    out: &mut Reply<'_>,
    perform: impl FnOnce() -> Result<ControlAnswer>,
) -> Result<()> {
    out.reserved(COMMAND_BYTES, |out| {
        match perform()? {
            ControlAnswer::Job(job) => write!(out, "{}", td_ui::control::Pending { id, job })?,
            ControlAnswer::Number(value) => out.success(id, |out| write!(out, "{value}"))?,
            ControlAnswer::Prefix => out.success(id, |out| write!(out, "prefix"))?,
            ControlAnswer::Request {
                name,
                tab,
                revision,
            } => out.success(id, |out| write!(out, "request\t{name}\t{tab}\t{revision}"))?,
            ControlAnswer::Closed => out.success(id, |out| write!(out, "closed"))?,
            ControlAnswer::Done => out.success(id, |_| Ok::<(), Error>(()))?,
            ControlAnswer::Dialog(dialog) => {
                out.success(id, |out| write!(out, "dialog\t{dialog}"))?
            }
        }
        Ok(())
    })
}

/// Find's admitted no-match is a code without an `Error` variant: it is
/// never a parse or admission refusal, only a search outcome.
struct NoMatch;

impl td_ui::control::ErrorCode for NoMatch {
    fn code(&self) -> &'static str {
        "no-match"
    }
}

impl Request {
    /// Parse only the implemented operations. Recoverable IDs echo on errors;
    /// errors before a recoverable ID use zero, matching replay.
    pub fn parse(input: &[u8]) -> std::result::Result<Self, Refusal> {
        Self::from_envelope(envelope(input)?)
    }

    pub(crate) fn from_envelope(line: Envelope<'_>) -> std::result::Result<Self, Refusal> {
        let Envelope { id, name, mut args } = line;
        let result = (|| {
            let operation = match name {
                "state" => Operation::State,
                "prompt-state" => Operation::PromptState,
                "clipboard-state" => Operation::ClipboardState,
                "new" => Operation::New,
                "open" => Operation::Open(os_path(args.next().ok_or(Error::Protocol)?)?),
                "save" | "save-as" => Operation::Save {
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                    path: if name == "save-as" {
                        Some(os_path(args.next().ok_or(Error::Protocol)?)?)
                    } else {
                        None
                    },
                },
                "quit" => Operation::Quit,
                "close-tab" => Operation::CloseTab {
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                },
                "dialog-answer" => Operation::DialogAnswer {
                    dialog: decimal(args.next().ok_or(Error::Protocol)?)?,
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                    answer: match args.next().ok_or(Error::Protocol)? {
                        "cancel" => DialogAnswer::Cancel,
                        "discard" => DialogAnswer::Discard,
                        "save" => DialogAnswer::Save,
                        "reload" => DialogAnswer::Reload,
                        "discard-reload" => DialogAnswer::DiscardReload,
                        "save-as" => {
                            DialogAnswer::SaveAs(os_path(args.next().ok_or(Error::Protocol)?)?)
                        }
                        "path" => DialogAnswer::Path(os_path(args.next().ok_or(Error::Protocol)?)?),
                        _ => return Err(Error::InvalidArgument),
                    },
                },
                "prompt-answer" => Operation::PromptAnswer {
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                    generation: decimal(args.next().ok_or(Error::Protocol)?)?,
                    kind: match args.next().ok_or(Error::Protocol)? {
                        "find-forward" => PromptKind::FindForward,
                        "find-backward" => PromptKind::FindBackward,
                        "replace" => PromptKind::Replace,
                        "go-to-line" => PromptKind::GoToLine,
                        "fill-column" => PromptKind::FillColumn,
                        "command" => PromptKind::Command,
                        _ => return Err(Error::InvalidArgument),
                    },
                    answer: match args.next().ok_or(Error::Protocol)? {
                        "cancel" => PromptAnswer::Cancel,
                        "submit" => PromptAnswer::Submit,
                        "complete" => PromptAnswer::Complete,
                        "next-field" => PromptAnswer::NextField,
                        "replace-one" => PromptAnswer::ReplaceOne,
                        "replace-all" => PromptAnswer::ReplaceAll,
                        "entry" => PromptAnswer::Entry(bounded_text(
                            args.next().ok_or(Error::Protocol)?,
                            SEARCH_BYTES,
                        )?),
                        _ => return Err(Error::InvalidArgument),
                    },
                },
                "key" => {
                    let tab = decimal(args.next().ok_or(Error::Protocol)?)?;
                    let revision = decimal(args.next().ok_or(Error::Protocol)?)?;
                    let generation = decimal(args.next().ok_or(Error::Protocol)?)?;
                    let chord = bounded_text(args.next().ok_or(Error::Protocol)?, KEY_BYTES)?;
                    validate_chord(&chord)?;
                    Operation::Key {
                        tab,
                        revision,
                        generation,
                        chord,
                    }
                }
                "wheel" => Operation::Wheel {
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                    generation: decimal(args.next().ok_or(Error::Protocol)?)?,
                    rows: signed_wheel(args.next().ok_or(Error::Protocol)?)?,
                    columns: signed_wheel(args.next().ok_or(Error::Protocol)?)?,
                },
                "pointer" => Operation::Pointer {
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                    generation: decimal(args.next().ok_or(Error::Protocol)?)?,
                    phase: match args.next().ok_or(Error::Protocol)? {
                        "press" => td_ui::editor::PointerPhase::Press,
                        "move" => td_ui::editor::PointerPhase::Move,
                        "release" => td_ui::editor::PointerPhase::Release,
                        _ => return Err(Error::InvalidArgument),
                    },
                    x: pointer_pixel(args.next().ok_or(Error::Protocol)?)?,
                    y: pointer_pixel(args.next().ok_or(Error::Protocol)?)?,
                    extend: boolean(args.next().ok_or(Error::Protocol)?)?,
                },
                "wait-frame" => Operation::WaitFrame(decimal(args.next().ok_or(Error::Protocol)?)?),
                "check-spelling" => Operation::CheckSpelling {
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                },
                "spelling-results" => Operation::SpellingResults {
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                    scan: decimal(args.next().ok_or(Error::Protocol)?)?,
                    offset: size(args.next().ok_or(Error::Protocol)?)?,
                    limit: size(args.next().ok_or(Error::Protocol)?)?,
                },
                "text" => Operation::Text {
                    tab: decimal(args.next().ok_or(Error::Protocol)?)?,
                    revision: decimal(args.next().ok_or(Error::Protocol)?)?,
                    offset: size(args.next().ok_or(Error::Protocol)?)?,
                    limit: size(args.next().ok_or(Error::Protocol)?)?,
                },
                "select-tab" | "select-range" | "insert" | "delete" | "undo" | "redo"
                | "fill-paragraph" | "set-auto-fill" | "set-fill-column" | "go-to-line"
                | "set-key-profile" | "set-line-numbers" | "find" | "replace" => {
                    let tab = decimal(args.next().ok_or(Error::Protocol)?)?;
                    let revision = decimal(args.next().ok_or(Error::Protocol)?)?;
                    let mut selection = || -> Result<Selection> {
                        Ok(Selection {
                            anchor: size(args.next().ok_or(Error::Protocol)?)?,
                            caret: size(args.next().ok_or(Error::Protocol)?)?,
                        })
                    };
                    let edit = match name {
                        "select-tab" => Edit::SelectTab,
                        "select-range" => Edit::SelectRange(selection()?),
                        "insert" => {
                            let expected = selection()?;
                            let text =
                                bounded_text(args.next().ok_or(Error::Protocol)?, INSERT_BYTES)?;
                            Edit::Insert { expected, text }
                        }
                        "delete" => Edit::Delete {
                            expected: selection()?,
                        },
                        "undo" => Edit::Undo,
                        "redo" => Edit::Redo,
                        "fill-paragraph" => Edit::FillParagraph {
                            expected: selection()?,
                        },
                        "set-auto-fill" => {
                            Edit::AutoFill(boolean(args.next().ok_or(Error::Protocol)?)?)
                        }
                        "set-fill-column" => {
                            Edit::FillColumn(size(args.next().ok_or(Error::Protocol)?)?)
                        }
                        "go-to-line" => Edit::GoToLine(size(args.next().ok_or(Error::Protocol)?)?),
                        "set-line-numbers" => {
                            Edit::LineNumbers(boolean(args.next().ok_or(Error::Protocol)?)?)
                        }
                        "set-key-profile" => {
                            Edit::Profile(match args.next().ok_or(Error::Protocol)? {
                                "windows" => td_ui::editor_keys::Profile::Windows,
                                "emacs" => td_ui::editor_keys::Profile::Emacs,
                                _ => return Err(Error::InvalidArgument),
                            })
                        }
                        "find" => {
                            let expected = selection()?;
                            let needle =
                                bounded_text(args.next().ok_or(Error::Protocol)?, SEARCH_BYTES)?;
                            let backward = boolean(args.next().ok_or(Error::Protocol)?)?;
                            let wrap = boolean(args.next().ok_or(Error::Protocol)?)?;
                            Edit::Find {
                                expected,
                                needle,
                                backward,
                                wrap,
                            }
                        }
                        "replace" => Edit::ReplaceAll {
                            needle: bounded_text(
                                args.next().ok_or(Error::Protocol)?,
                                SEARCH_BYTES,
                            )?,
                            replacement: bounded_text(
                                args.next().ok_or(Error::Protocol)?,
                                INSERT_BYTES,
                            )?,
                        },
                        _ => return Err(Error::Protocol),
                    };
                    Operation::Edit {
                        tab,
                        revision,
                        edit,
                    }
                }
                _ => return Err(Error::Protocol),
            };
            if args.next().is_some() {
                return Err(Error::Protocol);
            }
            Ok(operation)
        })();
        result
            .map(|operation| Self { id, operation })
            .map_err(|error| Refusal { id, error })
    }

    /// Controller snapshot only. Native state adds its own flags and frames.
    pub fn response(&self, ui: &Controller) -> String {
        let mut out = String::new();
        match self.response_into(ui, &mut Reply::new(&mut out)) {
            Ok(()) => out,
            Err(error) => Refusal { id: self.id, error }.response_in(out),
        }
    }

    /// Append the complete success line, preserving prior output on error.
    pub fn response_into(&self, ui: &Controller, out: &mut Reply<'_>) -> Result<()> {
        out.success(self.id, |out| match &self.operation {
            Operation::State => write_state(ui, out),
            Operation::Text {
                tab,
                revision,
                offset,
                limit,
            } => write_page(ui, *tab, *revision, *offset, *limit, out),
            Operation::PromptState
            | Operation::ClipboardState
            | Operation::Edit { .. }
            | Operation::New
            | Operation::Open(_)
            | Operation::Save { .. }
            | Operation::Quit
            | Operation::CloseTab { .. }
            | Operation::DialogAnswer { .. }
            | Operation::PromptAnswer { .. }
            | Operation::Key { .. }
            | Operation::Pointer { .. }
            | Operation::Wheel { .. }
            | Operation::CheckSpelling { .. }
            | Operation::SpellingResults { .. }
            | Operation::WaitFrame(_) => Err(Error::Unavailable),
        })
    }

    pub fn is_edit(&self) -> bool {
        matches!(self.operation, Operation::Edit { .. })
    }

    /// Only after native admission: do not classify modal refusal as no match.
    fn mutation_refusal(&self, error: Error, storage: String) -> String {
        if error == Error::Unavailable
            && matches!(
                self.operation,
                Operation::Edit {
                    edit: Edit::Find { .. },
                    ..
                }
            )
        {
            td_ui::control::Refusal {
                id: self.id,
                error: NoMatch,
            }
            .response_in(storage)
        } else {
            Refusal { id: self.id, error }.response_in(storage)
        }
    }

    pub(crate) fn is_mutating(&self) -> bool {
        self.is_edit()
            || matches!(
                self.operation,
                Operation::New
                    | Operation::Open(_)
                    | Operation::Save { .. }
                    | Operation::Quit
                    | Operation::CheckSpelling { .. }
                    | Operation::CloseTab { .. }
                    | Operation::DialogAnswer { .. }
                    | Operation::PromptAnswer { .. }
                    | Operation::Key { .. }
                    | Operation::Pointer { .. }
                    | Operation::Wheel { .. }
            )
    }

    /// Return the complete accepted or refused line after native admission.
    pub(crate) fn mutation(
        &self,
        mut storage: String,
        perform: impl FnOnce() -> Result<ControlAnswer>,
    ) -> std::result::Result<String, String> {
        storage.clear();
        match command_into(self.id, &mut Reply::new(&mut storage), perform) {
            Ok(()) => Ok(storage),
            Err(error) => Err(self.mutation_refusal(error, storage)),
        }
    }

    /// Consume one caller buffer. Only complete replies leave this method.
    pub(crate) fn answer(
        &self,
        mut storage: String,
        body: impl FnOnce(&mut Reply<'_>) -> Result<()>,
    ) -> String {
        storage.clear();
        match Reply::new(&mut storage).success(self.id, body) {
            Ok(()) => storage,
            Err(error) => Refusal { id: self.id, error }.response_in(storage),
        }
    }

    pub(crate) fn spelling_response(
        &self,
        ui: &Controller,
        spelling: &crate::spelling::WindowState,
    ) -> String {
        self.answer(String::new(), |out| {
            let Operation::SpellingResults {
                tab,
                revision,
                scan,
                offset,
                limit,
            } = self.operation
            else {
                return Err(Error::InvalidArgument);
            };
            let snapshot = spelling.snapshot(ui.editor(), tab, revision)?;
            if !(1..=SPELLING_RANGES).contains(&limit) || (scan == 0 && offset != 0) {
                return Err(Error::InvalidArgument);
            }
            if scan != 0 && scan != snapshot.scan {
                return Err(Error::StaleRevision);
            }
            let remaining = snapshot.marks.get(offset..).ok_or(Error::InvalidPosition)?;
            let page = remaining
                .get(..remaining.len().min(limit))
                .ok_or(Error::InvalidPosition)?;
            write!(
                out,
                "{tab}\t{revision}\t{}\t{}\t{}\t{}",
                snapshot.scan,
                snapshot.status.code(),
                offset + page.len(),
                snapshot.marks.len()
            )?;
            if let Some(counts) = snapshot.counts {
                write!(
                    out,
                    "\t{}\t{}\t{}\t{}",
                    counts.checked,
                    counts.unknown,
                    counts.skipped,
                    u8::from(counts.truncated)
                )?;
            } else {
                write!(out, "\t-\t-\t-\t-")?;
            }
            if page.is_empty() {
                write!(out, "\t-")?;
            } else {
                // A tab, two decimal u64 offsets and their comma.
                out.reserve_bytes(page.len().checked_mul(42).ok_or(Error::Limit)?)?;
                for range in page {
                    write!(out, "\t{},{}", range.start, range.end)?;
                }
            }
            Ok(())
        })
    }

    /// Native modal/liveness admission belongs to the adapter. No file or
    /// clipboard authority is available here. Refusals preserve all UI state.
    pub fn execute(&self, ui: &mut Controller) -> Result<()> {
        let Operation::Edit {
            tab,
            revision,
            edit,
        } = &self.operation
        else {
            return Err(Error::InvalidArgument);
        };
        let doc = ui.editor().document(*tab)?;
        if doc.revision() != *revision {
            return Err(Error::StaleRevision);
        }
        if matches!(edit, Edit::SelectTab) {
            ui.dispatch(Event::SelectTab(*tab))?;
            return Ok(());
        }
        if ui.editor().active() != Some(*tab) {
            return Err(Error::InvalidArgument);
        }
        if let Edit::Profile(profile) = edit {
            ui.dispatch(Event::Profile(*profile))?;
            return Ok(());
        }
        if let Edit::LineNumbers(enabled) = edit {
            ui.dispatch(Event::LineNumbers(*enabled))?;
            return Ok(());
        }
        if let Edit::Insert { expected, .. }
        | Edit::Delete { expected }
        | Edit::FillParagraph { expected }
        | Edit::Find { expected, .. } = edit
        {
            if doc.selection() != *expected {
                return Err(Error::InvalidArgument);
            }
        }
        let command = match edit {
            // Exhaustiveness for variants already dispatched above; never panic.
            Edit::SelectTab | Edit::Profile(_) | Edit::LineNumbers(_) => {
                return Err(Error::InvalidArgument)
            }
            Edit::SelectRange(selection) => Command::Select(*selection),
            Edit::Insert { text, .. } => {
                // Public requests can also be constructed without the parser.
                if text.len() > INSERT_BYTES {
                    return Err(Error::Limit);
                }
                Command::Insert(text.clone())
            }
            Edit::Delete { .. } => Command::Delete,
            Edit::Undo => Command::Undo,
            Edit::Redo => Command::Redo,
            Edit::FillParagraph { .. } => Command::FillParagraph,
            Edit::AutoFill(enabled) => Command::AutoFill(*enabled),
            Edit::FillColumn(column) => Command::FillColumn(*column),
            Edit::GoToLine(line) => Command::GoToLine(*line),
            Edit::Find {
                needle,
                backward,
                wrap,
                ..
            } => {
                if needle.len() > SEARCH_BYTES {
                    return Err(Error::Limit);
                }
                Command::Find {
                    needle: needle.clone(),
                    backward: *backward,
                    wrap: *wrap,
                }
            }
            Edit::ReplaceAll {
                needle,
                replacement,
            } => {
                if needle.len() > SEARCH_BYTES || replacement.len() > INSERT_BYTES {
                    return Err(Error::Limit);
                }
                Command::ReplaceAll {
                    needle: needle.clone(),
                    replacement: replacement.clone(),
                }
            }
        };
        ui.dispatch(Event::Edit {
            tab: *tab,
            revision: *revision,
            command,
        })?;
        Ok(())
    }
}

fn signed_wheel(value: &str) -> Result<i32> {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let magnitude = i32::try_from(decimal(digits)?).map_err(|_| Error::InvalidArgument)?;
    let delta = if digits.len() != value.len() {
        -magnitude
    } else {
        magnitude
    };
    // Reuse the admission bound; the wire operation retains an i32 delta.
    wheel_delta(delta)?;
    Ok(delta)
}

pub(crate) fn wheel_delta(value: i32) -> Result<isize> {
    if !(-16_777_216..=16_777_216).contains(&value) {
        return Err(Error::InvalidArgument);
    }
    isize::try_from(value).map_err(|_| Error::InvalidArgument)
}

fn pointer_pixel(value: &str) -> Result<u32> {
    let pixel = u32::try_from(decimal(value)?).map_err(|_| Error::InvalidArgument)?;
    pointer_fixed(pixel)?;
    Ok(pixel)
}

pub(crate) fn pointer_fixed(pixel: u32) -> Result<i32> {
    i32::try_from(pixel)
        .ok()
        .and_then(|pixel| pixel.checked_mul(256))
        .ok_or(Error::InvalidArgument)
}

pub(crate) fn validate_chord(chord: &str) -> Result<()> {
    if chord.len() > KEY_BYTES {
        return Err(Error::Limit);
    }
    if chord.is_empty() || chord.chars().any(char::is_control) {
        return Err(Error::InvalidArgument);
    }
    Ok(())
}

fn bounded_text(encoded: &str, limit: usize) -> Result<String> {
    if encoded.len() > limit.checked_mul(2).ok_or(Error::Limit)? {
        return Err(Error::Limit);
    }
    String::from_utf8(unhex(encoded)?).map_err(|_| Error::InvalidText)
}

fn os_path(encoded: &str) -> Result<PathBuf> {
    if encoded.len() > 8192 {
        return Err(Error::Limit);
    }
    let path = unhex(encoded)?;
    if path.is_empty() || path.contains(&0) {
        return Err(Error::InvalidArgument);
    }
    Ok(std::ffi::OsString::from_vec(path).into())
}

/// The shared envelope, its refusal lifted into the editor's error.
pub(crate) fn envelope(input: &[u8]) -> std::result::Result<Envelope<'_>, Refusal> {
    td_ui::control::envelope(input)
}

pub(crate) struct Target(pub TabId, pub u64);

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{}", self.0, self.1)
    }
}

/// A directory entry is a nonempty single component.
pub(crate) struct EntryPath<'a>(pub &'a [u8], pub &'a [u8]);

impl std::fmt::Display for EntryPath<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.0.is_empty() {
            write!(f, "{}", HexField(self.0))?;
            if !self.0.ends_with(b"/") {
                f.write_str("2f")?;
            }
        }
        write!(f, "{}", HexField(self.1))
    }
}

/// An absent wire value is a single dash.
pub(crate) struct Optional<T>(pub Option<T>);

impl<T: std::fmt::Display> std::fmt::Display for Optional<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("-"),
        }
    }
}

pub(crate) fn write_state(ui: &Controller, out: &mut Reply<'_>) -> Result<()> {
    write!(
        out,
        "active={}\tkeys={}\tprefix={}",
        ui.editor().active().unwrap_or(0),
        match ui.keys().profile() {
            td_ui::editor_keys::Profile::Windows => "windows",
            td_ui::editor_keys::Profile::Emacs => "emacs",
        },
        u8::from(ui.keys().pending())
    )?;
    if ui.geometry().prompt_rows() != 0 {
        write!(
            out,
            "\tminibuffer={},{}",
            ui.geometry().prompt_rows(),
            ui.geometry().prompt().height
        )?;
    }
    for (id, doc) in ui.editor().tabs() {
        let sel = doc.selection();
        if doc.directory() {
            write!(out, "\ttab-kind={id},directory")?;
        }
        write!(
            out,
            "\ttab={id},{},{},{},{},{},{},{},{},{}",
            doc.revision(),
            u8::from(doc.dirty()),
            doc.text().len(),
            sel.anchor,
            sel.caret,
            u8::from(doc.auto_fill()),
            doc.fill_column(),
            u8::from(doc.format().bom),
            match doc.format().ending {
                td_ui::editor_text::LineEnding::Lf => "lf",
                td_ui::editor_text::LineEnding::CrLf => "crlf",
            }
        )?;
    }
    let (width, height) = ui.geometry().dimensions();
    write!(
        out,
        "\tgeneration={}\twindow={width},{height},{}\tfocus={}\tline-numbers={}",
        ui.generation(),
        ui.geometry().scale().value(),
        u8::from(ui.focused()),
        u8::from(ui.line_numbers())
    )?;
    for (id, _) in ui.editor().tabs() {
        let view = ui.tab_view(id)?;
        let origin = view.viewport.origin();
        let (columns, rows) = view.viewport.dimensions();
        write!(
            out,
            "\tview={id},{},{},{columns},{rows},{},{},{}",
            origin.row,
            origin.column,
            u8::from(view.soft_wrap),
            match view.affinity {
                td_ui::editor_layout::Affinity::Upstream => "upstream",
                td_ui::editor_layout::Affinity::Downstream => "downstream",
            },
            Optional(view.desired_column)
        )?;
    }
    Ok(())
}

fn write_page(
    ui: &Controller,
    tab: TabId,
    revision: u64,
    offset: usize,
    limit: usize,
    out: &mut Reply<'_>,
) -> Result<()> {
    let doc = ui.editor().document(tab)?;
    if doc.revision() != revision {
        return Err(Error::StaleRevision);
    }
    if !(4..=PAGE_BYTES).contains(&limit) {
        return Err(Error::InvalidArgument);
    }
    doc.text().get(offset..).ok_or(Error::InvalidPosition)?;
    let mut end = offset.saturating_add(limit).min(doc.text().len());
    while !doc.text().is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let text = doc.text().get(offset..end).ok_or(Error::InvalidPosition)?;
    write!(out, "{end}\t")?;
    out.reserve_bytes(text.len().checked_mul(2).ok_or(Error::Limit)?.max(1))?;
    write!(out, "{}", HexField(text.as_bytes()))?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn state(ui: &Controller) -> Result<String> {
    let mut out = String::new();
    write_state(ui, &mut Reply::new(&mut out))?;
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_ui::editor::Event;
    use td_ui::editor_model::{Command, Selection};

    impl PromptState<'_> {
        fn fields(&self, generation: u64, notice: &str) -> Result<String> {
            let mut line = String::new();
            self.write_fields(generation, notice, &mut Reply::new(&mut line))?;
            Ok(line)
        }
    }

    fn page(
        ui: &Controller,
        tab: TabId,
        revision: u64,
        offset: usize,
        limit: usize,
    ) -> Result<String> {
        let mut out = String::new();
        write_page(ui, tab, revision, offset, limit, &mut Reply::new(&mut out))?;
        Ok(out)
    }

    #[test]
    fn line_number_mode_is_default_on_revision_checked_and_nonediting() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(b"one\ntwo")).unwrap();
        assert!(state(&ui).unwrap().contains("\tline-numbers=1\t"));
        let before = format!("{:?}", ui.editor());
        let command = Request::parse(b"1\t1\tset-line-numbers\t1\t0\t0").unwrap();
        assert!(command.is_edit() && command.is_mutating());
        command.execute(&mut ui).unwrap();
        assert!(!ui.line_numbers());
        assert_eq!(format!("{:?}", ui.editor()), before);
        let generation = ui.generation();
        command.execute(&mut ui).unwrap();
        assert_eq!(ui.generation(), generation);
        assert_eq!(
            Request::parse(b"1\t2\tset-line-numbers\t1\t1\t1")
                .unwrap()
                .execute(&mut ui),
            Err(Error::StaleRevision)
        );
        for request in [
            b"1\t2\tset-line-numbers\t1\t0\t2".as_slice(),
            b"1\t2\tset-line-numbers\t1\t0",
            b"1\t2\tset-line-numbers\t1\t0\t1\tx",
        ] {
            assert!(Request::parse(request).is_err());
        }
        ui.dispatch(Event::New).unwrap();
        assert_eq!(command.execute(&mut ui), Err(Error::InvalidArgument));
        let mut replay = crate::replay::Session::default();
        assert_eq!(replay.request(b"1\t1\tnew"), "1\t1\tok\t1");
        assert_eq!(
            replay.request(b"1\t2\tset-line-numbers\t1\t0\t0"),
            "1\t2\tok\t"
        );
        assert!(!replay.ui.line_numbers());
        assert!(replay
            .request(b"1\t3\tset-line-numbers\t1\t1\t1")
            .contains("\terror\tstale-revision\t"));
    }

    #[test]
    fn clipboard_state_is_a_read_only_native_query_with_exact_arity() {
        let request = Request::parse(b"1\t33\tclipboard-state").unwrap();
        assert_eq!(request.operation, Operation::ClipboardState);
        assert!(!request.is_mutating() && !request.is_edit());
        assert_eq!(format!("{:?}", request.operation), "ClipboardState");
        let mut ui = Controller::default();
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        assert_eq!(
            Request::parse(b"1\t33\tclipboard-state\textra").unwrap_err(),
            Refusal {
                id: 33,
                error: Error::Protocol,
            }
        );
    }

    #[test]
    fn prompt_state_is_a_read_only_native_query_with_exact_arity() {
        let request = Request::parse(b"1\t33\tprompt-state").unwrap();
        assert_eq!(request.operation, Operation::PromptState);
        assert!(!request.is_mutating() && !request.is_edit());
        assert_eq!(format!("{:?}", request.operation), "PromptState");
        let mut ui = Controller::default();
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        assert_eq!(
            Request::parse(b"1\t33\tprompt-state\textra").unwrap_err(),
            Refusal {
                id: 33,
                error: Error::Protocol
            }
        );
        assert_eq!(PromptState::empty().fields(1, "").unwrap(),
            "input-generation=1\tprompt=none\ttarget=-\ttarget-error=-\tfield=-\ttext=-\treplacement=-\trefused=-\tstatus=-\tnotice=-");
    }

    #[test]
    fn prompt_answer_grammar_is_typed_native_only_and_redacts_entries() {
        let request =
            Request::parse(b"1\t7\tprompt-answer\t2\t3\t4\treplace\tentry\tcebb").unwrap();
        assert_eq!(
            request.operation,
            Operation::PromptAnswer {
                tab: 2,
                revision: 3,
                generation: 4,
                kind: PromptKind::Replace,
                answer: PromptAnswer::Entry("λ".into()),
            }
        );
        assert!(request.is_mutating() && !request.is_edit());
        assert!(!format!("{request:?}").contains('λ'));
        let mut ui = Controller::default();
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        for kind in [
            "find-forward",
            "find-backward",
            "replace",
            "go-to-line",
            "fill-column",
            "command",
        ] {
            for action in [
                "cancel",
                "submit",
                "complete",
                "next-field",
                "replace-one",
                "replace-all",
                "entry\t-",
            ] {
                assert!(Request::parse(
                    format!("1\t7\tprompt-answer\t2\t3\t4\t{kind}\t{action}").as_bytes()
                )
                .is_ok());
            }
        }
        for (tail, expected) in [
            ("replace", Error::Protocol),
            ("replace\tentry", Error::Protocol),
            ("replace\tentry\tff", Error::InvalidText),
            ("replace\tcancel\t-", Error::Protocol),
            ("path-open\tcancel", Error::InvalidArgument),
            ("replace\tdiscard", Error::InvalidArgument),
        ] {
            assert_eq!(
                Request::parse(format!("1\t7\tprompt-answer\t2\t3\t4\t{tail}").as_bytes())
                    .unwrap_err(),
                Refusal {
                    id: 7,
                    error: expected
                }
            );
        }
    }

    #[test]
    fn prompt_answer_validates_complete_entries_and_action_kind_before_mutation() {
        for kind in [
            PromptKind::FindForward,
            PromptKind::FindBackward,
            PromptKind::Replace,
            PromptKind::GoToLine,
            PromptKind::FillColumn,
            PromptKind::Command,
        ] {
            assert_eq!(
                PromptAnswer::Cancel.validate_and_chord(kind),
                Ok(Some("Escape"))
            );
            assert_eq!(
                PromptAnswer::Submit.validate_and_chord(kind),
                Ok(Some("Return"))
            );
            assert_eq!(
                PromptAnswer::Entry(String::new()).validate_and_chord(kind),
                Ok(None)
            );
            for (action, allowed) in [
                (PromptAnswer::Complete, PromptKind::Command),
                (PromptAnswer::NextField, PromptKind::Replace),
                (PromptAnswer::ReplaceOne, PromptKind::Replace),
                (PromptAnswer::ReplaceAll, PromptKind::Replace),
            ] {
                assert_eq!(action.validate_and_chord(kind).is_ok(), kind == allowed);
            }
            let (letter, limit) = match kind {
                PromptKind::GoToLine | PromptKind::FillColumn => ("9", crate::number::DIGITS),
                PromptKind::Command => ("a", crate::command::BYTES),
                _ => ("a", SEARCH_BYTES),
            };
            assert_eq!(
                PromptAnswer::Entry(letter.repeat(limit)).validate_and_chord(kind),
                Ok(None)
            );
            assert_eq!(
                PromptAnswer::Entry(letter.repeat(limit + 1)).validate_and_chord(kind),
                Err(Error::Limit)
            );
            for invalid in ["a\nb", "\t", "\0", "\u{7f}"] {
                assert_eq!(
                    PromptAnswer::Entry(invalid.into()).validate_and_chord(kind),
                    Err(Error::InvalidArgument)
                );
            }
        }
        for invalid in ["-1", "+1", "1.0", "１", " 1"] {
            assert_eq!(
                PromptAnswer::Entry(invalid.into()).validate_and_chord(PromptKind::GoToLine),
                Err(Error::InvalidArgument)
            );
        }
        for invalid in ["A", "λ", "a b", "eval(1)"] {
            assert_eq!(
                PromptAnswer::Entry(invalid.into()).validate_and_chord(PromptKind::Command),
                Err(Error::InvalidArgument)
            );
        }
        assert_eq!(
            PromptAnswer::Entry("λ".repeat(SEARCH_BYTES / 2))
                .validate_and_chord(PromptKind::Replace),
            Ok(None)
        );
    }

    #[test]
    fn prompt_state_text_is_exact_hex_bounded_before_encoding_and_separate_from_validity() {
        let mut snapshot = PromptState::empty();
        snapshot.kind = "replace";
        snapshot.field = "replacement";
        snapshot.text = "é\t\n";
        snapshot.replacement = "λ";
        snapshot.status = "No match";
        snapshot.target = Some(Err(Error::StaleRevision));
        let fields = snapshot.fields(2, "feedback").unwrap();
        assert!(fields.contains("target=-\ttarget-error=stale-revision\t"));
        assert!(fields.contains("\ttext=c3a9090a\treplacement=cebb\t"));
        assert!(fields.ends_with("status=4e6f206d61746368\tnotice=666565646261636b"));
        assert_eq!(snapshot.fields(0, ""), Err(Error::InvalidArgument));
        for (refused, wire) in [(false, "0"), (true, "1")] {
            snapshot.refused = Some(refused);
            assert!(snapshot
                .fields(2, "")
                .unwrap()
                .contains(&format!("\trefused={wire}\t")));
        }
        let boundary = "x".repeat(PROMPT_BYTES);
        let oversized = "x".repeat(PROMPT_BYTES + 1);
        for field in ["text", "replacement", "status", "notice"] {
            let mut snapshot = PromptState::empty();
            let mut notice = "";
            let slot = match field {
                "text" => &mut snapshot.text,
                "replacement" => &mut snapshot.replacement,
                "status" => &mut snapshot.status,
                _ => &mut notice,
            };
            *slot = &boundary;
            assert!(snapshot.fields(1, notice).is_ok());
            match field {
                "text" => snapshot.text = &oversized,
                "replacement" => snapshot.replacement = &oversized,
                "status" => snapshot.status = &oversized,
                _ => notice = &oversized,
            }
            assert_eq!(snapshot.fields(1, notice), Err(Error::Limit));
        }
        let mut snapshot = PromptState::empty();
        snapshot.text = &boundary;
        snapshot.replacement = &boundary;
        snapshot.status = &boundary;
        assert!(frame(snapshot.fields(u64::MAX, &boundary).unwrap().as_bytes()).is_ok());
    }

    #[test]
    fn decoded_wheel_grammar_bounds_signed_normalized_deltas() {
        let request = Request::parse(b"1\t12\twheel\t2\t3\t4\t-6\t9").unwrap();
        assert_eq!(
            request.operation,
            Operation::Wheel {
                tab: 2,
                revision: 3,
                generation: 4,
                rows: -6,
                columns: 9,
            }
        );
        assert!(request.is_mutating() && !request.is_edit());
        let mut ui = Controller::default();
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        for tail in ["0\t-0", "-16777216\t16777216", "0001\t-0001"] {
            assert!(Request::parse(format!("1\t12\twheel\t2\t3\t4\t{tail}").as_bytes()).is_ok());
        }
        for (tail, error) in [
            ("0", Error::Protocol),
            ("0\t0\textra", Error::Protocol),
            ("+1\t0", Error::Protocol),
            ("-\t0", Error::Protocol),
            ("--1\t0", Error::Protocol),
            ("1.0\t0", Error::Protocol),
            ("0\t-16777217", Error::InvalidArgument),
            ("2147483648\t0", Error::InvalidArgument),
            ("18446744073709551616\t0", Error::Protocol),
        ] {
            assert_eq!(
                Request::parse(format!("1\t12\twheel\t2\t3\t4\t{tail}").as_bytes()).unwrap_err(),
                Refusal { id: 12, error }
            );
        }
        assert_eq!(wheel_delta(i32::MIN), Err(Error::InvalidArgument));
        assert_eq!(wheel_delta(i32::MAX), Err(Error::InvalidArgument));
    }

    #[test]
    fn decoded_pointer_grammar_bounds_pixels_phases_and_native_authority() {
        let request = Request::parse(b"1\t8\tpointer\t2\t3\t4\tpress\t12\t34\t1").unwrap();
        assert_eq!(
            request.operation,
            Operation::Pointer {
                tab: 2,
                revision: 3,
                generation: 4,
                phase: td_ui::editor::PointerPhase::Press,
                x: 12,
                y: 34,
                extend: true,
            }
        );
        assert!(request.is_mutating() && !request.is_edit());
        let mut ui = Controller::default();
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        for (tail, error) in [
            ("press\t0\t0", Error::Protocol),
            ("press\t0\t0\t0\textra", Error::Protocol),
            ("press\t-1\t0\t0", Error::Protocol),
            ("press\t0\t0\t2", Error::Protocol),
            ("enter\t0\t0\t0", Error::InvalidArgument),
            ("press\t8388608\t0\t0", Error::InvalidArgument),
            ("release\t0\t4294967296\t0", Error::InvalidArgument),
        ] {
            assert_eq!(
                Request::parse(format!("1\t8\tpointer\t2\t3\t4\t{tail}").as_bytes()).unwrap_err(),
                Refusal { id: 8, error }
            );
        }
        assert_eq!(pointer_fixed(8_388_607), Ok(2_147_483_392));
        assert_eq!(pointer_fixed(8_388_608), Err(Error::InvalidArgument));
        assert!(Request::parse(b"1\t8\tpointer\t2\t3\t4\tmove\t8388607\t0\t0").is_ok());
    }

    #[test]
    fn decoded_key_grammar_is_bounded_private_and_native_only() {
        let request = Request::parse(b"1\t9\tkey\t2\t3\t4\t70726976617465").unwrap();
        assert_eq!(
            request.operation,
            Operation::Key {
                tab: 2,
                revision: 3,
                generation: 4,
                chord: "private".into(),
            }
        );
        assert!(request.is_mutating() && !request.is_edit());
        assert!(!format!("{request:?}").contains("private"));
        assert!(format!("{request:?}").contains("chord_bytes: 7"));
        let mut ui = Controller::default();
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        for (arguments, error) in [
            ("2\t3\t4".to_owned(), Error::Protocol),
            ("2\t3\t4\t61\textra".to_owned(), Error::Protocol),
            ("2\t3\t-1\t61".to_owned(), Error::Protocol),
            ("2\t3\t4\t6A".to_owned(), Error::Protocol),
            ("2\t3\t4\tff".to_owned(), Error::InvalidText),
            ("2\t3\t4\t-".to_owned(), Error::InvalidArgument),
            ("2\t3\t4\t0a".to_owned(), Error::InvalidArgument),
            ("2\t3\t4\tc285".to_owned(), Error::InvalidArgument),
            (format!("2\t3\t4\t{}", "61".repeat(33)), Error::Limit),
        ] {
            let refusal = Request::parse(format!("1\t9\tkey\t{arguments}").as_bytes()).unwrap_err();
            assert_eq!(refusal, Refusal { id: 9, error });
        }
        assert!(Request::parse(b"1\t0\tkey\t1\t0\t1\tf09f9880").is_ok());
        assert!(validate_chord(&"a".repeat(32)).is_ok());
        assert_eq!(validate_chord(&"a".repeat(33)), Err(Error::Limit));
    }

    #[test]
    fn save_grammar_pins_revision_and_explicit_save_as_path_without_replay_authority() {
        let secret = "private-save-path";
        let request =
            Request::parse(format!("1\t0\tsave-as\t1\t0\t{}", hex(secret.as_bytes())).as_bytes())
                .unwrap();
        let debug = format!("{request:?}");
        assert!(debug.contains("path_bytes"));
        assert!(!debug.contains(secret) && !debug.contains(&hex(secret.as_bytes())));
        for payload in ["1\t1\tsave\t2\t3", "1\t2\tsave-as\t2\t3\t2fff"] {
            let request = Request::parse(payload.as_bytes()).unwrap();
            let mut ui = Controller::default();
            assert!(request.is_mutating());
            assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
            assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        }
        for payload in [
            "save",
            "save\t1",
            "save\t1\t0\t61",
            "save-as\t1\t0",
            "save-as\t1\t0\t61\textra",
            "save\t1\t-1",
        ] {
            assert_eq!(
                Request::parse(format!("1\t3\t{payload}").as_bytes())
                    .unwrap_err()
                    .error,
                Error::Protocol
            );
        }
        for path in ["-", "00"] {
            assert_eq!(
                Request::parse(format!("1\t4\tsave-as\t1\t0\t{path}").as_bytes())
                    .unwrap_err()
                    .error,
                Error::InvalidArgument
            );
        }
        assert_eq!(
            Request::parse(format!("1\t5\tsave-as\t1\t0\t{}", "61".repeat(4097)).as_bytes())
                .unwrap_err()
                .error,
            Error::Limit
        );
    }

    #[test]
    fn open_accepts_only_bounded_nonempty_non_nul_os_paths() {
        use std::os::unix::ffi::OsStrExt;
        let secret = "private-draft-path";
        let request =
            Request::parse(format!("1\t8\topen\t{}", hex(secret.as_bytes())).as_bytes()).unwrap();
        let debug = format!("{request:?}");
        assert!(debug.contains("Open") && debug.contains("path_bytes: 18"));
        assert!(!debug.contains(secret) && !debug.contains(&hex(secret.as_bytes())));
        let request = Request::parse(b"1\t9\topen\t2fff").unwrap();
        let Operation::Open(path) = &request.operation else {
            panic!("not Open")
        };
        assert_eq!(path.as_os_str().as_bytes(), b"/\xff");
        assert!(request.is_mutating());
        let mut ui = Controller::default();
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        for (path, expected) in [
            ("-".to_owned(), Error::InvalidArgument),
            ("610062".to_owned(), Error::InvalidArgument),
            ("2F".to_owned(), Error::Protocol),
            ("6".to_owned(), Error::Protocol),
            ("61".repeat(4097), Error::Limit),
        ] {
            assert_eq!(
                Request::parse(format!("1\t9\topen\t{path}").as_bytes())
                    .unwrap_err()
                    .error,
                expected
            );
        }
        assert!(Request::parse(format!("1\t9\topen\t{}", "61".repeat(4096)).as_bytes()).is_ok());
        for payload in ["1\t9\topen", "1\t9\topen\t61\textra"] {
            assert_eq!(
                Request::parse(payload.as_bytes()).unwrap_err().error,
                Error::Protocol
            );
        }
    }

    #[test]
    fn close_requests_have_strict_native_only_grammar() {
        for payload in [
            "1\t0\tquit",
            "1\t1\tclose-tab\t2\t3",
            "1\t2\tdialog-answer\t4\t2\t3\tcancel",
            "1\t3\tdialog-answer\t4\t2\t3\tdiscard",
            "1\t4\tdialog-answer\t4\t2\t3\tsave",
            "1\t5\tdialog-answer\t4\t2\t3\tpath\t2fff",
            "1\t6\tdialog-answer\t4\t2\t3\treload",
            "1\t7\tdialog-answer\t4\t2\t3\tdiscard-reload",
            "1\t8\tdialog-answer\t4\t2\t3\tsave-as\t2fff",
        ] {
            let request = Request::parse(payload.as_bytes()).unwrap();
            assert!(request.is_mutating());
            let mut ui = Controller::default();
            assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
            assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        }
        for payload in [
            "quit\textra",
            "close-tab",
            "close-tab\t1",
            "close-tab\t1\t0\textra",
            "dialog-answer\t1\t2\t3",
            "dialog-answer\t1\t2\t3\tcancel\textra",
            "dialog-answer\t-1\t2\t3\tdiscard",
            "dialog-answer\t1\t2\t3\tsave\textra",
            "dialog-answer\t1\t2\t3\tpath",
            "dialog-answer\t1\t2\t3\tpath\t61\textra",
            "dialog-answer\t1\t2\t3\treload\textra",
            "dialog-answer\t1\t2\t3\tdiscard-reload\textra",
            "dialog-answer\t1\t2\t3\tsave-as",
            "dialog-answer\t1\t2\t3\tsave-as\t61\textra",
        ] {
            assert_eq!(
                Request::parse(format!("1\t4\t{payload}").as_bytes())
                    .unwrap_err()
                    .error,
                Error::Protocol
            );
        }
        for answer in ["force", "Discard", ""] {
            assert_eq!(
                Request::parse(format!("1\t5\tdialog-answer\t1\t2\t3\t{answer}").as_bytes())
                    .unwrap_err()
                    .error,
                Error::InvalidArgument
            );
        }
    }

    #[test]
    fn dialog_paths_are_bounded_os_bytes_and_redacted() {
        let secret = "private-dialog-destination";
        let request = Request::parse(
            format!(
                "1\t0\tdialog-answer\t1\t2\t3\tpath\t{}",
                hex(secret.as_bytes())
            )
            .as_bytes(),
        )
        .unwrap();
        let debug = format!("{request:?}");
        assert!(debug.contains("path_bytes: 26"));
        assert!(!debug.contains(secret));
        assert!(!debug.contains(&hex(secret.as_bytes())));
        for (path, expected) in [
            (String::new(), Error::Protocol),
            ("00".into(), Error::InvalidArgument),
            ("610062".into(), Error::InvalidArgument),
            ("x1".into(), Error::Protocol),
            ("1".into(), Error::Protocol),
            ("61".repeat(4097), Error::Limit),
        ] {
            assert_eq!(
                Request::parse(format!("1\t0\tdialog-answer\t1\t2\t3\tpath\t{path}").as_bytes())
                    .unwrap_err()
                    .error,
                expected
            );
        }
        assert!(Request::parse(
            format!("1\t0\tdialog-answer\t1\t2\t3\tpath\t{}", "61".repeat(4096)).as_bytes()
        )
        .is_ok());
    }

    #[test]
    fn conflict_save_as_paths_share_bounds_and_debug_privacy() {
        let secret = b"private-conflict-destination";
        let request = Request::parse(
            format!("1\t0\tdialog-answer\t1\t2\t3\tsave-as\t{}", hex(secret)).as_bytes(),
        )
        .unwrap();
        let debug = format!("{request:?}");
        assert!(debug.contains("SaveAs { path_bytes: 28 }"));
        assert!(!debug.contains("private-conflict-destination"));
        assert!(!debug.contains(&hex(secret)));
        for (path, error) in [
            ("".into(), Error::Protocol),
            ("00".into(), Error::InvalidArgument),
            ("x1".into(), Error::Protocol),
            ("61".repeat(4097), Error::Limit),
        ] {
            assert_eq!(
                Request::parse(format!("1\t0\tdialog-answer\t1\t2\t3\tsave-as\t{path}").as_bytes())
                    .unwrap_err()
                    .error,
                error
            );
        }
    }

    #[test]
    fn new_tab_admission_is_native_only_and_has_no_arguments() {
        let request = Request::parse(b"1\t8\tnew").unwrap();
        assert_eq!(request.operation, Operation::New);
        assert!(request.is_mutating());
        let mut ui = Controller::default();
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        assert_eq!(ui.editor().tabs().count(), 0);
        for extra in ["1", "extra", ""] {
            assert_eq!(
                Request::parse(format!("1\t8\tnew\t{extra}").as_bytes())
                    .unwrap_err()
                    .error,
                Error::Protocol,
            );
        }
    }

    #[test]
    fn spelling_job_admission_is_native_only_and_strictly_framed() {
        let request = Request::parse(b"1\t1\tcheck-spelling\t2\t0").unwrap();
        assert!(request.is_mutating());
        assert!(!request.is_edit());
        let mut ui = Controller::default();
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        for payload in [
            "1\t1\tcheck-spelling",
            "1\t1\tcheck-spelling\t2",
            "1\t1\tcheck-spelling\t2\t0\textra",
            "1\t1\tcheck-spelling\t2\t-1",
        ] {
            assert_eq!(
                Request::parse(payload.as_bytes()).unwrap_err().error,
                Error::Protocol
            );
        }
    }

    #[test]
    fn remote_mode_and_line_commands_match_replay_without_text_history() {
        let mut ui = Controller::default();
        let mut replay = crate::replay::Session::default();
        for controller in [&mut ui, &mut replay.ui] {
            controller
                .dispatch(Event::Load("é\nsecond\n".as_bytes()))
                .unwrap();
        }
        for (remote, local) in [
            ("set-auto-fill\t1\t0\t1", "set-auto-fill\t1\t0\t1"),
            ("set-fill-column\t1\t0\t20", "set-fill-column\t1\t0\t20"),
            ("set-key-profile\t1\t0\temacs", "set-key-profile\temacs"),
            ("go-to-line\t1\t0\t2", "go-to-line\t1\t0\t2"),
            ("go-to-line\t1\t0\t3", "go-to-line\t1\t0\t3"),
            ("go-to-line\t1\t0\t1", "go-to-line\t1\t0\t1"),
            ("set-fill-column\t1\t0\t240", "set-fill-column\t1\t0\t240"),
            ("set-auto-fill\t1\t0\t0", "set-auto-fill\t1\t0\t0"),
            ("set-key-profile\t1\t0\twindows", "set-key-profile\twindows"),
        ] {
            Request::parse(format!("1\t1\t{remote}").as_bytes())
                .unwrap()
                .execute(&mut ui)
                .unwrap();
            assert!(replay
                .request(format!("1\t1\t{local}").as_bytes())
                .starts_with("1\t1\tok\t"));
            assert_eq!(state(&ui), state(&replay.ui));
            assert_eq!(
                format!("{:?}", ui.editor()),
                format!("{:?}", replay.ui.editor())
            );
            let doc = ui.editor().document(1).unwrap();
            assert_eq!(doc.text(), "é\nsecond\n");
            assert_eq!(doc.revision(), 0);
            assert!(!doc.dirty());
            assert_eq!(doc.history_depth(), (0, 0));
        }
        assert_eq!(
            ui.editor().document(1).unwrap().selection(),
            Selection {
                anchor: 0,
                caret: 0
            }
        );
    }

    #[test]
    fn remote_mode_refusals_preserve_modes_prefix_and_selection() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load("é\nsecond\n".as_bytes())).unwrap();
        ui.dispatch(Event::Profile(td_ui::editor_keys::Profile::Emacs))
            .unwrap();
        ui.dispatch(Event::Key {
            tab: 1,
            revision: 0,
            chord: "C-x",
        })
        .unwrap();
        let before = state(&ui);
        for (command, error) in [
            ("set-fill-column\t1\t0\t19", Error::InvalidArgument),
            ("set-fill-column\t1\t0\t241", Error::InvalidArgument),
            ("go-to-line\t1\t0\t0", Error::InvalidArgument),
            ("go-to-line\t1\t0\t4", Error::InvalidPosition),
            ("set-auto-fill\t1\t1\t1", Error::StaleRevision),
            ("set-key-profile\t1\t1\twindows", Error::StaleRevision),
            ("set-key-profile\t99\t0\twindows", Error::MissingTab),
            ("set-fill-column\t99\t0\t999", Error::MissingTab),
            ("set-fill-column\t1\t1\t999", Error::StaleRevision),
        ] {
            let request = Request::parse(format!("1\t1\t{command}").as_bytes()).unwrap();
            assert!(request.is_edit());
            assert_eq!(request.execute(&mut ui), Err(error));
            assert_eq!(state(&ui), before);
        }
        ui.dispatch(Event::New).unwrap();
        let before = state(&ui);
        for command in [
            "set-auto-fill\t1\t0\t1",
            "set-fill-column\t1\t0\t40",
            "go-to-line\t1\t0\t2",
            "set-key-profile\t1\t0\twindows",
        ] {
            assert_eq!(
                Request::parse(format!("1\t1\t{command}").as_bytes())
                    .unwrap()
                    .execute(&mut ui),
                Err(Error::InvalidArgument)
            );
            assert_eq!(state(&ui), before);
        }
        for (command, error) in [
            ("set-auto-fill\t2\t0\t2", Error::Protocol),
            ("set-auto-fill\t2\t0\t01", Error::Protocol),
            ("set-fill-column\t2\t0", Error::Protocol),
            ("go-to-line\t2\t0\t1\t2", Error::Protocol),
            ("set-key-profile\t2\t0\tEmacs", Error::InvalidArgument),
            ("set-key-profile\t99\t0\tEmacs", Error::InvalidArgument),
            ("set-auto-fill\t2\t0", Error::Protocol),
            ("set-auto-fill\t2\t0\t1\textra", Error::Protocol),
            ("set-fill-column\t2\t0\t20\textra", Error::Protocol),
            ("go-to-line\t2\t0", Error::Protocol),
            ("set-key-profile\t2\t0", Error::Protocol),
            ("set-key-profile\t2\t0\temacs\textra", Error::Protocol),
        ] {
            assert_eq!(
                Request::parse(format!("1\t9\t{command}").as_bytes()).unwrap_err(),
                Refusal { id: 9, error }
            );
        }
    }

    #[test]
    fn wait_frame_parser_keeps_native_fences_out_of_controller_dispatch() {
        for target in [0, 1, u64::MAX] {
            let request = Request::parse(format!("1\t9\twait-frame\t{target}").as_bytes()).unwrap();
            assert_eq!(request.operation, Operation::WaitFrame(target));
            let mut ui = Controller::default();
            assert!(!request.is_edit());
            assert!(request.response(&ui).contains("\terror\tunavailable\t"));
            assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        }
        for command in [
            "wait-frame",
            "wait-frame\t",
            "wait-frame\t1\t2",
            "wait-frame\t-1",
            "wait-frame\t18446744073709551616",
        ] {
            assert_eq!(
                Request::parse(format!("1\t9\t{command}").as_bytes()).unwrap_err(),
                Refusal {
                    id: 9,
                    error: Error::Protocol
                }
            );
        }
    }

    fn spelling_page(
        ui: &Controller,
        spelling: &crate::spelling::WindowState,
        args: &str,
    ) -> String {
        Request::parse(format!("1\t7\tspelling-results\t{args}").as_bytes())
            .unwrap()
            .spelling_response(ui, spelling)
    }

    #[test]
    fn spelling_pages_pin_scan_and_revision_and_hide_partial_results() {
        use crate::spelling::{Dictionary, WindowState, STEP_SCALARS};
        let mut ui = Controller::default();
        let text = format!("naïve bad {}wrong", " ".repeat(STEP_SCALARS));
        ui.dispatch(Event::Load(text.as_bytes())).unwrap();
        let mut spelling = WindowState::default();
        assert_eq!(
            spelling_page(&ui, &spelling, "1\t0\t0\t0\t1"),
            "1\t7\tok\t1\t0\t0\tno-dictionary\t0\t0\t-\t-\t-\t-\t-"
        );
        spelling.install(Dictionary::parse(b"known").unwrap());
        assert!(spelling_page(&ui, &spelling, "1\t0\t0\t0\t1")
            .contains("\t0\tnot-checked\t0\t0\t-\t-\t-\t-\t-"));
        spelling.start(ui.editor(), 1, 0).unwrap();
        spelling.step(ui.editor()).unwrap();
        assert_eq!(
            spelling_page(&ui, &spelling, "1\t0\t0\t0\t1"),
            "1\t7\tok\t1\t0\t1\tchecking\t0\t0\t-\t-\t-\t-\t-"
        );
        spelling.step(ui.editor()).unwrap();
        let generation = ui.generation();
        assert_eq!(
            spelling_page(&ui, &spelling, "1\t0\t1\t0\t1"),
            "1\t7\tok\t1\t0\t1\tcomplete\t1\t2\t2\t2\t1\t0\t7,10"
        );
        assert_eq!(
            spelling_page(&ui, &spelling, "1\t0\t1\t1\t256"),
            format!(
                "1\t7\tok\t1\t0\t1\tcomplete\t2\t2\t2\t2\t1\t0\t{},{}",
                text.len() - 5,
                text.len()
            )
        );
        assert_eq!(
            spelling_page(&ui, &spelling, "1\t0\t1\t2\t1"),
            "1\t7\tok\t1\t0\t1\tcomplete\t2\t2\t2\t2\t1\t0\t-"
        );
        assert_eq!(ui.generation(), generation);
        // An inactive tab is readable, with no selection or generation change.
        ui.dispatch(Event::New).unwrap();
        assert!(spelling_page(&ui, &spelling, "1\t0\t1\t0\t1").contains("\tcomplete\t"));
        assert_eq!(ui.editor().active(), Some(2));
        spelling.start(ui.editor(), 1, 0).unwrap();
        assert!(
            spelling_page(&ui, &spelling, "1\t0\t1\t1\t1").contains("\terror\tstale-revision\t")
        );
        assert!(spelling_page(&ui, &spelling, "1\t0\t0\t0\t1").contains("\t2\tchecking\t"));
        spelling.install(Dictionary::parse(b"known").unwrap());
        assert!(
            spelling_page(&ui, &spelling, "1\t0\t2\t0\t1").contains("\terror\tstale-revision\t")
        );
        spelling.start(ui.editor(), 1, 0).unwrap();
        assert!(spelling_page(&ui, &spelling, "1\t0\t3\t0\t1").contains("\t3\tchecking\t"));
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Insert("x".into()),
        })
        .unwrap();
        // Query validates independently, even before the window observer runs.
        assert!(
            spelling_page(&ui, &spelling, "1\t0\t3\t0\t1").contains("\terror\tstale-revision\t")
        );
        assert!(spelling_page(&ui, &spelling, "1\t1\t0\t0\t1").contains("\tnot-checked\t"));
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 1,
            command: Command::Undo,
        })
        .unwrap();
        assert!(
            spelling_page(&ui, &spelling, "1\t2\t3\t0\t1").contains("\terror\tstale-revision\t")
        );
    }

    #[test]
    fn spelling_queries_isolate_pending_tabs_and_reject_closed_targets() {
        use crate::spelling::{Dictionary, WindowState, STEP_SCALARS};
        let mut ui = Controller::default();
        ui.dispatch(Event::Load("bad ".repeat(STEP_SCALARS).as_bytes()))
            .unwrap();
        ui.dispatch(Event::Load(b"wrong")).unwrap();
        let mut spelling = WindowState::default();
        spelling.install(Dictionary::parse(b"known").unwrap());
        spelling.start(ui.editor(), 1, 0).unwrap();
        spelling.step(ui.editor()).unwrap();
        assert_eq!(
            spelling_page(&ui, &spelling, "2\t0\t0\t0\t1"),
            "1\t7\tok\t2\t0\t0\tnot-checked\t0\t0\t-\t-\t-\t-\t-"
        );
        assert!(
            spelling_page(&ui, &spelling, "1\t0\t1\t1\t1").contains("\terror\tinvalid-position\t")
        );
        spelling.cancel();
        assert!(
            spelling_page(&ui, &spelling, "1\t0\t1\t0\t1").contains("\terror\tstale-revision\t")
        );
        spelling.start(ui.editor(), 2, 0).unwrap();
        spelling.step(ui.editor()).unwrap();
        spelling.start(ui.editor(), 1, 0).unwrap();
        let generation = ui.generation();
        assert_eq!(
            spelling_page(&ui, &spelling, "2\t0\t2\t0\t1"),
            "1\t7\tok\t2\t0\t2\tcomplete\t1\t1\t1\t1\t0\t0\t0,5"
        );
        assert!(spelling_page(&ui, &spelling, "1\t0\t3\t0\t1").contains("\t3\tchecking\t"));
        assert_eq!(ui.generation(), generation);
        ui.dispatch(Event::Close {
            tab: 2,
            revision: 0,
        })
        .unwrap();
        assert!(spelling_page(&ui, &spelling, "2\t0\t2\t0\t1").contains("\terror\tmissing-tab\t"));
        assert!(spelling_page(&ui, &spelling, "1\t0\t3\t0\t1").contains("\t3\tchecking\t"));
        ui.dispatch(Event::Close {
            tab: 1,
            revision: 0,
        })
        .unwrap();
        assert!(spelling_page(&ui, &spelling, "1\t0\t3\t0\t1").contains("\terror\tmissing-tab\t"));
        spelling.observe(ui.editor());
        assert!(!spelling.running());
    }

    #[test]
    fn spelling_page_refusals_and_range_bounds_are_explicit() {
        use crate::spelling::{Dictionary, WindowState, MARKS};
        let mut ui = Controller::default();
        ui.dispatch(Event::Load("x ".repeat(MARKS + 3).as_bytes()))
            .unwrap();
        let mut spelling = WindowState::default();
        spelling.install(Dictionary::parse(b"known").unwrap());
        spelling.start(ui.editor(), 1, 0).unwrap();
        while spelling.running() {
            spelling.step(ui.editor()).unwrap();
        }
        let response = spelling_page(&ui, &spelling, "1\t0\t1\t0\t256");
        assert!(response.starts_with(&format!(
            "1\t7\tok\t1\t0\t1\tcomplete\t256\t{MARKS}\t{}\t{}\t0\t1\t0,1",
            MARKS + 3,
            MARKS + 3
        )));
        assert_eq!(response.split('\t').skip(13).count(), SPELLING_RANGES);
        assert!(response.len() < 16 * 1024);
        for (args, code) in [
            ("99\t0\t0\t0\t1", "missing-tab"),
            ("1\t9\t0\t0\t1", "stale-revision"),
            ("1\t0\t0\t1\t1", "invalid-argument"),
            ("1\t0\t1\t0\t0", "invalid-argument"),
            ("1\t0\t1\t0\t257", "invalid-argument"),
            ("1\t0\t1\t10001\t1", "invalid-position"),
            ("1\t0\t2\t0\t1", "stale-revision"),
        ] {
            assert!(
                spelling_page(&ui, &spelling, args).contains(&format!("\terror\t{code}\t")),
                "{args}"
            );
        }
        for args in [
            "",
            "1\t0\t0\t0",
            "1\t0\t0\t0\t1\t0",
            "1\t0\t-1\t0\t1",
            "1\t0\t18446744073709551616\t0\t1",
        ] {
            assert_eq!(
                Request::parse(format!("1\t7\tspelling-results\t{args}").as_bytes())
                    .unwrap_err()
                    .error,
                Error::Protocol
            );
        }
        let request = Request::parse(b"1\t7\tspelling-results\t1\t0\t0\t0\t1").unwrap();
        assert!(!request.is_edit());
        assert!(request.response(&ui).contains("\terror\tunavailable\t"));
        assert_eq!(request.execute(&mut ui), Err(Error::InvalidArgument));
        spelling.cancel();
        spelling.install(Dictionary::parse(b"x").unwrap());
        spelling.start(ui.editor(), 1, 0).unwrap();
        while spelling.running() {
            spelling.step(ui.editor()).unwrap();
        }
        assert_eq!(
            spelling_page(&ui, &spelling, "1\t0\t0\t0\t1"),
            format!(
                "1\t7\tok\t1\t0\t2\tcomplete\t0\t0\t{}\t0\t0\t0\t-",
                MARKS + 3
            )
        );
    }

    #[test]
    fn a_decoded_frame_parses_to_the_editor_request_and_every_code_fits_the_line() {
        let bytes = frame(b"1\t17\ttext\t1\t0\t0\t4").unwrap();
        let mut decoder = Decoder::default();
        decoder.push(&bytes).unwrap();
        assert_eq!(
            Request::parse(&decoder.finish().unwrap()).unwrap(),
            Request {
                id: 17,
                operation: Operation::Text {
                    tab: 1,
                    revision: 0,
                    offset: 0,
                    limit: 4
                },
            }
        );
        // Every code stands unquoted in the refusal line; the toolkit
        // states the grammar and the editor pins its own codes to it.
        for error in [
            Error::InvalidText,
            Error::InvalidPosition,
            Error::InvalidArgument,
            Error::Limit,
            Error::MissingTab,
            Error::StaleRevision,
            Error::Dirty,
            Error::Exhausted,
            Error::Protocol,
            Error::Unavailable,
        ] {
            assert!(td_ui::control::valid_code(error.code()), "{}", error.code());
        }
        assert!(td_ui::control::valid_code("no-match"));
        assert_eq!(
            Request::parse(b"1\t3\tfind\t1\t0\t0\t0\t78\t0\t0")
                .unwrap()
                .mutation(String::new(), || Err(Error::Unavailable))
                .unwrap_err(),
            "1\t3\terror\tno-match\t6e6f2d6d61746368"
        );
    }

    #[test]
    fn strict_request_grammar_rejects_unknown_or_incomplete_commands_and_recovers_ids() {
        for (input, id) in [
            ("", 0),
            ("2\t12\tstate", 0),
            ("1\t+1\tstate", 0),
            ("1\t18446744073709551616\tstate", 0),
            ("1\t12\tstate\n", 0),
            ("1\t12\tstáte", 0),
            ("1\t12\tstate\t", 12),
            ("1\t12\tnew\t1", 12),
            ("1\t12\tinsert\t1\t0\t61", 12),
            ("1\t12\ttext\t1\t0\t0", 12),
            ("1\t12\ttext\t1\t0\t-1\t4", 12),
            ("1\t12\ttext\t1\t0\t0\t4\textra", 12),
        ] {
            assert_eq!(
                Request::parse(input.as_bytes()),
                Err(Refusal {
                    id,
                    error: Error::Protocol
                }),
                "{input}"
            );
        }
        // The worker's `Parse` is the inherent parser, not a second grammar.
        for input in [b"1\t5\tstate".as_slice(), b"1\t5\tnew\tx", b"\xff"] {
            assert_eq!(
                <Request as td_ui::control::Parse>::parse(input),
                Request::parse(input)
            );
        }
        assert_eq!(Request::parse(b"1\t000\tstate").unwrap().id, 0);
        assert_eq!(
            Request::parse(b"1\t18446744073709551615\tstate")
                .unwrap()
                .id,
            u64::MAX
        );
        assert_eq!(
            Request::parse(&vec![b'\t'; MAX_FRAME + 1]),
            Err(Refusal {
                id: 0,
                error: Error::Limit
            })
        );
        assert!(Request::parse(&vec![b'\t'; MAX_FRAME]).is_err());
        assert_eq!(
            Request::parse(&[0xff]),
            Err(Refusal {
                id: 0,
                error: Error::Protocol
            })
        );
        assert_eq!(
            Refusal {
                id: 9,
                error: Error::StaleRevision
            }
            .response(),
            "1\t9\terror\tstale-revision\t7374616c652d7265766973696f6e"
        );
    }

    #[test]
    fn read_only_snapshots_and_scalar_pages_match_replay_without_mutating_state() {
        let mut replay = crate::replay::Session::default();
        replay.ui.dispatch(Event::Load("aλ🦀z".as_bytes())).unwrap();
        replay
            .ui
            .dispatch(Event::Edit {
                tab: 1,
                revision: 0,
                command: Command::Select(Selection {
                    anchor: 7,
                    caret: 1,
                }),
            })
            .unwrap();
        for input in [
            "1\t3\tstate",
            "1\t3\ttext\t1\t0\t0\t4",
            "1\t3\ttext\t1\t0\t3\t4",
            "1\t3\ttext\t1\t0\t7\t4",
            "1\t3\ttext\t1\t0\t8\t4",
            "1\t3\ttext\t1\t0\t2\t4",
            "1\t3\ttext\t1\t1\t0\t4",
            "1\t3\ttext\t1\t0\t0\t3",
            "1\t3\ttext\t2\t0\t0\t4",
        ] {
            let before = format!("{:?}", replay.ui.editor());
            let generation = replay.ui.generation();
            let view = replay.ui.tab_view(1).unwrap();
            let response = Request::parse(input.as_bytes())
                .unwrap()
                .response(&replay.ui);
            assert_eq!(response, replay.request(input.as_bytes()));
            assert_eq!(format!("{:?}", replay.ui.editor()), before);
            assert_eq!(replay.ui.generation(), generation);
            assert_eq!(replay.ui.tab_view(1).unwrap(), view);
            assert!(response.len() <= MAX_FRAME);
            assert!(frame(response.as_bytes()).is_ok());
        }
        assert_eq!(page(&replay.ui, 1, 0, 0, 4).unwrap(), "3\t61cebb");
        assert_eq!(page(&replay.ui, 1, 0, 3, 4).unwrap(), "7\tf09fa680");
        assert_eq!(page(&replay.ui, 1, 0, 8, 4).unwrap(), "8\t-");
        assert_eq!(
            page(&replay.ui, 1, 0, usize::MAX, 4),
            Err(Error::InvalidPosition)
        );
        assert_eq!(
            page(&replay.ui, 1, 0, 0, PAGE_BYTES + 1),
            Err(Error::InvalidArgument)
        );
        let request = Request::parse(b"1\t3\ttext\t1\t0\t0\t4").unwrap();
        replay
            .ui
            .dispatch(Event::Edit {
                tab: 1,
                revision: 0,
                command: Command::Insert("b".into()),
            })
            .unwrap();
        replay
            .ui
            .dispatch(Event::Edit {
                tab: 1,
                revision: 1,
                command: Command::Undo,
            })
            .unwrap();
        assert!(request
            .response(&replay.ui)
            .contains("error\tstale-revision"));
    }

    #[test]
    fn maximum_page_and_tab_snapshot_fit_the_frame_ceiling() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(&vec![b'x'; PAGE_BYTES + 1]))
            .unwrap();
        let response = Request {
            id: u64::MAX,
            operation: Operation::Text {
                tab: 1,
                revision: 0,
                offset: 0,
                limit: PAGE_BYTES,
            },
        }
        .response(&ui);
        assert!(response.ends_with(&"78".repeat(PAGE_BYTES)));
        assert!(frame(response.as_bytes()).is_ok());
        for _ in 1..64 {
            ui.dispatch(Event::New).unwrap();
        }
        let response = Request {
            id: 1,
            operation: Operation::State,
        }
        .response(&ui);
        assert_eq!(response.matches("\ttab=").count(), 64);
        assert_eq!(response.matches("\tview=").count(), 64);
        assert!(frame(response.as_bytes()).is_ok());
    }

    #[test]
    fn arbitrary_framed_input_has_closed_error_paths_through_the_editor_grammar() {
        let mut completed = 0;
        for seed in 0u64..1000 {
            let mut value = seed;
            let bytes: Vec<_> = (0..64)
                .map(|_| {
                    value = value.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (value >> 32) as u8
                })
                .collect();
            let mut decoder = Decoder::default();
            let _ = decoder.push(&bytes);
            if let Some(payload) = decoder.payload() {
                let _ = Request::parse(payload);
            }
            let _ = decoder.finish();
            let _ = Request::parse(&bytes);
            if seed % 3 == 0 {
                let framed = frame(&bytes).unwrap();
                let mut decoder = Decoder::default();
                for part in framed.chunks((seed % 7 + 1) as usize) {
                    decoder.push(part).unwrap();
                }
                assert_eq!(decoder.payload(), Some(bytes.as_slice()));
                let _ = Request::parse(decoder.payload().unwrap());
                assert_eq!(decoder.finish().unwrap(), bytes);
                completed += 1;
            }
        }
        assert_eq!(completed, 334);
    }

    #[test]
    fn malformed_envelopes_and_read_only_commands_echo_identical_refusals_in_replay() {
        let mut replay = crate::replay::Session::default();
        for input in [
            b"".as_slice(),
            b"2\t12\tstate",
            b"1\t+1\tstate",
            b"1\t18446744073709551616\tstate",
            b"1\t12\tstate\n",
            "1\t12\tstáte".as_bytes(),
            b"1\t12",
            b"1\t12\tstate\t",
            b"1\t12\ttext\t1\t0\t0",
            b"1\t12\ttext\t1\t0\t-1\t4",
            b"1\t12\ttext\t1\t0\t0\t4\textra",
            &[0xff],
            &vec![b'\t'; MAX_FRAME + 1],
        ] {
            let refusal = Request::parse(input).unwrap_err();
            assert_eq!(refusal.response(), replay.request(input));
            assert_eq!(replay.ui.generation(), 0);
            assert_eq!(replay.ui.editor().tabs().count(), 0);
        }
    }

    #[test]
    fn remote_search_and_replace_match_replay_unicode_selection_and_history() {
        let mut ui = Controller::default();
        let mut replay = crate::replay::Session::default();
        for controller in [&mut ui, &mut replay.ui] {
            controller
                .dispatch(Event::Load("λ one λ\none".as_bytes()))
                .unwrap();
        }
        for (remote, local) in [
            ("find\t1\t0\t0\t0\tcebb\t0\t0", "find\t1\t0\tcebb\t0\t0"),
            ("find\t1\t0\t0\t2\tcebb\t0\t0", "find\t1\t0\tcebb\t0\t0"),
            ("find\t1\t0\t7\t9\tcebb\t0\t1", "find\t1\t0\tcebb\t0\t1"),
            ("find\t1\t0\t0\t2\tcebb\t1\t1", "find\t1\t0\tcebb\t1\t1"),
            ("find\t1\t0\t7\t9\tcebb0a\t0\t1", "find\t1\t0\tcebb0a\t0\t1"),
            (
                "replace\t1\t0\t6f6e65\t6f6e65",
                "replace\t1\t0\t6f6e65\t6f6e65",
            ),
            (
                "replace\t1\t0\t6f6e65\t74776f0d0a",
                "replace\t1\t0\t6f6e65\t74776f0d0a",
            ),
            ("undo\t1\t1", "undo\t1\t1"),
            ("redo\t1\t2", "redo\t1\t2"),
            ("replace\t1\t3\t74776f0a\t-", "replace\t1\t3\t74776f0a\t-"),
            (
                "replace\t1\t4\t6d697373696e67\t78",
                "replace\t1\t4\t6d697373696e67\t78",
            ),
        ] {
            Request::parse(format!("1\t1\t{remote}").as_bytes())
                .unwrap()
                .execute(&mut ui)
                .unwrap();
            assert!(
                replay
                    .request(format!("1\t1\t{local}").as_bytes())
                    .starts_with("1\t1\tok\t"),
                "{local}"
            );
            assert_eq!(state(&ui), state(&replay.ui), "{remote}");
            if remote == "replace\t1\t0\t6f6e65\t6f6e65" {
                let doc = ui.editor().document(1).unwrap();
                assert_eq!(
                    doc.selection(),
                    Selection {
                        anchor: 13,
                        caret: 13
                    }
                );
                assert_eq!(doc.revision(), 0);
                assert_eq!(doc.history_depth(), (0, 0));
                assert!(!doc.dirty());
            }
            assert_eq!(
                format!("{:?}", ui.editor()),
                format!("{:?}", replay.ui.editor())
            );
        }
        let doc = ui.editor().document(1).unwrap();
        assert_eq!(doc.text(), "λ  λ\n");
        assert_eq!(doc.revision(), 4); // No-match replace is an admitted no-op.
        assert_eq!(doc.history_depth(), (2, 0));
    }

    #[test]
    fn remote_search_refusals_preserve_selection_prefix_and_model_state() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load("λ λ".as_bytes())).unwrap();
        ui.dispatch(Event::New).unwrap();
        ui.dispatch(Event::SelectTab(1)).unwrap();
        ui.dispatch(Event::Profile(td_ui::editor_keys::Profile::Emacs))
            .unwrap();
        ui.dispatch(Event::Key {
            tab: 1,
            revision: 0,
            chord: "C-x",
        })
        .unwrap();
        let before = state(&ui);
        let model = format!("{:?}", ui.editor());
        for (command, error) in [
            ("find\t1\t0\t2\t0\tcebb\t0\t0", Error::InvalidArgument),
            ("find\t1\t1\t0\t0\tcebb\t0\t0", Error::StaleRevision),
            ("replace\t1\t1\tcebb\t78", Error::StaleRevision),
            ("find\t2\t0\t0\t0\tcebb\t0\t0", Error::InvalidArgument),
            ("replace\t2\t0\tcebb\t78", Error::InvalidArgument),
            ("find\t9\t0\t0\t0\tcebb\t0\t0", Error::MissingTab),
            ("replace\t9\t0\tcebb\t78", Error::MissingTab),
            ("find\t1\t0\t0\t0\t-\t0\t0", Error::InvalidArgument),
            ("replace\t1\t0\t-\t78", Error::InvalidArgument),
            ("replace\t1\t0\tcebb\t00", Error::InvalidText),
            ("find\t1\t0\t0\t0\t78\t0\t1", Error::Unavailable),
            ("find\t1\t0\t0\t0\tcebb\t1\t0", Error::Unavailable),
            ("find\t1\t0\t0\t0\tcebb0d0a\t0\t1", Error::Unavailable),
            ("find\t9\t0\t0\t0\t-\t0\t0", Error::MissingTab),
            ("replace\t1\t1\t-\t78", Error::StaleRevision),
        ] {
            assert_eq!(
                Request::parse(format!("1\t1\t{command}").as_bytes())
                    .unwrap()
                    .execute(&mut ui),
                Err(error),
                "{command}"
            );
            assert_eq!(state(&ui), before);
            assert_eq!(format!("{:?}", ui.editor()), model);
        }
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Select(Selection {
                anchor: 2,
                caret: 0,
            }),
        })
        .unwrap();
        let before = state(&ui);
        let swapped = Request::parse(b"1\t1\tfind\t1\t0\t0\t2\tcebb\t0\t1").unwrap();
        assert_eq!(swapped.execute(&mut ui), Err(Error::InvalidArgument));
        assert_eq!(state(&ui), before); // Same sorted range, opposite direction.
    }

    #[test]
    fn remote_replace_refuses_expansion_before_mutating_document_or_history() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(&vec![b'a'; SEARCH_BYTES])).unwrap();
        let needle = "a".repeat(SEARCH_BYTES);
        let find = Request::parse(
            format!("1\t1\tfind\t1\t0\t0\t0\t{}\t0\t0", hex(needle.as_bytes())).as_bytes(),
        )
        .unwrap();
        find.execute(&mut ui).unwrap();
        assert_eq!(
            ui.editor().document(1).unwrap().selection().range(),
            0..SEARCH_BYTES
        );
        let before = state(&ui);
        let model = format!("{:?}", ui.editor());
        let request = Request::parse(
            format!("1\t2\treplace\t1\t0\t61\t{}", "62".repeat(INSERT_BYTES)).as_bytes(),
        )
        .unwrap();
        assert_eq!(request.execute(&mut ui), Err(Error::Limit));
        assert_eq!(state(&ui), before);
        assert_eq!(format!("{:?}", ui.editor()), model);
    }

    #[test]
    fn remote_search_grammar_bounds_text_and_redacts_debug_values() {
        for command in [
            "find\t1\t0\t0\t0\t61\t0",
            "find\t1\t0\t0\t0\t61\t2\t0",
            "find\t1\t0\t0\t0\t61\t0\ttrue",
            "find\t1\t0\t0\t0\t61\t0\t0\textra",
            "replace\t1\t0\t61",
            "replace\t1\t0\t61\t-\textra",
            "replace\t1\t0\t6A\t-",
        ] {
            assert_eq!(
                Request::parse(format!("1\t7\t{command}").as_bytes())
                    .unwrap_err()
                    .error,
                Error::Protocol
            );
        }
        for command in ["find\t1\t0\t0\t0\tff\t0\t0", "replace\t1\t0\t61\tff"] {
            assert_eq!(
                Request::parse(format!("1\t7\t{command}").as_bytes())
                    .unwrap_err()
                    .error,
                Error::InvalidText
            );
        }
        for (prefix, suffix, limit) in [
            ("find\t1\t0\t0\t0\t", "\t0\t0", SEARCH_BYTES),
            ("replace\t1\t0\t", "\t-", SEARCH_BYTES),
            ("replace\t1\t0\t61\t", "", INSERT_BYTES),
        ] {
            assert!(Request::parse(
                format!("1\t7\t{prefix}{}{suffix}", "61".repeat(limit)).as_bytes()
            )
            .is_ok());
            assert_eq!(
                Request::parse(
                    format!("1\t7\t{prefix}{}{suffix}", "61".repeat(limit + 1)).as_bytes()
                )
                .unwrap_err()
                .error,
                Error::Limit
            );
        }
        let mut ui = Controller::default();
        ui.dispatch(Event::New).unwrap();
        let before = state(&ui);
        for edit in [
            Edit::Insert {
                expected: Selection {
                    anchor: 0,
                    caret: 0,
                },
                text: "a".repeat(INSERT_BYTES + 1),
            },
            Edit::Find {
                expected: Selection {
                    anchor: 0,
                    caret: 0,
                },
                needle: "a".repeat(SEARCH_BYTES + 1),
                backward: false,
                wrap: false,
            },
            Edit::ReplaceAll {
                needle: "a".repeat(SEARCH_BYTES + 1),
                replacement: String::new(),
            },
            Edit::ReplaceAll {
                needle: "a".into(),
                replacement: "a".repeat(INSERT_BYTES + 1),
            },
        ] {
            assert_eq!(
                Request {
                    id: 1,
                    operation: Operation::Edit {
                        tab: 1,
                        revision: 0,
                        edit
                    }
                }
                .execute(&mut ui),
                Err(Error::Limit)
            );
            assert_eq!(state(&ui), before);
        }
        for command in [
            "find\t1\t0\t0\t0\t736563726574\t0\t0",
            "replace\t1\t0\t736563726574\t70726976617465",
        ] {
            let request = Request::parse(format!("1\t7\t{command}").as_bytes()).unwrap();
            let debug = format!("{request:?}");
            assert!(!debug.contains("secret") && !debug.contains("private"));
        }
    }

    #[test]
    fn remote_edits_match_replay_controller_state_views_and_undo_history() {
        let mut ui = Controller::default();
        let mut replay = crate::replay::Session::default();
        for controller in [&mut ui, &mut replay.ui] {
            controller
                .dispatch(Event::Load(b"one   two\nthree"))
                .unwrap();
            controller.dispatch(Event::New).unwrap();
        }
        for (remote, local) in [
            ("select-tab\t1\t0", "select-tab\t1"),
            ("select-range\t1\t0\t6\t3", "select-range\t1\t0\t6\t3"),
            ("insert\t1\t0\t6\t3\tcebb0d0a", "insert\t1\t0\tcebb0d0a"),
            ("undo\t1\t1", "undo\t1\t1"),
            ("redo\t1\t2", "redo\t1\t2"),
            ("delete\t1\t3\t6\t6", "delete\t1\t3"),
            ("undo\t1\t4", "undo\t1\t4"),
            ("select-range\t1\t5\t0\t0", "select-range\t1\t5\t0\t0"),
            ("fill-paragraph\t1\t5\t0\t0", "fill-paragraph\t1\t5"),
        ] {
            Request::parse(format!("1\t1\t{remote}").as_bytes())
                .unwrap()
                .execute(&mut ui)
                .unwrap();
            assert!(
                replay
                    .request(format!("1\t1\t{local}").as_bytes())
                    .starts_with("1\t1\tok\t"),
                "{local}"
            );
            assert_eq!(state(&ui), state(&replay.ui), "{remote}");
            assert_eq!(
                format!("{:?}", ui.editor()),
                format!("{:?}", replay.ui.editor()),
                "{remote}"
            );
            for (id, _) in ui.editor().tabs() {
                assert_eq!(ui.tab_view(id), replay.ui.tab_view(id));
            }
        }
    }

    #[test]
    fn remote_refusals_preserve_selection_prefix_view_text_and_history() {
        let mut ui = Controller::default();
        ui.dispatch(Event::New).unwrap();
        ui.dispatch(Event::Load("aλ".as_bytes())).unwrap();
        ui.dispatch(Event::Profile(td_ui::editor_keys::Profile::Emacs))
            .unwrap();
        ui.dispatch(Event::Key {
            tab: 2,
            revision: 0,
            chord: "C-x",
        })
        .unwrap();
        for (command, expected) in [
            ("select-tab\t99\t0", Error::MissingTab),
            ("select-tab\t1\t9", Error::StaleRevision),
            ("select-range\t1\t0\t0\t0", Error::InvalidArgument),
            ("select-range\t2\t1\t0\t0", Error::StaleRevision),
            ("select-range\t2\t0\t2\t3", Error::InvalidPosition),
            ("select-range\t2\t0\t4\t0", Error::InvalidPosition),
            ("insert\t2\t0\t3\t3\t62", Error::InvalidArgument),
            ("delete\t2\t0\t3\t3", Error::InvalidArgument),
            ("fill-paragraph\t2\t0\t3\t3", Error::InvalidArgument),
            ("insert\t2\t0\t0\t0\t00", Error::InvalidText),
            ("insert\t2\t0\t0\t0\tefbbbf", Error::InvalidText),
            ("undo\t2\t1", Error::StaleRevision),
            ("redo\t2\t1", Error::StaleRevision),
        ] {
            let before = (state(&ui), format!("{:?}", ui.editor()), ui.tab_view(2));
            let request = Request::parse(format!("1\t9\t{command}").as_bytes()).unwrap();
            assert!(request.response(&ui).contains("\terror\tunavailable\t"));
            assert_eq!(request.execute(&mut ui), Err(expected), "{command}");
            assert_eq!(
                (state(&ui), format!("{:?}", ui.editor()), ui.tab_view(2)),
                before,
                "{command}"
            );
        }
    }

    #[test]
    fn mutation_grammar_has_closed_allowlist_and_bounded_private_text() {
        for command in [
            "select-tab\t1",
            "select-tab\t1\t0\textra",
            "select-range\t1\t0\t0",
            "insert\t1\t0\t0\t0",
            "insert\t1\t0\t0\t0\t",
            "insert\t1\t0\t0\t0\t6A",
            "delete\t1\t0",
            "undo\t1\t0\t0",
            "redo\t1\t-1",
            "fill-paragraph\t1\t0",
            "new\t",
            "open\t2f746d702f78\textra",
            "close-tab\t1\t0\textra",
            "quit\textra",
            "save\t1\t0\textra",
            "save-as\t1\t0\t78\textra",
            "dialog-answer\t1\t0\tdiscard",
            "key\t1\t0\tC-s",
            "load\t61",
            "pointer\t1\t0\tpress\t0\t0\t0",
            "set-auto-fill\t1\t0",
            "auto-fill\t1\t0\t1",
            "fill-column\t1\t0\t20",
            "goto-line\t1\t0\t1",
            "key-profile\t1\t0\temacs",
        ] {
            assert_eq!(
                Request::parse(format!("1\t13\t{command}").as_bytes()).unwrap_err(),
                Refusal {
                    id: 13,
                    error: Error::Protocol
                },
                "{command}"
            );
        }
        assert_eq!(
            Request::parse(b"1\t13\tinsert\t1\t0\t0\t0\tff")
                .unwrap_err()
                .error,
            Error::InvalidText
        );
        let request = Request::parse(
            format!("1\t13\tinsert\t1\t0\t0\t0\t{}", "61".repeat(INSERT_BYTES)).as_bytes(),
        )
        .unwrap();
        let mut ui = Controller::default();
        ui.dispatch(Event::New).unwrap();
        request.execute(&mut ui).unwrap();
        assert_eq!(ui.editor().document(1).unwrap().text().len(), INSERT_BYTES);
        assert_eq!(
            Request::parse(
                format!(
                    "1\t13\tinsert\t1\t0\t0\t0\t{}",
                    "61".repeat(INSERT_BYTES + 1)
                )
                .as_bytes()
            )
            .unwrap_err()
            .error,
            Error::Limit
        );
        let private = Request::parse(b"1\t14\tinsert\t1\t0\t0\t0\t736563726574").unwrap();
        assert!(!format!("{private:?}").contains("secret"));
    }

    #[test]
    fn remote_insert_is_one_normalized_transaction_without_auto_fill() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load(b"one two three four five six"))
            .unwrap();
        for command in [
            Command::AutoFill(true),
            Command::FillColumn(20),
            Command::Select(Selection {
                anchor: 27,
                caret: 27,
            }),
        ] {
            ui.dispatch(Event::Edit {
                tab: 1,
                revision: 0,
                command,
            })
            .unwrap();
        }
        let request = Request::parse(b"1\t1\tinsert\t1\t0\t27\t27\t200d0a").unwrap();
        request.execute(&mut ui).unwrap();
        assert_eq!(
            ui.editor().document(1).unwrap().text(),
            "one two three four five six \n"
        );
        Request::parse(b"1\t1\tundo\t1\t1")
            .unwrap()
            .execute(&mut ui)
            .unwrap();
        assert_eq!(
            ui.editor().document(1).unwrap().text(),
            "one two three four five six"
        );
        assert!(!ui.editor().document(1).unwrap().dirty());
        assert_eq!(request.execute(&mut ui), Err(Error::StaleRevision));
    }

    #[test]
    fn empty_insert_decodes_dash_and_undo_restores_the_directed_selection() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load("aλz".as_bytes())).unwrap();
        Request::parse(b"1\t1\tselect-range\t1\t0\t3\t1")
            .unwrap()
            .execute(&mut ui)
            .unwrap();
        Request::parse(b"1\t2\tinsert\t1\t0\t3\t1\t-")
            .unwrap()
            .execute(&mut ui)
            .unwrap();
        assert_eq!(ui.editor().document(1).unwrap().text(), "az");
        Request::parse(b"1\t3\tundo\t1\t1")
            .unwrap()
            .execute(&mut ui)
            .unwrap();
        let doc = ui.editor().document(1).unwrap();
        assert_eq!(doc.text(), "aλz");
        assert_eq!(
            doc.selection(),
            Selection {
                anchor: 3,
                caret: 1
            }
        );
        assert!(!doc.dirty());
        let oversized = Request {
            id: 4,
            operation: Operation::Edit {
                tab: 1,
                revision: 2,
                edit: Edit::Insert {
                    expected: doc.selection(),
                    text: "x".repeat(INSERT_BYTES + 1),
                },
            },
        };
        let before = state(&ui);
        assert_eq!(oversized.execute(&mut ui), Err(Error::Limit));
        assert_eq!(state(&ui), before);
        assert_eq!(ui.editor().document(1).unwrap().text(), "aλz");
    }

    #[test]
    fn page_writer_appends_only_a_complete_scalar_aligned_reply() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Load("aλ🚀z".as_bytes())).unwrap();
        let query = Request::parse(b"1\t17\ttext\t1\t0\t3\t4").unwrap();
        let mut out = String::from("prefix");
        query.response_into(&ui, &mut Reply::new(&mut out)).unwrap();
        assert_eq!(out, "prefix1\t17\tok\t7\tf09f9a80");
        let stale = Request::parse(b"1\t17\ttext\t1\t1\t3\t4").unwrap();
        assert_eq!(
            stale.response_into(&ui, &mut Reply::new(&mut out)),
            Err(Error::StaleRevision)
        );
        assert_eq!(out, "prefix1\t17\tok\t7\tf09f9a80");
    }

    #[test]
    fn controller_state_reuses_an_existing_reply_and_rejects_overflow() {
        let mut ui = Controller::default();
        for _ in 0..16 {
            ui.dispatch(Event::New).unwrap();
        }
        let request = Request::parse(b"1\t8\tstate").unwrap();
        let mut out = String::with_capacity(MAX_FRAME);
        let ptr = out.as_ptr();
        request
            .response_into(&ui, &mut Reply::new(&mut out))
            .unwrap();
        assert_eq!(out.as_ptr(), ptr);
        assert_eq!(out.matches("\ttab=").count(), 16);
        assert_eq!(out.matches("\tview=").count(), 16);
        assert!(out.ends_with(",-"));
        let line_len = out.len();
        out.clear();
        out.push_str(&"x".repeat(MAX_FRAME - line_len + 1));
        let original_len = out.len();
        assert_eq!(
            request.response_into(&ui, &mut Reply::new(&mut out)),
            Err(Error::Limit)
        );
        assert_eq!(out.len(), original_len);
    }

    #[test]
    fn answer_reuses_storage_and_discards_a_failed_body() {
        let request = Request::parse(b"1\t87\tstate").unwrap();
        let mut storage = String::with_capacity(128);
        storage.push_str("old");
        let ptr = storage.as_ptr();
        let line = request.answer(storage, |out| {
            write!(out, "done")?;
            Ok(())
        });
        assert_eq!(line.as_ptr(), ptr);
        assert_eq!(line, "1\t87\tok\tdone");
        let refused = request.answer(line, |out| {
            write!(out, "partial")?;
            Err(Error::Limit)
        });
        assert_eq!(refused.as_ptr(), ptr);
        assert_eq!(
            refused,
            Refusal {
                id: 87,
                error: Error::Limit
            }
            .response()
        );
    }

    #[test]
    fn entry_path_encodes_the_joined_os_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let name = b"n\xff";
        for base in ["", "/", "/tmp", "/tmp/", "/tmp//"] {
            let joined = PathBuf::from(base).join(std::ffi::OsStr::from_bytes(name));
            assert_eq!(
                EntryPath(base.as_bytes(), name).to_string(),
                hex(joined.as_os_str().as_bytes())
            );
        }
    }

    #[test]
    fn command_space_is_checked_before_any_effect() {
        let mut ui = Controller::default();
        let before = state(&ui);
        let mut out = String::with_capacity(MAX_FRAME);
        out.push_str(&"a".repeat(MAX_FRAME - COMMAND_BYTES + 1));
        let prior = out.len();
        assert_eq!(
            command_into(1, &mut Reply::new(&mut out), || {
                ui.dispatch(Event::New)?;
                Ok(ControlAnswer::Done)
            }),
            Err(Error::Limit)
        );
        assert_eq!(out.len(), prior);
        assert_eq!(state(&ui), before);
        out.pop();
        let ptr = out.as_ptr();
        command_into(u64::MAX, &mut Reply::new(&mut out), || {
            Ok(ControlAnswer::Job(u64::MAX))
        })
        .unwrap();
        assert!(out.ends_with("1\t18446744073709551615\tpending\t18446744073709551615"));
        assert_eq!(ptr, out.as_ptr());
    }

    #[test]
    fn dialog_results_share_storage_and_keep_the_complete_envelope() {
        let request = Request {
            id: u64::MAX,
            operation: Operation::Quit,
        };
        let mut line = String::with_capacity(COMMAND_BYTES);
        let ptr = line.as_ptr();
        line = request
            .mutation(line, || Ok(ControlAnswer::Dialog(u64::MAX)))
            .unwrap();
        assert_eq!(
            line,
            "1\t18446744073709551615\tok\tdialog\t18446744073709551615"
        );
        line = request.mutation(line, || Ok(ControlAnswer::Done)).unwrap();
        assert_eq!(line, "1\t18446744073709551615\tok\t");
        line = request
            .mutation(line, || Err(Error::StaleRevision))
            .unwrap_err();
        assert_eq!(
            line,
            Refusal {
                id: u64::MAX,
                error: Error::StaleRevision
            }
            .response()
        );
        assert_eq!(ptr, line.as_ptr());
    }

    #[test]
    fn maximum_replay_request_fits_the_reserved_group() {
        let name = "0123456789abcdef0123456789abcdef";
        assert_eq!(name.len(), td_ui::editor::REQUEST_NAME_BYTES);
        let mut line = String::with_capacity(COMMAND_BYTES);
        let ptr = line.as_ptr();
        command_into(u64::MAX, &mut Reply::new(&mut line), || {
            Ok(ControlAnswer::Request {
                name,
                tab: u64::MAX,
                revision: u64::MAX,
            })
        })
        .unwrap();
        assert_eq!(
            line,
            format!(
                "1\t{0}\tok\trequest\t0123456789abcdef0123456789abcdef\t{0}\t{0}",
                u64::MAX
            )
        );
        assert_eq!(ptr, line.as_ptr());
    }
}
